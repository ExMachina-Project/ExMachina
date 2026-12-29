//! Shared helpers for sandboxed process setup.

use super::*;

impl ToolGateway {
    /// 读取工作区内图片文件 → data URL（computer 截图回灌视觉模型用）。
    /// 路径沙箱校验；仅支持常见图像格式，8MB 上限防误读。
    pub fn read_image_data_url(&self, rel_path: &str) -> Option<String> {
        let (_, mime, data) =
            self.read_image_bytes_at_root(&self.effective_root(), rel_path, None)?;
        Some(format!(
            "data:{mime};base64,{}",
            crate::computer::b64_encode(&data)
        ))
    }

    pub(crate) fn read_image_data_url_for_session(
        &self,
        session_id: &str,
        rel_path: &str,
    ) -> Option<String> {
        let (_, mime, data) = self.read_image_bytes_for_session(session_id, rel_path)?;
        Some(format!(
            "data:{mime};base64,{}",
            crate::computer::b64_encode(&data)
        ))
    }

    pub(crate) fn read_image_bytes_for_session(
        &self,
        session_id: &str,
        path: &str,
    ) -> Option<(String, &'static str, Vec<u8>)> {
        let root = match self
            .store
            .get_session(session_id)
            .ok()?
            .and_then(|s| s.workspace)
        {
            Some(root) => crate::workspace::pinned(&root).ok()?,
            None => self.workspace_for_session(session_id).canonicalize().ok()?,
        };
        self.read_image_bytes_at_root(&root, path, Some(session_id))
    }

    fn read_image_bytes_at_root(
        &self,
        root: &Path,
        rel_path: &str,
        session_id: Option<&str>,
    ) -> Option<(String, &'static str, Vec<u8>)> {
        let root = root.canonicalize().ok()?;
        let raw = Path::new(rel_path);
        let raw = if raw.is_absolute() {
            raw.strip_prefix(&root).ok()?
        } else {
            raw
        };
        let mut path = root.clone();
        for component in raw.components() {
            match component {
                std::path::Component::Normal(part) => {
                    path.push(part);
                    if std::fs::symlink_metadata(&path)
                        .is_ok_and(|metadata| metadata.file_type().is_symlink())
                    {
                        return None;
                    }
                }
                std::path::Component::CurDir => {}
                _ => return None,
            }
        }
        let canonical = path.canonicalize().ok()?;
        if !canonical.starts_with(&root) || !canonical.is_file() {
            return None;
        }
        let relative = canonical
            .strip_prefix(&root)
            .ok()?
            .to_str()?
            .replace('\\', "/");
        if let Some(suffix) = relative.strip_prefix(".exmachina/mcp-images/") {
            let (owner, _) = suffix.split_once('/')?;
            if session_id.is_none_or(|session| owner != crate::mcp::image_session_key(session)) {
                return None;
            }
        }
        if let Some(suffix) = relative.strip_prefix(".exmachina/inbox/devices/") {
            let (owner, _) = suffix.split_once('/')?;
            if session_id.is_none_or(|session| owner != crate::mcp::image_session_key(session)) {
                return None;
            }
        }
        self.check_exec_home(&canonical).ok()?;
        let p = canonical;
        let ext = p.extension()?.to_str()?.to_ascii_lowercase();
        let mime = match ext.as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "webp" => "image/webp",
            "gif" => "image/gif",
            "bmp" => "image/bmp",
            _ => return None,
        };
        if std::fs::metadata(&p).ok()?.len() > crate::mcp::MAX_MCP_IMAGE_BYTES as u64 {
            return None;
        }
        let mut data = Vec::new();
        std::io::Read::read_to_end(
            &mut std::io::Read::take(
                std::fs::File::open(&p).ok()?,
                (crate::mcp::MAX_MCP_IMAGE_BYTES + 1) as u64,
            ),
            &mut data,
        )
        .ok()?;
        if data.len() > crate::mcp::MAX_MCP_IMAGE_BYTES || !Self::image_header_matches(&ext, &data)
        {
            return None;
        }
        Some((relative, mime, data))
    }

    /// 文件扩展名只决定预期 MIME，不能代替格式校验；拒绝伪装成图像的任意字节。
    fn image_header_matches(ext: &str, data: &[u8]) -> bool {
        match ext {
            "png" => data.starts_with(b"\x89PNG\r\n\x1a\n"),
            "jpg" | "jpeg" => data.starts_with(&[0xff, 0xd8, 0xff]),
            "gif" => data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a"),
            "webp" => data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP",
            "bmp" => data.starts_with(b"BM"),
            _ => false,
        }
    }

    pub(crate) fn shell_opts(&self, cmd: &str) -> ShellOpts {
        self.shell_opts_in(&self.effective_root(), cmd)
    }

    pub(crate) fn shell_opts_in(&self, root: &Path, cmd: &str) -> ShellOpts {
        ProcessPolicy {
            root,
            #[cfg(unix)]
            security: &self.security,
            sandbox: &self.sandbox,
            create_env_dirs: true,
        }
        .shell_opts(cmd)
    }
}

