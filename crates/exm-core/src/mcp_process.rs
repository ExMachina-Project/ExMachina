//! 本地 MCP 的固定 argv 启动政策；终端政策负责身份/隔离，受管进程负责树清理。

use crate::config::{SandboxConfig, SecurityConfig};
use crate::tools::managed_process::ManagedProcess;
use crate::tools::sandbox_helpers::ProcessPolicy;
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub(super) struct McpProcessPolicy {
    pub workspace: PathBuf,
    pub security: SecurityConfig,
    pub sandbox: SandboxConfig,
    pub owner: String,
}

impl Default for McpProcessPolicy {
    fn default() -> Self {
        Self {
            workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            security: SecurityConfig::default(),
            sandbox: SandboxConfig::default(),
            owner: "registry-discovery".into(),
        }
    }
}

impl McpProcessPolicy {
    pub fn same_configuration(&self, other: &Self) -> bool {
        self.workspace == other.workspace
            && serde_json::to_value((&self.security, &self.sandbox)).ok()
                == serde_json::to_value((&other.security, &other.sandbox)).ok()
    }

    pub fn spawn(&self, config: &super::McpServerConfig) -> anyhow::Result<ManagedProcess> {
        let root = crate::workspace::pinned(
            self.workspace
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("MCP 项目路径必须是 UTF-8"))?,
        )?;
        #[cfg(unix)]
        let identity = crate::config::resolve_exec_identity(
            &self.security.exec_user,
            &self.security.exec_home,
        )
        .map_err(anyhow::Error::msg)?;
        #[cfg(not(unix))]
        let identity: Option<crate::config::ExecIdentity> = None;
        if let Some(identity) = &identity {
            let home = Path::new(&identity.home).canonicalize()?;
            anyhow::ensure!(
                root.starts_with(&home),
                "MCP 项目目录越过执行身份 HOME 边界"
            );
        }
        // 在创建任何环境目录前验证策略；strict 不可用时不先产生文件副作用。
        let policy = ProcessPolicy {
            root: &root,
            #[cfg(unix)]
            security: &self.security,
            sandbox: &self.sandbox,
            create_env_dirs: false,
        };
        let mut opts = policy.shell_opts("");
        if let Some(error) = &opts.configuration_error {
            anyhow::bail!("{error}");
        }
        let program = config
            .command
            .as_deref()
            .filter(|command| !command.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("stdio 服务器缺少 command：{}", config.id))?;
        const RESERVED: &[&str] = &[
            "HOME",
            "USERPROFILE",
            "USER",
            "USERNAME",
            "TMP",
            "TEMP",
            "TMPDIR",
            "CARGO_HOME",
            "RUSTUP_HOME",
        ];
        anyhow::ensure!(
            !config.env.keys().any(|key| RESERVED
                .iter()
                .any(|reserved| key.eq_ignore_ascii_case(reserved))),
            "MCP env 不得覆盖执行身份 HOME/USER、缓存或临时目录"
        );
        let relative = PathBuf::from(".exmachina")
            .join("mcp-runtime")
            .join(super::image_session_key(&self.owner))
            .join(super::image_session_key(&config.id));
        let runtime = root.join(relative);
        let mut directory = root.clone();
        for part in runtime.strip_prefix(&root)?.components() {
            let std::path::Component::Normal(part) = part else {
                anyhow::bail!("MCP 运行目录包含非法组件")
            };
            directory.push(part);
            ensure_directory(&directory)?;
        }
        for path in [&runtime, &runtime.join("home"), &runtime.join("tmp")] {
            ensure_directory(path)?;
            set_directory_owner(path, identity.as_ref())?;
        }
        // 即使 terminal 的兼容 off 档继承环境，本地扩展也只继承明确安全变量。
        opts.env_clear = true;
        opts.envs = policy.sandbox_env();
        opts.envs
            .retain(|(key, _)| !RESERVED.contains(&key.as_str()));
        let home = identity
            .as_ref()
            .map(|identity| PathBuf::from(&identity.home))
            .unwrap_or_else(|| runtime.join("home"));
        for key in ["HOME", "USERPROFILE"] {
            opts.envs
                .push((key.into(), home.to_string_lossy().into_owned()));
        }
        for key in ["TMP", "TEMP", "TMPDIR"] {
            opts.envs.push((
                key.into(),
                runtime.join("tmp").to_string_lossy().into_owned(),
            ));
        }
        opts.envs.push((
            "CARGO_HOME".into(),
            home.join(".cargo").to_string_lossy().into_owned(),
        ));
        opts.envs.push((
            "RUSTUP_HOME".into(),
            home.join(".rustup").to_string_lossy().into_owned(),
        ));
        if identity.is_some() {
            opts.envs
                .push(("USER".into(), self.security.exec_user.clone()));
        }
        opts.envs.extend(
            config
                .env
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
        ManagedProcess::spawn_fixed(&root, program, &config.args, &opts).map_err(anyhow::Error::msg)
    }
}

fn ensure_directory(path: &Path) -> anyhow::Result<()> {
    match std::fs::create_dir(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = std::fs::symlink_metadata(path)?;
    anyhow::ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "MCP 运行目录不能经过符号链接或非目录"
    );
    Ok(())
}

fn set_directory_owner(
    path: &Path,
    identity: Option<&crate::config::ExecIdentity>,
) -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    if let Some(identity) = identity {
        use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
        let metadata = std::fs::symlink_metadata(path)?;
        if metadata.uid() != identity.uid || metadata.gid() != identity.gid {
            let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
            // SAFETY: 路径仅为本项目中已验证的 MCP 私有运行目录，不改变项目或 execHome 所有者。
            anyhow::ensure!(
                unsafe { libc::chown(path.as_ptr(), identity.uid, identity.gid) } == 0,
                "MCP 运行目录无法交给执行身份：{}",
                std::io::Error::last_os_error()
            );
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (path, identity);
    Ok(())
}
