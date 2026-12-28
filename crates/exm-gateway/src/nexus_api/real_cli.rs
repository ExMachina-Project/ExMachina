//! 仅由 scripts/nexus_cli_smoke.py 在独立进程、空白目录和本机假服务下执行。
use super::routes;
use crate::AppState;
use axum::{body::Body, http::Request};
use exm_core::{config::ExmConfig, types::MessageRole, Core};
use serde_json::{json, Value};
use std::{env, fs, path::PathBuf, sync::Arc};
use tower::ServiceExt;

fn isolated_workspace() -> PathBuf {
    let root =
        PathBuf::from(env::var_os("EXM_SMOKE_ROOT").expect("请用 scripts/nexus_cli_smoke.py 运行"));
    assert!(
        root.is_absolute()
            && root
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("exm-nexus-loopback-")
    );
    let root = root.canonicalize().unwrap();
    assert_eq!(root, env::current_dir().unwrap().canonicalize().unwrap());
    for key in [
        "HOME",
        "USERPROFILE",
        "CODEX_HOME",
        "CLAUDE_CONFIG_DIR",
        "APPDATA",
        "LOCALAPPDATA",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
        "TMP",
        "TEMP",
        "TMPDIR",
    ] {
        let path = PathBuf::from(env::var_os(key).unwrap())
            .canonicalize()
            .unwrap();
        assert_eq!(path.parent(), Some(root.as_path()), "{key}");
        assert!(fs::read_dir(path).unwrap().next().is_none(), "{key}");
    }
    for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        let proxy = env::var(key).unwrap();
        let port = proxy
            .strip_prefix("http://127.0.0.1:")
            .unwrap()
            .parse::<u16>()
            .unwrap();
        assert_ne!(port, 0);
    }
    assert_eq!(env::var("NO_PROXY").unwrap(), "127.0.0.1");
    for (key, _) in env::vars_os() {
        let key = key.to_string_lossy().to_ascii_uppercase();
        assert!(!key.starts_with("EXM_") || key.starts_with("EXM_SMOKE_"));
        assert!(
            !key.starts_with("ANTHROPIC_")
                && !key.starts_with("OPENAI_")
                && !key.contains("API_KEY")
                && !key.contains("TOKEN")
                && key != "NODE_OPTIONS"
        );
    }
    // create_dir 拒绝复用已有项目或链接，Core 只能从这个新目录加载配置。
    let workspace = root.join("workspace");
    fs::create_dir(&workspace).unwrap();
    workspace
}

async fn request(state: &AppState, method: &str, uri: &str, body: Value, secret: &str) -> Value {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = routes()
        .with_state(state.clone())
        .oneshot(req)
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(!value.to_string().contains(secret));
    assert!(
        status.is_success() && value["ok"] == true,
        "{method} {uri} {status} {value}"
    );
    value
}