/// 终端和本地扩展共用身份、环境、工作区及隔离策略，不依赖工具网关的存储装配。
pub(crate) struct ProcessPolicy<'a> {
    pub root: &'a Path,
    #[cfg(unix)]
    pub security: &'a SecurityConfig,
    pub sandbox: &'a SandboxConfig,
    pub create_env_dirs: bool,
}

impl ProcessPolicy<'_> {
    fn effective_root(&self) -> PathBuf {
        self.root.to_path_buf()
    }

    /// 子进程环境（净化后）：白名单透传 + HOME/TMP 重定向到工作区内沙箱目录。
    /// 敏感变量（各类 KEY / TOKEN / SECRET）一律不外泄给工具子进程。
    pub(crate) fn sandbox_env(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        for k in ENV_ALLOW {
            if let Ok(v) = std::env::var(k) {
                out.push((k.to_string(), v));
            }
        }
        let base = self.effective_root().join(".exmachina").join("sandbox");
        let home = base.join("home");
        let tmp = base.join("tmp");
        if self.create_env_dirs {
            let _ = std::fs::create_dir_all(&home);
            let _ = std::fs::create_dir_all(&tmp);
        }
        out.retain(|(key, _)| !matches!(key.as_str(), "CARGO_HOME" | "RUSTUP_HOME"));
        out.push(("HOME".into(), home.display().to_string()));
        out.push(("USERPROFILE".into(), home.display().to_string()));
        out.push((
            "CARGO_HOME".into(),
            home.join(".cargo").display().to_string(),
        ));
        out.push((
            "RUSTUP_HOME".into(),
            home.join(".rustup").display().to_string(),
        ));
        out.push(("TMP".into(), tmp.display().to_string()));
        out.push(("TEMP".into(), tmp.display().to_string()));
        out.push(("EXM_SANDBOX".into(), self.sandbox.mode.clone()));
        out
    }

    /// 构造终端执行计划：按沙箱级别决定是否清环境、是否用 bubblewrap 做系统级隔离
    #[cfg_attr(target_os = "windows", allow(unused_variables))]
    pub(crate) fn shell_opts(&self, cmd: &str) -> ShellOpts {
        // 执行身份约束(Linux execUser):独立于 sandbox 开关——sandbox off 时身份仍须生效。
        // 解析失败(用户不存在/路径非法)不静默降级：在 spawn 前作为配置错误拒绝，
        // 不把配置文本拼入 shell 命令——假安全比不可用更危险。
        #[cfg(unix)]
        let identity = match crate::config::resolve_exec_identity(
            &self.security.exec_user,
            &self.security.exec_home,
        ) {
            Ok(id) => id,
            Err(e) => {
                let mut bad = ShellOpts::plain();
                bad.configuration_error = Some(format!("执行身份约束配置错误: {e}"));
                return bad;
            }
        };
        #[cfg(unix)]
        let confine = identity.as_ref().map(|id| id.home.clone());
        // Windows：无执行身份约束（唯一入口 execUser 仅 Linux 生效）
        #[cfg(not(unix))]
        let confine: Option<String> = None;
        #[cfg(unix)]
        let uid_gid = identity.as_ref().map(|id| (id.uid, id.gid));
        #[cfg(unix)]
        if !self.sandbox.enabled() {
            // sandbox off:身份约束仍生效(唯一加固维度)
            #[cfg(unix)]
            {
                let mut o = ShellOpts::plain();
                if let Some(id) = &identity {
                    let home = id.home.clone();
                    o.confine_home = Some(home.clone());
                    o.uid_gid = Some((id.uid, id.gid));
                    o.env_clear = true;
                    o.envs = ENV_ALLOW
                        .iter()
                        .filter_map(|key| {
                            std::env::var(key)
                                .ok()
                                .map(|value| ((*key).to_string(), value))
                        })
                        .collect();
                    o.envs.retain(|(key, _)| {
                        !matches!(
                            key.as_str(),
                            "HOME" | "USERPROFILE" | "USER" | "CARGO_HOME" | "RUSTUP_HOME"
                        )
                    });
                    o.envs.push(("HOME".into(), home.clone()));
                    o.envs.push(("USERPROFILE".into(), home.clone()));
                    o.envs.push((
                        "CARGO_HOME".into(),
                        format!("{}/.cargo", id.home.trim_end_matches('/')),
                    ));
                    o.envs.push((
                        "RUSTUP_HOME".into(),
                        format!("{}/.rustup", id.home.trim_end_matches('/')),
                    ));
                    if let Some(id) = &identity {
                        o.envs
                            .push(("USER".into(), self.security.exec_user.clone()));
                        let _ = &id;
                    }
                }
                return o;
            }
            #[cfg(not(unix))]
            return ShellOpts::plain();
        }
        let root = self.effective_root();
        let envs = self.sandbox_env();
        #[cfg(unix)]
        let mut envs = envs;
        let memory = self.sandbox.memory_mb;
        let max_procs = self.sandbox.max_processes as u32;
        #[cfg(not(target_os = "windows"))]
        {
            let bwrap_ready = self.sandbox.use_bwrap && bwrap_available();
            if let Some(reason) = crate::exec_backend::strict_isolation_refusal(
                self.sandbox.strict(),
                self.sandbox.use_bwrap,
                bwrap_ready,
            ) {
                let mut bad = ShellOpts::plain();
                bad.configuration_error = Some(reason.into());
                return bad;
            }
            if bwrap_ready {
                let root_s = root.display().to_string();
                let mut args: Vec<String> = vec![
                    "--ro-bind".into(),
                    "/".into(),
                    "/".into(),
                    "--dev".into(),
                    "/dev".into(),
                    "--proc".into(),
                    "/proc".into(),
                    "--die-with-parent".into(),
                ];
                // /tmp 若是独立挂载(tmpfs 等),ro-bind / 不会带上它——namespace 内
                // /tmp 是根文件系统的空目录,工作区落在 /tmp 下的场景(测试/临时部署)
                // 会整体不可见。显式 bind 宿主 /tmp(读写:tmp 本就是暂存语义)。
                let tmp_separate = {
                    use std::os::unix::fs::MetadataExt;
                    let tmp_dev = std::fs::metadata("/tmp").map(|m| m.dev()).ok();
                    let root_dev = std::fs::metadata("/").map(|m| m.dev()).ok();
                    match (tmp_dev, root_dev) {
                        (Some(t), Some(r)) => t != r,
                        // 元数据拿不到时保守按「独立挂载」处理(bind 宿主 /tmp 最不意外)
                        _ => true,
                    }
                };
                if tmp_separate {
                    args.push("--bind".into());
                    args.push("/tmp".into());
                    args.push("/tmp".into());
                } else {
                    args.push("--tmpfs".into());
                    args.push("/tmp".into());
                }
                // 临时目录挂载必须先于项目绑定，否则 /tmp 下的项目会被遮蔽。
                // 显式 chdir 使不可达的原项目直接失败，不能落到 namespace 根目录。
                args.extend([
                    "--bind".into(),
                    root_s.clone(),
                    root_s.clone(),
                    "--chdir".into(),
                    root_s,
                ]);
                if !self.sandbox.allow_network {
                    args.push("--unshare-net".into());
                }
                // 身份约束与 bwrap 叠加:bwrap 原生 --uid/--gid(bwrap 需以 root 跑 mount,
                // 目标进程身份在 namespace 内切换)——spawn 侧不再设 uid_gid,避免双路径冲突
                #[cfg(unix)]
                if let Some((uid, gid)) = uid_gid {
                    args.push("--uid".into());
                    args.push(uid.to_string());
                    args.push("--gid".into());
                    args.push(gid.to_string());
                }
                args.push("--".into());
                args.push("sh".into());
                args.push("-c".into());
                let lim = if memory > 0 {
                    format!("ulimit -v {} 2>/dev/null; ", memory * 1024)
                } else {
                    String::new()
                };
                args.push(format!("{lim}{cmd}"));
                // 身份约束开启时 HOME 让位 execHome；cwd 仍由执行器按项目边界校验。
                #[cfg(unix)]
                if let Some(home) = &confine {
                    envs.retain(|(k, _)| {
                        !matches!(
                            k.as_str(),
                            "HOME" | "USERPROFILE" | "CARGO_HOME" | "RUSTUP_HOME"
                        )
                    });
                    envs.push(("HOME".into(), home.clone()));
                    envs.push(("USERPROFILE".into(), home.clone()));
                    envs.push(("CARGO_HOME".into(), format!("{home}/.cargo")));
                    envs.push(("RUSTUP_HOME".into(), format!("{home}/.rustup")));
                    if !self.security.exec_user.trim().is_empty() {
                        envs.push(("USER".into(), self.security.exec_user.clone()));
                    }
                }
                return ShellOpts {
                    program: "bwrap".into(),
                    args,
                    env_clear: true,
                    envs,
                    memory_mb: memory,
                    max_processes: max_procs,
                    cmd_override: None,
                    #[cfg(unix)]
                    uid_gid: None, // 身份已由 bwrap --uid/--gid 承担
                    confine_home: confine.clone(),
                    configuration_error: None,
                };
            }
        }
        // 无 bwrap（或 Windows）：净化环境 + （Linux 下）ulimit 限内存
        #[cfg(target_os = "windows")]
        let program = "cmd";
        #[cfg(not(target_os = "windows"))]
        let program = "sh";
        #[cfg(not(target_os = "windows"))]
        let cmd_override = if memory > 0 {
            Some(format!("ulimit -v {} 2>/dev/null; {cmd}", memory * 1024))
        } else {
            None
        };
        #[cfg(target_os = "windows")]
        let cmd_override = None;
        // 身份约束开启时 HOME/USER 覆盖为 execHome；cwd 仍保留已批准项目。
        #[cfg(unix)]
        if let Some(home) = &confine {
            envs.retain(|(k, _)| {
                !matches!(
                    k.as_str(),
                    "HOME" | "USERPROFILE" | "USER" | "CARGO_HOME" | "RUSTUP_HOME"
                )
            });
            envs.push(("HOME".into(), home.clone()));
            envs.push(("USERPROFILE".into(), home.clone()));
            envs.push(("CARGO_HOME".into(), format!("{home}/.cargo")));
            envs.push(("RUSTUP_HOME".into(), format!("{home}/.rustup")));
            if !self.security.exec_user.trim().is_empty() {
                envs.push(("USER".into(), self.security.exec_user.clone()));
            }
        }
        ShellOpts {
            program: program.into(),
            args: Vec::new(),
            env_clear: true,
            envs,
            memory_mb: memory,
            max_processes: max_procs,
            cmd_override,
            #[cfg(unix)]
            uid_gid,
            confine_home: confine,
            configuration_error: None,
        }
    }
}

