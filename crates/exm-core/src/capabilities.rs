//! Read-only facts about the environment available to a task.

use crate::command::{CapabilityItem, CapabilityStatus};
use crate::config::ExmConfig;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskCapabilityStatus {
    Ready,
    Unverified,
    MissingDependency,
    NotConfigured,
    Disabled,
    Forbidden,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskCapability {
    pub name: String,
    pub status: TaskCapabilityStatus,
    /// Static authorization/dependency gates allow invocation; not a test result.
    pub callable: bool,
    pub detected: Option<bool>,
    pub verified: bool,
    pub reason: String,
    pub remediation: Option<String>,
}

impl TaskCapability {
    fn new(name: &str, status: TaskCapabilityStatus, reason: &str, remediation: &str) -> Self {
        Self {
            name: name.into(),
            status,
            callable: false,
            detected: None,
            verified: false,
            reason: reason.into(),
            remediation: (!remediation.is_empty()).then(|| remediation.into()),
        }
    }
}

/// 仅平台实现事实，不打开PTY、执行探针或据此签发就绪/清理证明。
fn terminal_interactive_capability(unix_backend: bool) -> TaskCapability {
    TaskCapability::new(
        "runtime.terminal_interactive",
        if unix_backend {
            TaskCapabilityStatus::Unverified
        } else {
            TaskCapabilityStatus::Disabled
        },
        if unix_backend {
            "Unix交互终端有静态实现；原master可中断I/O、child非阻塞回收仍须启动时核验，功能未验收"
        } else {
            "当前平台没有已接可中断I/O与有界回收PTY后端；interactive=true启动前拒绝，不切换runner"
        },
        "普通前台/管道后台终端保持原权限；PTY须通过独立隔离验收，缺后端不得伪报支持",
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskExecutionIdentity {
    pub configured: bool,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub home: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskCapabilitySnapshot {
    pub schema_version: u16,
    pub execution_identity: TaskExecutionIdentity,
    pub project: Option<String>,
    pub capabilities: Vec<TaskCapability>,
}

impl TaskCapabilitySnapshot {
    pub fn get(&self, name: &str) -> Option<&TaskCapability> {
        self.capabilities.iter().find(|item| item.name == name)
    }

    /// Append the same authorization decisions used by the runtime tool schema.
    /// Environment facts can restrict these decisions, but never grant permission.
    pub fn with_tools(mut self, tools: Vec<CapabilityItem>) -> Self {
        for tool in tools {
            // A disabled/failed plugin fact is authoritative even if a stale
            // schema snapshot still contains the old namespaced tool.
            if self.get(&tool.name).is_some_and(|existing| {
                matches!(
                    existing.status,
                    TaskCapabilityStatus::Disabled
                        | TaskCapabilityStatus::Failed
                        | TaskCapabilityStatus::MissingDependency
                )
            }) {
                continue;
            }
            self.capabilities
                .retain(|existing| existing.name != tool.name);
            let (status, default_reason) = match tool.status {
                CapabilityStatus::Available => {
                    (TaskCapabilityStatus::Unverified, "工具可下发；功能未验收")
                }
                CapabilityStatus::Unverified => {
                    (TaskCapabilityStatus::Unverified, "当前身份或来源尚未验证")
                }
                CapabilityStatus::MissingDependency => {
                    (TaskCapabilityStatus::MissingDependency, "缺少运行依赖")
                }
                CapabilityStatus::Forbidden => {
                    (TaskCapabilityStatus::Forbidden, "当前身份或作用域无权使用")
                }
                CapabilityStatus::Disabled => (TaskCapabilityStatus::Disabled, "当前工具已禁用"),
                CapabilityStatus::Unavailable => {
                    (TaskCapabilityStatus::NotConfigured, "当前未配置")
                }
            };
            let mut fact = TaskCapability::new(
                &tool.name,
                status,
                tool.reason.as_deref().unwrap_or(default_reason),
                "检查当前个体、作用域和工具配置；功能验收须显式执行",
            );
            fact.callable = tool.status == CapabilityStatus::Available;
            fact.detected = Some(true);
            if fact.callable {
                let dependency = match tool.name.as_str() {
                    "tool.terminal" => Some("runtime.shell"),
                    "tool.browser" => Some("runtime.browser"),
                    "tool.computer" => Some("runtime.display"),
                    "tool.git" => Some("runtime.git"),
                    _ => None,
                };
                let refusal = self
                    .get("workspace")
                    .filter(|item| !item.callable)
                    .or_else(|| {
                        dependency
                            .and_then(|name| self.get(name))
                            .filter(|item| !item.callable)
                    });
                if let Some(refusal) = refusal {
                    fact.status = refusal.status;
                    fact.callable = false;
                    fact.reason.clone_from(&refusal.reason);
                    fact.remediation.clone_from(&refusal.remediation);
                }
            }
            self.capabilities.push(fact);
        }
        self
    }
}

#[derive(Clone, Copy, Default)]
struct Access {
    exists: bool,
    file: bool,
    dir: bool,
    read: bool,
    write: bool,
    execute: bool,
}

/// Run only fixed `/bin/sh` test builtins, with every path passed as an argv value.
/// The child uses the same uid/gid as terminal execution; no candidate is executed.
#[cfg(unix)]
fn access_as(paths: &[PathBuf], identity: Option<(u32, u32)>) -> Result<Vec<Access>, ()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    const SCRIPT: &str = "for p do for f in e f d r w x; do case \"$f\" in e) test -e \"$p\";; f) test -f \"$p\";; d) test -d \"$p\";; r) test -r \"$p\";; w) test -w \"$p\";; x) test -x \"$p\";; esac; if test $? = 0; then printf 1; else printf 0; fi; done; printf '\\n'; done";
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", SCRIPT, "exm-readonly-access"])
        .args(paths);
    command.env_clear().env("LC_ALL", "C");
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some((uid, gid)) = identity {
        command.uid(uid).gid(gid);
    }
    let output = command.output().map_err(|_| ())?;
    if !output.status.success() || output.stdout.len() != paths.len() * 7 {
        return Err(());
    }
    output
        .stdout
        .as_chunks::<7>()
        .0
        .iter()
        .map(|line| {
            if line[6] != b'\n' || line[..6].iter().any(|byte| !matches!(byte, b'0' | b'1')) {
                return Err(());
            }
            Ok(Access {
                exists: line[0] == b'1',
                file: line[1] == b'1',
                dir: line[2] == b'1',
                read: line[3] == b'1',
                write: line[4] == b'1',
                execute: line[5] == b'1',
            })
        })
        .collect()
}

/// Non-mutating directory permission check for the current process identity.
/// `None` means the platform cannot provide this check through the read-only probe.
pub fn directory_access(path: &Path, require_write: bool) -> Option<bool> {
    let access = access_as(&[path.to_path_buf()], None)
        .ok()?
        .into_iter()
        .next()?;
    Some(access.dir && access.read && access.execute && (!require_write || access.write))
}

#[cfg(not(unix))]
fn access_as(_paths: &[PathBuf], _identity: Option<(u32, u32)>) -> Result<Vec<Access>, ()> {
    Err(())
}

struct Program {
    name: &'static str,
    paths: Vec<PathBuf>,
}

pub fn inspect_task_environment(config: &ExmConfig, project: &Path) -> TaskCapabilitySnapshot {
    inspect(
        config,
        project,
        std::env::var_os("PATH"),
        display_detected(),
    )
}

fn display_detected() -> bool {
    !cfg!(target_os = "linux")
        || ["DISPLAY", "WAYLAND_DISPLAY"]
            .iter()
            .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
}

fn inspect(
    config: &ExmConfig,
    project: &Path,
    path: Option<std::ffi::OsString>,
    display: bool,
) -> TaskCapabilitySnapshot {
    let configured = !config.security.exec_user.trim().is_empty();
    let mut snapshot = TaskCapabilitySnapshot {
        schema_version: 1,
        execution_identity: TaskExecutionIdentity {
            configured,
            uid: None,
            gid: None,
            home: None,
        },
        project: None,
        capabilities: vec![terminal_interactive_capability(cfg!(unix))],
    };
    let identity = match crate::config::resolve_exec_identity(
        &config.security.exec_user,
        &config.security.exec_home,
    ) {
        Ok(identity) if !configured || cfg!(target_os = "linux") => identity,
        _ => {
            snapshot.capabilities.push(TaskCapability::new(
                "execution.identity",
                TaskCapabilityStatus::Forbidden,
                "执行身份配置无效或当前平台不支持；没有回落到网关身份",
                "检查 security.execUser/execHome；身份约束仅支持 Linux",
            ));
            snapshot.capabilities.push(TaskCapability::new(
                "workspace",
                TaskCapabilityStatus::Forbidden,
                "无法按配置的执行身份检查项目访问",
                "先修复执行身份配置",
            ));
            return snapshot;
        }
    };
    if let Some(identity) = &identity {
        snapshot.execution_identity.uid = Some(identity.uid);
        snapshot.execution_identity.gid = Some(identity.gid);
        snapshot.execution_identity.home = Some(identity.home.clone());
    } else {
        #[cfg(unix)]
        {
            snapshot.execution_identity.uid = Some(unsafe { libc::geteuid() });
            snapshot.execution_identity.gid = Some(unsafe { libc::getegid() });
        }
    }
    let mut shell_opts = crate::tools::ShellOpts::plain();
    shell_opts.confine_home = identity.as_ref().map(|value| value.home.clone());
    let cwd = match crate::tools::resolve_execution_cwd(project, &shell_opts) {
        Ok(cwd) => cwd,
        Err(_) => {
            snapshot.capabilities.push(TaskCapability::new(
                "workspace",
                TaskCapabilityStatus::Forbidden,
                "项目不可访问或越过执行身份 HOME 边界；未改到其他目录",
                "将项目绑定到可访问的批准目录；execUser 开启时须位于 execHome 内",
            ));
            return snapshot;
        }
    };
    snapshot.project = Some(cwd.to_string_lossy().into_owned());
    let directories: Vec<_> =
        std::env::split_paths(&path.unwrap_or_else(|| "/usr/bin:/bin".into()))
            .take(64)
            .map(|dir| {
                if dir.is_absolute() {
                    dir
                } else {
                    cwd.join(dir)
                }
            })
            .collect();
    let candidates = |name: &str| directories.iter().map(|dir| dir.join(name)).collect();
    let mut programs: Vec<_> = [
        (
            "runtime.shell",
            if cfg!(windows) { "cmd.exe" } else { "sh" },
        ),
        ("runtime.git", "git"),
        ("runtime.node", "node"),
        ("runtime.npm", "npm"),
        ("runtime.python", "python3"),
        ("runtime.pip", "pip3"),
        ("runtime.rust", "rustc"),
        ("runtime.cargo", "cargo"),
        ("runtime.compiler", "cc"),
        ("runtime.ffmpeg", "ffmpeg"),
        ("runtime.ffprobe", "ffprobe"),
        ("runtime.bwrap", "bwrap"),
        ("runtime.setpriv", "setpriv"),
    ]
    .into_iter()
    .map(|(name, binary)| Program {
        name,
        paths: candidates(binary),
    })
    .collect();
    let browser = if config.browser.executable.trim().is_empty() {
        crate::browser::find_browser("").into_iter().collect()
    } else {
        let hint = PathBuf::from(config.browser.executable.trim());
        vec![if hint.is_absolute() {
            hint
        } else {
            cwd.join(hint)
        }]
    };
    programs.push(Program {
        name: "runtime.browser",
        paths: browser,
    });
    let mut paths = vec![cwd.clone()];
    for program in &programs {
        paths.extend(program.paths.iter().cloned());
    }
    let target = identity.as_ref().map(|value| (value.uid, value.gid));
    let access = access_as(&paths, target);
    let identity_checked = access.is_ok();
    let mut identity_fact = TaskCapability::new(
        "execution.identity",
        if identity_checked {
            TaskCapabilityStatus::Ready
        } else {
            TaskCapabilityStatus::Unverified
        },
        if identity_checked {
            "只读访问检查使用实际 uid/gid；不代表操作系统隔离"
        } else {
            "未能按目标身份检查访问；未采用网关身份的结论"
        },
        "检查目标 uid/gid 与固定只读检查器的执行能力",
    );
    identity_fact.callable = identity_checked;
    identity_fact.verified = identity_checked;
    snapshot.capabilities.push(identity_fact);
    let project_access = access.as_ref().ok().and_then(|items| items.first());
    let readable = project_access.is_some_and(|item| item.dir && item.read && item.execute);
    let mut workspace = TaskCapability::new(
        "workspace",
        if readable {
            TaskCapabilityStatus::Ready
        } else if identity_checked {
            TaskCapabilityStatus::Forbidden
        } else {
            TaskCapabilityStatus::Unverified
        },
        if readable {
            "执行身份可读取并遍历项目；没有创建探针文件"
        } else {
            "执行身份无法读取/遍历项目，或访问检查未确认"
        },
        "检查目录权限、ACL、只读挂载及 execHome 边界",
    );
    workspace.callable = readable;
    workspace.verified = identity_checked;
    snapshot.capabilities.push(workspace);
    let writable = project_access.is_some_and(|item| item.dir && item.write && item.execute);
    let mut write = TaskCapability::new(
        "workspace.write",
        if writable {
            TaskCapabilityStatus::Ready
        } else if identity_checked {
            TaskCapabilityStatus::Forbidden
        } else {
            TaskCapabilityStatus::Unverified
        },
        "只读检查目录写入权限；不保证磁盘空间或实际创建成功",
        "检查项目所有权、只读挂载和空间配额",
    );
    write.callable = writable;
    write.verified = identity_checked;
    snapshot.capabilities.push(write);
    let mut index = 1;
    for program in programs {
        let end = index + program.paths.len();
        let checks = access.as_ref().ok().map(|items| &items[index..end]);
        let detected = program.paths.iter().any(|path| path.is_file())
            || checks.is_some_and(|items| items.iter().any(|item| item.file));
        let executable =
            checks.is_some_and(|items| items.iter().any(|item| item.file && item.execute));
        let inaccessible =
            detected || checks.is_some_and(|items| items.iter().any(|item| item.exists));
        let status = if !identity_checked || executable {
            TaskCapabilityStatus::Unverified
        } else if inaccessible {
            TaskCapabilityStatus::Forbidden
        } else {
            TaskCapabilityStatus::MissingDependency
        };
        let mut fact = TaskCapability::new(
            program.name,
            status,
            if executable {
                "目标身份可执行该程序；未启动程序，功能未验证"
            } else if !identity_checked {
                "无法确认目标身份下的依赖可访问性"
            } else if inaccessible {
                "检测到程序，但目标身份无权执行或遍历其路径"
            } else {
                "执行 PATH 或配置路径中未检测到可用程序"
            },
            "选择具备依赖的工作台，或在批准范围安装并修复目标身份的路径权限；功能验收须显式执行",
        );
        fact.detected = Some(detected);
        fact.callable = executable;
        if program.name == "runtime.browser" && !config.browser.headless && !display {
            fact.status = TaskCapabilityStatus::MissingDependency;
            fact.callable = false;
            fact.reason = "有界面浏览器没有显示环境；未启动浏览器".into();
            fact.remediation = Some("使用 headless 工作台或配置隔离显示环境".into());
        }
        snapshot.capabilities.push(fact);
        index = end;
    }
    let desktop_ready = config.computer.enabled && display;
    let mut desktop = TaskCapability::new(
        "runtime.display",
        if !config.computer.enabled {
            TaskCapabilityStatus::Disabled
        } else if !display {
            TaskCapabilityStatus::MissingDependency
        } else {
            TaskCapabilityStatus::Unverified
        },
        if !config.computer.enabled {
            "Computer Use 已禁用"
        } else if !display {
            "没有显示环境，不能执行桌面输入或截图"
        } else {
            "仅检测到显示环境声明；未连接桌面或执行输入"
        },
        "按需启用 computer 并提供隔离桌面；HTTP 抓取不等于网页交互",
    );
    desktop.detected = Some(display);
    desktop.callable = desktop_ready;
    snapshot.capabilities.push(desktop);
    let bwrap = snapshot
        .get("runtime.bwrap")
        .is_some_and(|fact| fact.callable);
    let isolated = config.sandbox.enabled() && config.sandbox.use_bwrap && bwrap;
    snapshot.capabilities.push(TaskCapability::new(
        "execution.isolation",
        if config.sandbox.strict() && !isolated {
            TaskCapabilityStatus::MissingDependency
        } else {
            TaskCapabilityStatus::Unverified
        },
        if isolated {
            "检测到 bubblewrap；隔离策略仍未通过实际验收"
        } else {
            "不能确认操作系统隔离；路径范围和环境净化不等于宿主/网络隔离"
        },
        "使用明确隔离后端并执行隔离验收；不得自动提权或静默回落宿主执行",
    ));
    snapshot
}

/// Plugin facts come from the existing registry; this never starts or installs a plugin.
pub fn append_plugin_capabilities(
    snapshot: &mut TaskCapabilitySnapshot,
    manager: &crate::plugin::PluginManager,
) {
    for entry in manager.list() {
        let (status, reason) = if !entry.enabled {
            (
                TaskCapabilityStatus::Disabled,
                "来源插件已禁用；旧工具声明不构成授权",
            )
        } else if entry.error.is_some() {
            (
                TaskCapabilityStatus::Failed,
                "来源插件装载或运行失败；请查看脱敏诊断",
            )
        } else if entry.form == "process"
            && !manager
                .provider_of(&entry.manifest.id)
                .and_then(|provider| provider.tool_provider())
                .is_some_and(|tools| tools.ready())
        {
            (
                TaskCapabilityStatus::MissingDependency,
                "来源进程插件未就绪；查询没有启动它",
            )
        } else {
            (
                TaskCapabilityStatus::Unverified,
                "插件已登记；功能尚未执行验收",
            )
        };
        snapshot.capabilities.push(TaskCapability::new(
            &format!("plugin.{}", entry.manifest.id),
            status,
            reason,
            "检查插件状态、依赖和当前工具授权；查询不会启用或安装插件",
        ));
        if matches!(
            status,
            TaskCapabilityStatus::Disabled
                | TaskCapabilityStatus::Failed
                | TaskCapabilityStatus::MissingDependency
        ) {
            for name in entry.tools_snapshot.iter().cloned().chain(
                entry
                    .manifest
                    .tools
                    .iter()
                    .map(|tool| crate::plugin::namespaced(&entry.manifest.id, &tool.name)),
            ) {
                let name = format!("tool.{name}");
                snapshot.capabilities.retain(|item| item.name != name);
                snapshot.capabilities.push(TaskCapability::new(
                    &name,
                    status,
                    reason,
                    "修复来源插件；技能或旧工具表不能授予额外权限",
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PluginManifest;
    use crate::plugin::{PluginProvider, ToolProvider};
    use serde_json::Value;
    use std::sync::Arc;

    #[test]
    fn interactive_terminal_platform_fact_never_claims_verified_or_grants_plain_terminal_permission(
    ) {
        for unix in [false, true] {
            let fact = terminal_interactive_capability(unix);
            assert_eq!(fact.name, "runtime.terminal_interactive");
            assert_eq!(
                fact.status,
                if unix {
                    TaskCapabilityStatus::Unverified
                } else {
                    TaskCapabilityStatus::Disabled
                }
            );
            assert!(!fact.callable && !fact.verified);
            assert!(fact.detected.is_none());
        }
    }

    struct EmptyTools;
    impl ToolProvider for EmptyTools {
        fn tool_specs(&self) -> Vec<crate::config::CustomTool> {
            Vec::new()
        }
        fn call_tool(&self, _name: &str, _args: &Value) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }
    struct EmptyPlugin(PluginManifest, Arc<EmptyTools>);
    impl PluginProvider for EmptyPlugin {
        fn manifest(&self) -> &PluginManifest {
            &self.0
        }
        fn tool_provider(&self) -> Option<Arc<dyn ToolProvider>> {
            Some(self.1.clone())
        }
    }

    #[cfg(unix)]
    #[test]
    fn detects_missing_and_non_executable_without_running_candidates() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("exm-capability-{}", uuid::Uuid::new_v4()));
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let node = bin.join("node");
        std::fs::write(&node, b"not executed").unwrap();
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut config = ExmConfig::load(&root);
        config.workspace_root = root.clone();
        let browser = root.join("browser");
        let marker = root.join("browser-was-started");
        std::fs::write(
            &browser,
            format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&browser, std::fs::Permissions::from_mode(0o755)).unwrap();
        config.browser.executable = browser.display().to_string();
        config.browser.headless = false;
        config.computer.enabled = true;

        let snapshot = inspect(&config, &root, Some(bin.into_os_string()), false);
        let node = snapshot.get("runtime.node").unwrap();
        assert_eq!(node.detected, Some(true));
        assert_eq!(node.status, TaskCapabilityStatus::Forbidden);
        assert!(!node.callable);
        let python = snapshot.get("runtime.python").unwrap();
        assert_eq!(python.detected, Some(false));
        assert_eq!(python.status, TaskCapabilityStatus::MissingDependency);
        for name in ["runtime.ffmpeg", "runtime.ffprobe"] {
            let media = snapshot.get(name).unwrap();
            assert_eq!(media.status, TaskCapabilityStatus::MissingDependency);
            assert!(!media.callable);
        }
        let browser = snapshot.get("runtime.browser").unwrap();
        assert_eq!(browser.detected, Some(true));
        assert_eq!(browser.status, TaskCapabilityStatus::MissingDependency);
        assert_eq!(
            snapshot.get("runtime.display").unwrap().status,
            TaskCapabilityStatus::MissingDependency
        );
        assert!(
            !marker.exists(),
            "capability query must not start the browser"
        );
        let terminal = snapshot.clone().with_tools(vec![CapabilityItem {
            name: "tool.terminal".into(),
            status: CapabilityStatus::Available,
            reason: None,
        }]);
        assert!(
            terminal.get("tool.terminal").is_some(),
            "missing shell dependency must not hide terminal"
        );
        assert_eq!(
            terminal.get("tool.terminal").unwrap().status,
            TaskCapabilityStatus::MissingDependency
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn capability_status_and_environment_never_expand_authorization() {
        let root =
            std::env::temp_dir().join(format!("exm-capability-auth-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut config = ExmConfig::load(&root);
        config.workspace_root = root.clone();
        let base = inspect(&config, &root, std::env::var_os("PATH"), false);
        let snapshot = base.with_tools(vec![CapabilityItem {
            name: "tool.terminal".into(),
            status: CapabilityStatus::Forbidden,
            reason: Some("个体未授权".into()),
        }]);
        let terminal = snapshot.get("tool.terminal").unwrap();
        assert_eq!(terminal.status, TaskCapabilityStatus::Forbidden);
        assert!(!terminal.callable);
        assert!(!terminal.verified);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn disabled_plugin_is_reported_without_starting_it() {
        let root =
            std::env::temp_dir().join(format!("exm-plugin-capability-{}", uuid::Uuid::new_v4()));
        let manager = crate::plugin::PluginManager::new(root);
        let manifest = PluginManifest {
            id: "capability-fixture".into(),
            name: "fixture".into(),
            ..Default::default()
        };
        manager.register_builtin_late(Box::new(EmptyPlugin(manifest, Arc::new(EmptyTools))));
        assert!(manager.set_enabled("capability-fixture", false));
        let mut snapshot = TaskCapabilitySnapshot {
            schema_version: 1,
            execution_identity: TaskExecutionIdentity {
                configured: false,
                uid: None,
                gid: None,
                home: None,
            },
            project: None,
            capabilities: Vec::new(),
        };
        append_plugin_capabilities(&mut snapshot, &manager);
        assert_eq!(
            snapshot.get("plugin.capability-fixture").unwrap().status,
            TaskCapabilityStatus::Disabled
        );
        assert!(manager.provider_of("capability-fixture").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn project_access_is_checked_as_the_configured_execution_identity() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } != 0 {
            return;
        }
        let root =
            std::env::temp_dir().join(format!("exm-capability-identity-{}", uuid::Uuid::new_v4()));
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&project, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut config = ExmConfig::load(&root);
        config.security.exec_user = "65534".into();
        config.security.exec_home = root.display().to_string();
        let snapshot = inspect(&config, &project, std::env::var_os("PATH"), true);
        assert_eq!(
            snapshot.get("execution.identity").unwrap().status,
            TaskCapabilityStatus::Ready
        );
        assert_eq!(
            snapshot.get("workspace").unwrap().status,
            TaskCapabilityStatus::Forbidden
        );
        assert!(!snapshot.get("workspace").unwrap().callable);
        let _ = std::fs::remove_dir_all(root);
    }
}
