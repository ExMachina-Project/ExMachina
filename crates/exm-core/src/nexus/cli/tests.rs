use super::*;
use std::{fs, path::PathBuf};

/// 用宿主构建工具链生成独立的无联网测试进程，不改进程 PATH 或本机 CLI 配置。
pub(crate) fn cli_fixture(kind: &str, root: &Path) -> LinkTarget {
    assert!(matches!(kind, "codex" | "claude" | "opencode"));
    let dir = root.join("fixture cli");
    fs::create_dir_all(&dir).unwrap();
    let program = dir.join(format!("{kind}{}", std::env::consts::EXE_SUFFIX));
    if !program.exists() {
        // 同一测试进程只编译一次，临时目录仍各自隔离，也不会留下常驻可执行文件。
        static FIXTURE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
        let bytes = FIXTURE.get_or_init(|| {
            let mut compiler = std::process::Command::new(
                std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()),
            );
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                compiler.creation_flags(0x08000000);
            }
            let result = compiler
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .args(["--edition=2021", "--crate-name", "nexus_cli_fixture"])
                .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/nexus/cli/fixture.rs"))
                .arg("-o")
                .arg(&program)
                .status()
                .unwrap();
            assert!(result.success());
            fs::read(&program).unwrap()
        });
        if !program.exists() {
            fs::write(&program, bytes).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
            }
        }
    }
    LinkTarget {
        kind: kind.into(),
        id: format!("fixture-{kind}"),
        name: "fixture".into(),
        command: program.to_string_lossy().into_owned(),
        ..Default::default()
    }
}

struct WorkDir(PathBuf);
impl WorkDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("exm-nexus-cli-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn native(kind: &str) -> LinkTarget {
    LinkTarget {
        kind: kind.into(),
        ..Default::default()
    }
}

fn provider(kind: &str, protocol: &str) -> LinkTarget {
    LinkTarget {
        cli_model: "team/chat".into(),
        cli_provider: protocol.into(),
        cli_base_url: "http://127.0.0.1:3456/v1/".into(),
        api_key: "fixture-key".into(),
        ..native(kind)
    }
}

fn configured(
    link: &LinkTarget,
) -> (
    Vec<String>,
    std::collections::BTreeMap<String, Option<String>>,
) {
    validate_cli_settings(link).unwrap();
    let mut command = Command::new(&link.kind);
    launch::configure(&mut command, link);
    let command = command.as_std();
    (
        command
            .get_args()
            .map(|s| s.to_str().unwrap().into())
            .collect(),
        command
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_str().unwrap().into(),
                    v.map(|v| v.to_str().unwrap().into()),
                )
            })
            .collect(),
    )
}