#[cfg(test)]
mod image_header_tests {
    use super::ToolGateway;

    #[test]
    fn image_header_must_match_the_declared_extension() {
        assert!(ToolGateway::image_header_matches(
            "png",
            b"\x89PNG\r\n\x1a\nrest"
        ));
        assert!(ToolGateway::image_header_matches(
            "jpeg",
            &[0xff, 0xd8, 0xff, 0x00]
        ));
        assert!(ToolGateway::image_header_matches("gif", b"GIF89arest"));
        assert!(ToolGateway::image_header_matches(
            "webp",
            b"RIFF0000WEBPrest"
        ));
        assert!(ToolGateway::image_header_matches("bmp", b"BMrest"));
        assert!(!ToolGateway::image_header_matches("png", b"not an image"));
        assert!(!ToolGateway::image_header_matches("png", b"GIF89a"));
        assert!(!ToolGateway::image_header_matches("svg", b"<svg/>"));
        assert!(!ToolGateway::image_header_matches("webp", b"RIFF"));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod process_policy_tests {
    use super::*;

    #[tokio::test]
    async fn bubblewrap_keeps_temporary_project_files_and_working_directory() {
        if !bwrap_available() {
            eprintln!("[skip] bubblewrap unavailable");
            return;
        }
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::write(root.join("project-marker"), "synthetic-project").unwrap();
        let security = SecurityConfig::default();
        let sandbox = SandboxConfig {
            mode: "workspace".into(),
            use_bwrap: true,
            ..Default::default()
        };
        let policy = ProcessPolicy {
            root: &root,
            security: &security,
            sandbox: &sandbox,
            create_env_dirs: true,
        };
        let command = "pwd; cat project-marker; printf updated > project-output";
        let opts = policy.shell_opts(command);
        assert_eq!(opts.program, "bwrap", "must exercise namespace execution");
        let mut child = super::super::sandbox::build_shell_command(&root, command, &opts).unwrap();
        let output = tokio::time::timeout(std::time::Duration::from_secs(10), child.output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("{}\nsynthetic-project", root.display())
        );
        assert_eq!(
            std::fs::read_to_string(root.join("project-output")).unwrap(),
            "updated"
        );
    }
}
