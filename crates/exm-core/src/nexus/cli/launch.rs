use super::LinkTarget;
use anyhow::{ensure, Context, Result};
use std::{
    env,
    path::{Path, PathBuf},
};
use tokio::process::Command;

const KEY_ENV: &str = "EXM_NEXUS_CLI_API_KEY";

fn filename(kind: &str) -> String {
    format!("{kind}{}", env::consts::EXE_SUFFIX)
}

fn builtin(kind: &str, name: &str) -> bool {
    name.is_empty() || name == kind || (cfg!(windows) && name.eq_ignore_ascii_case(&filename(kind)))
}

pub(super) fn native_command(link: &LinkTarget) -> bool {
    let value = link.command.trim();
    if builtin(&link.kind, value) {
        return true;
    }
    let path = Path::new(value);
    let expected = filename(&link.kind);
    path.is_absolute()
        && !value.chars().any(char::is_control)
        && path
            .file_name()
            .and_then(|v| v.to_str())
            .is_some_and(|name| {
                let matches = if cfg!(windows) {
                    name.eq_ignore_ascii_case(&expected)
                } else {
                    name == expected
                };
                matches && value.ends_with(name)
            })
}

pub(super) struct Executable {
    program: PathBuf,
    script: Option<PathBuf>,
}

impl Executable {
    pub(super) fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        // Node 包装器和版本探测均不得继承预加载脚本或上次子进程的私有密钥。
        command.env_remove("NODE_OPTIONS").env_remove(KEY_ENV);
        if let Some(script) = &self.script {
            command.arg(script);
        }
        command
    }
}

fn executable(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    meta.is_file()
}

/// 只检查绝对 PATH 目录。Windows 不调用 .cmd/.ps1 包装器，也不搜索工作目录。
pub(super) fn resolve(link: &LinkTarget) -> Result<Executable> {
    let name = link.command.trim();
    if !builtin(&link.kind, name) {
        let program = PathBuf::from(name);
        ensure!(
            native_command(link) && executable(&program),
            "CLI 原生可执行文件不可用"
        );
        return Ok(Executable {
            program,
            script: None,
        });
    }
    let dirs: Vec<_> = env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .filter(|p| p.is_absolute())
        .collect();
    find(&link.kind, &dirs).context("未找到原生 CLI，请检查安装目录和 PATH")
}

fn find(kind: &str, dirs: &[PathBuf]) -> Option<Executable> {
    let name = filename(kind);
    for dir in dirs {
        let program = dir.join(&name);
        if executable(&program) {
            return Some(Executable {
                program,
                script: None,
            });
        }
        #[cfg(windows)]
        {
            let modules = dir.join("node_modules");
            let arch = if cfg!(target_arch = "aarch64") {
                "arm64"
            } else {
                "x64"
            };
            let triple = if arch == "arm64" {
                "aarch64-pc-windows-msvc"
            } else {
                "x86_64-pc-windows-msvc"
            };
            let native = match kind {
                "codex" => format!("@openai/codex/node_modules/@openai/codex-win32-{arch}/vendor/{triple}/bin/codex.exe"),
                "claude" => "@anthropic-ai/claude-code/bin/claude.exe".into(),
                "opencode" => format!("opencode-ai/node_modules/opencode-windows-{arch}/bin/opencode.exe"),
                _ => return None,
            };
            let program = modules.join(native);
            if executable(&program) {
                return Some(Executable {
                    program,
                    script: None,
                });
            }
        }
    }
    #[cfg(windows)]
    {
        let entries: &[&str] = match kind {
            "codex" => &["@openai/codex/bin/codex.js"],
            "claude" => &[
                "@anthropic-ai/claude-code/cli.js",
                "@anthropic-ai/claude-code/cli-wrapper.cjs",
            ],
            "opencode" => &["opencode-ai/bin/opencode"],
            _ => return None,
        };
        let program = dirs
            .iter()
            .map(|dir| dir.join("node.exe"))
            .find(|p| executable(p))?;
        for dir in dirs {
            for entry in entries {
                let script = dir.join("node_modules").join(entry);
                if script.is_file() {
                    return Some(Executable {
                        program,
                        script: Some(script),
                    });
                }
            }
        }
    }
    None
}