#[tokio::test]
#[ignore = "仅由 scripts/nexus_cli_smoke.py 启动真实 CLI（回环假服务）"]
async fn gateway_cli_loopback() {
    let workspace = isolated_workspace();
    let provider = env::var("EXM_SMOKE_PROVIDER").unwrap();
    let port = env::var("EXM_SMOKE_PORT").unwrap().parse::<u16>().unwrap();
    assert_ne!(port, 0);
    // 不接收任意 URL 或外部凭据。地址、路径和测试密钥由白名单协议构造。
    let (kind, protocol, path) = match provider.as_str() {
        "responses" => ("codex", "responses", "/v1"),
        "anthropic" | "anthropic-bearer" => ("claude", provider.as_str(), ""),
        "opencode-openai-compatible" => ("opencode", "openai-compatible", "/v1"),
        "opencode-anthropic" => ("opencode", "anthropic", "/v1"),
        "opencode-default" => ("opencode", "", "/v1"),
        _ => panic!("未知回环协议"),
    };
    // 只在上面验证过的空白临时目录写入合法配置。刻意保留空白，检测 CLI 覆盖或重写。
    let (home, file, original) = match kind {
        "codex" => ("CODEX_HOME", "config.toml", "# isolated CLI settings\n"),
        "claude" => ("CLAUDE_CONFIG_DIR", "settings.json", "{  }\n"),
        "opencode" => ("XDG_CONFIG_HOME", "opencode/opencode.json", "{  }\n"),
        _ => unreachable!(),
    };
    let settings = PathBuf::from(env::var_os(home).unwrap()).join(file);
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let base = format!("http://127.0.0.1:{port}{path}");
    let secret = format!("exm-fixture-key-{provider}");
    let model = format!("exm-fixture-model-{provider}");
    let local_auth = protocol.is_empty();
    let auth_file = PathBuf::from(env::var_os("XDG_DATA_HOME").unwrap()).join("opencode/auth.json");
    let auth = json!({"fixture":{"type":"api", "key":secret}}).to_string();
    let original = if local_auth {
        fs::create_dir_all(auth_file.parent().unwrap()).unwrap();
        fs::write(&auth_file, &auth).unwrap();
        json!({
            "enabled_providers":["fixture"], "model":format!("fixture/{model}"),
            "provider":{"fixture":{
                "npm":"@ai-sdk/openai-compatible", "name":"Fixture",
                "options":{"baseURL":base}, "models":{(model.clone()):{"name":model}}
            }}
        })
        .to_string()
    } else {
        original.to_owned()
    };
    fs::write(&settings, &original).unwrap();
    let command = PathBuf::from(env::var_os("EXM_SMOKE_COMMAND").unwrap());
    assert!(command.is_absolute() && command.is_file());
    let mut config = ExmConfig::load(&workspace);
    config.agents_dir = workspace.join("registry");
    config.data_dir = workspace.join("data");
    config.memory_enabled = false;
    config.use_mock = false;
    config.llm.base_url.clear();
    config.llm_profiles.clear();
    assert!(config.llm.api_key.is_empty() && config.llm.api_keys.is_empty());
    let core = Arc::new(Core::with_config(config).unwrap());
    let state = AppState { core: core.clone() };
    let mut definition = json!({
        "id":"loopback", "name":"Loopback", "kind":kind, "enabled":true, "command":command,
    });
    if !local_auth {
        definition["cliProvider"] = json!(protocol);
        definition["cliBaseUrl"] = json!(base);
        definition["cliModel"] = json!(model);
        definition["apiKey"] = json!(secret);
    }
    let link = request(&state, "POST", "/api/nexus/links", definition, &secret).await;
    assert_eq!(link["link"]["apiKeyConfigured"], !local_auth);
    assert!(link["link"].get("apiKey").is_none());
    if !local_auth {
        assert_eq!(link["link"]["cliProvider"], protocol);
        assert_eq!(link["link"]["cliBaseUrl"], base);
        assert_eq!(link["link"]["cliModel"], model);
    }
    core.registry().upsert_single(serde_json::from_value(json!({
        "identifier":"loopback-agent", "name":"Loopback", "domain":"test", "tier":"orchestrator",
        "description":"isolated", "tools":[]
    })).unwrap(), Some("EXM-LOOPBACK-IDENTITY".into())).unwrap();
    let edge = request(
        &state,
        "PUT",
        "/api/nexus/edges",
        json!({
            "action":"bind", "agentId":"loopback-agent", "linkId":"loopback", "linkMode":"backend"
        }),
        &secret,
    )
    .await;
    assert_eq!(edge["linkMode"], "backend");
    let session = core
        .create_session_for_target_in("loopback", "single:loopback-agent", None)
        .unwrap()
        .id;
    let question = format!("EXM-LOOPBACK-INPUT-{provider}-你好");
    let result = core.chat(&session, &question).await;
    assert!(
        fs::read(&settings).unwrap() == original.as_bytes(),
        "{kind} 的原配置发生变化"
    );
    if kind == "opencode" {
        assert_eq!(
            fs::read_dir(settings.parent().unwrap()).unwrap().count(),
            1,
            "OpenCode 在原配置目录写了额外文件"
        );
        assert!(
            !fs::read_dir(env::temp_dir()).unwrap().any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("exm-opencode-")),
            "OpenCode 临时目录未清理"
        );
        if local_auth {
            assert!(
                fs::read(&auth_file).unwrap() == auth.as_bytes(),
                "本机认证发生变化"
            );
        } else {
            for dir in ["XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"] {
                assert!(
                    !PathBuf::from(env::var_os(dir).unwrap())
                        .join("opencode")
                        .exists(),
                    "显式提供商写入了本机 {dir}"
                );
            }
        }
    }
    result.unwrap();
    let rows = core.store.list_messages(&session, 0).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].role, MessageRole::User);
    assert_eq!(rows[0].statements[0].text, question);
    assert_eq!(rows[1].role, MessageRole::Orchestrator);
    assert_eq!(rows[1].agent_id.as_deref(), Some("loopback-agent"));
    assert_eq!(rows[1].statements.len(), 1);
    assert_eq!(
        rows[1].statements[0].text,
        format!("EXM-LOOPBACK-REPLY-{provider}-收到")
    );
    let events = core.store.list_events(&session).unwrap();
    assert!(!serde_json::to_string(&(&rows, &events))
        .unwrap()
        .contains(&secret));
    assert!(events.iter().any(|row| {
        let event = &row["payload"];
        let receipt = &event["payload"];
        event["type"] == "run.finished"
            && receipt["completionReason"] == "completed"
            && receipt["linkMode"] == "backend"
            && receipt["usageSource"] == "external"
    }));
}