#[test]
fn only_native_programs_and_typed_settings_are_accepted() {
    for kind in ["custom", "exmachina", "other"] {
        assert!(validate_cli_settings(&native(kind)).is_err());
    }
    for kind in ["codex", "claude", "opencode"] {
        let mut link = native(kind);
        link.command = kind.into();
        validate_cli_settings(&link).unwrap();
        let (args, _) = configured(&link);
        assert!(!args.iter().any(|a| matches!(
            a.as_str(),
            "--model" | "--profile" | "--continue" | "--resume"
        )));
        for bad in [
            "other",
            "codex exec",
            "../codex",
            "./claude",
            "cmd /c",
            "opencode.cmd",
            "codex --help",
        ] {
            link.command = bad.into();
            assert!(validate_cli_settings(&link).is_err());
        }
        link.command.clear();
        for value in ["--config", "a b", "a\n--unsafe", "a$()", &"a".repeat(257)] {
            link.cli_model = value.into();
            assert!(validate_cli_settings(&link).is_err());
        }
        link.cli_model = "provider/model:v1@stable".into();
        link.cli_profile = "demo".into();
        link.cli_effort = "xhigh".into();
        assert_eq!(validate_cli_settings(&link).is_ok(), kind == "codex");
        if kind == "codex" {
            let (args, _) = configured(&link);
            assert!(args.windows(2).any(|pair| pair == ["--profile", "demo"]));
            assert!(args
                .windows(2)
                .any(|pair| pair == ["--model", "provider/model:v1@stable"]));
            assert!(args
                .iter()
                .any(|arg| arg == r#"model_reasoning_effort="xhigh""#));
            link.cli_effort = "unsafe".into();
            assert!(validate_cli_settings(&link).is_err());
            link.cli_effort.clear();
            link.cli_profile = "../outside".into();
            assert!(validate_cli_settings(&link).is_err());
        }
    }
}

#[test]
fn overrides_require_complete_settings_and_safe_base_urls() {
    let mut link = provider("codex", "responses");
    for url in [
        "https://example.org/base",
        "http://localhost:1234",
        "http://[::1]/v1",
        "http://127.0.0.2/",
    ] {
        link.cli_base_url = url.into();
        validate_cli_settings(&link).unwrap();
    }
    for url in [
        "",
        "http://example.org",
        "http://localhost.example.org",
        "ftp://localhost",
        "https://user:secret@example.org/",
        "https://@example.org",
        "https://example.org/#fragment",
        "https://example.org?x",
        "https://example.org/{env:secret}",
        "https://example.org/\"x\"",
    ] {
        link.cli_base_url = url.into();
        assert!(validate_cli_settings(&link).is_err());
    }
    let configured = provider("codex", "responses");
    for invalid in [
        LinkTarget {
            cli_profile: "other".into(),
            ..configured.clone()
        },
        LinkTarget {
            cli_model: String::new(),
            ..configured.clone()
        },
        LinkTarget {
            cli_provider: String::new(),
            ..configured.clone()
        },
        LinkTarget {
            api_key: String::new(),
            ..configured.clone()
        },
        LinkTarget {
            api_key: "bad\nvalue".into(),
            ..configured.clone()
        },
        provider("codex", "anthropic"),
        provider("claude", "responses"),
        provider("opencode", "anthropic-bearer"),
    ] {
        assert!(validate_cli_settings(&invalid).is_err());
    }
}

#[test]
fn native_protocols_keep_credentials_out_of_argv_and_disable_tools() {
    for (kind, protocol) in [
        ("codex", "responses"),
        ("claude", "anthropic"),
        ("claude", "anthropic-bearer"),
        ("opencode", "anthropic"),
        ("opencode", "openai-compatible"),
    ] {
        let link = provider(kind, protocol);
        let (args, env) = configured(&link);
        assert!(args.iter().all(|arg| !arg.contains(&link.api_key)));
        let key = match (kind, protocol) {
            ("claude", "anthropic") => "ANTHROPIC_API_KEY",
            ("claude", _) => "ANTHROPIC_AUTH_TOKEN",
            _ => "EXM_NEXUS_CLI_API_KEY",
        };
        assert_eq!(env[key].as_deref(), Some(link.api_key.as_str()));
        match kind {
            "codex" => {
                assert!(args.windows(2).any(|p| p == ["--sandbox", "read-only"]));
                assert!(args.iter().any(|arg| arg == "features.shell_tool=false"));
                assert!(args.iter().any(|arg| arg == "mcp_servers={}"));
                assert!(args
                    .iter()
                    .any(|arg| arg.contains(r#"wire_api="responses""#) && arg.contains(key)));
            }
            "claude" => {
                assert!(args.windows(2).any(|p| p == ["--tools", ""]));
                assert!(args.iter().any(|arg| arg == "--strict-mcp-config"));
                assert_eq!(
                    env["ANTHROPIC_BASE_URL"].as_deref(),
                    Some("http://127.0.0.1:3456/v1")
                );
                let other = if key == "ANTHROPIC_API_KEY" {
                    "ANTHROPIC_AUTH_TOKEN"
                } else {
                    "ANTHROPIC_API_KEY"
                };
                assert_eq!(env[other], None);
            }
            _ => {
                assert!(args
                    .windows(2)
                    .any(|p| p == ["--model", "exmachina/team/chat"]));
                let raw = env["OPENCODE_CONFIG_CONTENT"].as_deref().unwrap();
                assert!(!raw.contains(&link.api_key));
                let config: serde_json::Value = serde_json::from_str(raw).unwrap();
                assert_eq!(config["permission"]["*"], "deny");
                assert_eq!(
                    config["provider"]["exmachina"]["options"]["apiKey"],
                    "{env:EXM_NEXUS_CLI_API_KEY}"
                );
            }
        }
    }
}

#[test]
fn only_completed_final_messages_are_accepted() {
    let codex = br#"{"type":"item.completed","item":{"type":"agent_message","text":"early"}}
{"type":"item.completed","item":{"type":"reasoning","text":"hidden"}}
{"type":"item.completed","item":{"type":"agent_message","text":"done"}}
{"type":"turn.completed"}"#;
    assert_eq!(response::parse("codex", codex).unwrap(), "done");
    let opencode = br#"{"type":"text","part":{"text":"early"}}
{"type":"step_finish","part":{"reason":"tool-calls"}}
{"type":"step_start"}
{"type":"text","part":{"text":"done"}}
{"type":"step_finish","part":{"reason":"stop"}}"#;
    assert_eq!(response::parse("opencode", opencode).unwrap(), "done");
    for (kind, bad) in [
        (
            "codex",
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"secret"}}"#,
        ),
        (
            "claude",
            r#"{"type":"result","subtype":"success","is_error":true,"result":"secret"}"#,
        ),
        ("opencode", r#"{"type":"error","error":"secret"}"#),
        ("codex", "secret"),
    ] {
        let error = response::parse(kind, bad.as_bytes()).unwrap_err();
        assert!(!format!("{error:#}").contains("secret"));
    }
}

#[tokio::test]
async fn native_process_reads_stdin_in_workspace_and_probe_never_starts_it() {
    let root = WorkDir::new();
    let prompt = "历史\n$(&) | exm ; --model other\n最后一条";
    for kind in ["codex", "claude", "opencode"] {
        let workspace = root.0.join(kind);
        let mut link = cli_fixture(kind, &workspace);
        if kind == "opencode" {
            link = LinkTarget {
                command: link.command,
                ..provider(kind, "openai-compatible")
            };
        }
        probe(&link).unwrap();
        assert!(!workspace.join("cli-started").exists());
        assert_eq!(
            execute_cli_agent(&link, prompt, &workspace, "")
                .await
                .unwrap(),
            "fixture-reply"
        );
        assert_eq!(
            fs::read_to_string(workspace.join("cli-input")).unwrap(),
            prompt
        );
    }
}

#[tokio::test]
async fn unsupported_opencode_versions_and_oversize_prompts_never_receive_input_or_credentials() {
    let root = WorkDir::new();
    let program = cli_fixture("opencode", &root.0);
    let link = LinkTarget {
        command: program.command,
        ..provider("opencode", "anthropic")
    };
    for version in ["2.0.0", "0.9.2", "", "1.", "1.abc", "1.2.3\n2.0.0"] {
        fs::write(root.0.join("cli-version"), version).unwrap();
        let error = execute_cli_agent(&link, "private", &root.0, "")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("1.x"), "{version} {error}");
        assert!(!root.0.join("cli-input").exists());
        assert!(!Path::new(&fs::read_to_string(root.0.join("cli-home")).unwrap()).exists());
    }
    fs::write(root.0.join("cli-version"), "v1.19.6").unwrap();
    assert!(
        execute_cli_agent(&link, &"x".repeat(MAX_PROMPT_BYTES + 1), &root.0, "")
            .await
            .is_err()
    );
    assert!(!root.0.join("cli-input").exists());
    assert_eq!(
        execute_cli_agent(&link, "valid", &root.0, "")
            .await
            .unwrap(),
        "fixture-reply"
    );
    let first_home = fs::read_to_string(root.0.join("cli-home")).unwrap();
    assert!(!Path::new(&first_home).exists());
    assert!(execute_cli_agent(&link, "FIXTURE-FAIL", &root.0, "")
        .await
        .is_err());
    let second_home = fs::read_to_string(root.0.join("cli-home")).unwrap();
    assert_ne!(first_home, second_home);
    assert!(!Path::new(&second_home).exists());
}

#[tokio::test]
async fn cancellation_timeout_and_bad_process_output_fail_closed() {
    let root = WorkDir::new();
    let link = cli_fixture("codex", &root.0);
    for input in ["FIXTURE-FAIL", "FIXTURE-OVERFLOW"] {
        let err = execute_cli_agent(&link, input, &root.0, "")
            .await
            .unwrap_err();
        assert!(!format!("{err:#}").contains("fixture-secret-error"));
    }
    let session = uuid::Uuid::new_v4().to_string();
    let _guard = round_trace::RoundGuard::begin(&session);
    let mut command = launch::resolve(&link).unwrap().command();
    command.current_dir(&root.0);
    launch::configure(&mut command, &link);
    assert!(run(command, Some("SLEEP-SPAWN-TEST"), &session, 0)
        .await
        .unwrap_err()
        .to_string()
        .contains("超时"));
    let marker = root.0.join("cli-started");
    let _ = fs::remove_file(&marker);
    let program = cli_fixture("opencode", &root.0);
    let opencode = LinkTarget {
        command: program.command,
        ..provider("opencode", "anthropic")
    };
    let stop = async {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(round_trace::request_cancel(&session));
    };
    let request = execute_cli_agent(&opencode, "SLEEP-SPAWN-TEST", &root.0, &session);
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(request, stop)
    })
    .await
    .unwrap();
    assert!(result.unwrap_err().to_string().contains("停止"));
    assert!(!Path::new(&fs::read_to_string(root.0.join("cli-home")).unwrap()).exists());
    assert!(execute_cli_agent(&link, "late", &root.0, &session)
        .await
        .is_err());
    assert!(!root.0.join("cli-finished").exists());
}