pub(super) fn configure(command: &mut Command, link: &LinkTarget) {
    let provider = link.cli_provider.trim();
    let model = link.cli_model.trim();
    let base = link.cli_base_url.trim().trim_end_matches('/');
    let mut selected = model.to_owned();
    match link.kind.as_str() {
        "codex" => {
            command.args([
                "exec",
                "--json",
                "--ephemeral",
                "--sandbox",
                "read-only",
                "--skip-git-repo-check",
            ]);
            for setting in [
                "approval_policy=\"never\"",
                "analytics.enabled=false",
                "feedback.enabled=false",
                "features.goals=false",
                "features.shell_tool=false",
                "features.unified_exec=false",
                "features.multi_agent=false",
                "features.multi_agent_v2=false",
                "features.apps=false",
                "features.plugins=false",
                "features.hooks=false",
                "features.image_generation=false",
                "features.view_image=false",
                "mcp_servers={}",
                "web_search=\"disabled\"",
            ] {
                command.args(["-c", setting]);
            }
            if !link.cli_profile.trim().is_empty() {
                command.args(["--profile", link.cli_profile.trim()]);
            }
            if !link.cli_effort.trim().is_empty() {
                command.arg("-c").arg(format!(
                    "model_reasoning_effort=\"{}\"",
                    link.cli_effort.trim()
                ));
            }
            if !provider.is_empty() {
                command.env(KEY_ENV, &link.api_key).env_remove("OPENAI_API_KEY").env_remove("CODEX_API_KEY")
                    .args(["--ignore-user-config", "-c", "model_provider=\"exmachina\"", "-c"])
                    .arg(format!(r#"model_providers.exmachina={{name="EXMACHINA",wire_api="responses",env_key="{KEY_ENV}",base_url="{base}"}}"#));
            }
        }
        "claude" => {
            command.env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
            command.args([
                "-p",
                "--output-format",
                "json",
                "--no-session-persistence",
                "--permission-mode",
                "dontAsk",
                "--tools",
                "",
                "--strict-mcp-config",
                "--mcp-config",
                r#"{"mcpServers":{}}"#,
                "--disable-slash-commands",
                "--setting-sources",
                "user",
                "--settings",
                r#"{"disableAllHooks":true}"#,
            ]);
            if !provider.is_empty() {
                for key in [
                    "ANTHROPIC_API_KEY",
                    "ANTHROPIC_AUTH_TOKEN",
                    "CLAUDE_CODE_OAUTH_TOKEN",
                    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
                    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
                    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
                    "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
                    "CLAUDE_CODE_USE_BEDROCK",
                    "CLAUDE_CODE_USE_VERTEX",
                    "CLAUDE_CODE_USE_FOUNDRY",
                    "ANTHROPIC_CUSTOM_HEADERS",
                    "ANTHROPIC_MODEL",
                ] {
                    command.env_remove(key);
                }
                let key = if provider == "anthropic" {
                    "ANTHROPIC_API_KEY"
                } else {
                    "ANTHROPIC_AUTH_TOKEN"
                };
                command
                    .arg("--bare")
                    .env("ANTHROPIC_BASE_URL", base)
                    .env(key, &link.api_key);
            }
        }
        "opencode" => {
            // 显式标题避免 OpenCode 为自动命名会话再单独发送一遍完整输入。
            command.args(["run", "--format", "json", "--title", "EXMACHINA"]);
            let mut config = serde_json::json!({"permission":{"*":"deny"},"share":"disabled","autoupdate":false});
            if !provider.is_empty() {
                let sdk = if provider == "anthropic" {
                    "@ai-sdk/anthropic"
                } else {
                    "@ai-sdk/openai-compatible"
                };
                config["enabled_providers"] = serde_json::json!(["exmachina"]);
                config["provider"] = serde_json::json!({"exmachina":{
                    "npm":sdk, "name":"EXMACHINA",
                    "options":{"baseURL":base,"apiKey":format!("{{env:{KEY_ENV}}}")},
                    "models":{(model):{"name":model}}
                }});
                selected = format!("exmachina/{model}");
                command.env(KEY_ENV, &link.api_key);
            }
            command.env("OPENCODE_CONFIG_CONTENT", config.to_string());
        }
        _ => unreachable!("validated CLI"),
    }
    if !selected.is_empty() {
        command.arg("--model").arg(selected);
    }
    if link.kind == "codex" {
        command.arg("-");
    }
}
