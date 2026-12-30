//! 管理路由投影和绑定兼容性。所有写入都在独立临时实例中，测试不启动本机 CLI。
use super::*;
use axum::{body::Body, http::Request};
use tower::ServiceExt;

struct Rig {
    root: std::path::PathBuf,
    st: AppState,
}

impl Rig {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("exm-link-config-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut cfg = ExmConfig::load(&root);
        cfg.agents_dir = root.join("registry");
        cfg.data_dir = root.join("data");
        cfg.use_mock = true;
        cfg.memory_enabled = false;
        cfg.llm.api_key.clear();
        cfg.llm.api_keys.clear();
        cfg.llm.base_url.clear();
        cfg.llm_profiles.clear();
        cfg.mcp_servers.clear();
        cfg.nexus = Default::default();
        cfg.experiments = Default::default();
        let st = AppState {
            core: std::sync::Arc::new(exm_core::Core::with_config(cfg).unwrap()),
        };
        Self { root, st }
    }

    async fn request(&self, method: &str, path: &str, body: Value, status: StatusCode) -> Value {
        let app = routes()
            .merge(crate::singles::routes())
            .route(
                "/api/agents",
                axum::routing::post(crate::agents_admin::create_agent),
            )
            .route(
                "/api/agents/:identifier",
                axum::routing::put(crate::agents_admin::update_agent),
            )
            .with_state(self.st.clone());
        let response = app
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let code = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let raw = String::from_utf8_lossy(&bytes);
        assert!(!raw.contains("fixture-secret-"), "管理回执不应返回密钥");
        assert_eq!(code, status, "{method} {path} {raw}");
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn save(&self, body: Value, status: StatusCode) -> Value {
        self.request("POST", "/api/nexus/links", body, status).await
    }

    fn link(&self) -> LinkTarget {
        self.st.core.config().nexus.links[0].clone()
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn codex() -> Value {
    json!({"id":"cli", "kind":"codex", "name":"Codex", "cliModel":"model-one",
        "cliProvider":"responses", "cliBaseUrl":"https://a.invalid/v1", "cliEffort":"high",
        "apiKey":"fixture-secret-A"})
}

#[tokio::test]
async fn identical_agent_ids_require_the_exact_edge_owner() {
    let f = Rig::new();
    f.save(codex(), StatusCode::OK).await;
    let registry = f.st.core.registry();
    for group in ["left", "right"] {
        registry
            .create_group(Some(group.into()), group, "test")
            .unwrap();
        f.request(
            "POST",
            "/api/agents",
            json!({"identifier":"same", "name":"member", "description":"test",
            "group":group, "link":"cli", "linkMode":"backend"}),
            StatusCode::OK,
        )
        .await;
    }
    f.request(
        "POST",
        "/api/singles",
        json!({"identifier":"same", "name":"single", "description":"test",
        "link":"cli", "linkMode":"backend"}),
        StatusCode::OK,
    )
    .await;
    let graph = f
        .request("GET", "/api/nexus/graph", Value::Null, StatusCode::OK)
        .await;
    let edges = graph["edges"].as_array().unwrap();
    for owner in ["left", "right", "single:same"] {
        assert_eq!(
            edges
                .iter()
                .filter(|e| e["target"] == owner && e["agentId"] == "same")
                .count(),
            1
        );
    }
    let mut edge =
        json!({"agentId":"same", "linkId":"cli", "action":"unbind", "linkMode":"backend"});
    f.request(
        "PUT",
        "/api/nexus/edges",
        edge.clone(),
        StatusCode::CONFLICT,
    )
    .await;
    f.request(
        "PUT",
        "/api/agents/same",
        json!({"link":""}),
        StatusCode::CONFLICT,
    )
    .await;
    f.request(
        "PUT",
        "/api/singles/same",
        json!({"target":"right", "link":""}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    edge["target"] = json!("left");
    let receipt = f
        .request("PUT", "/api/nexus/edges", edge, StatusCode::OK)
        .await;
    assert_eq!(receipt["target"], "left");
    f.request(
        "PUT",
        "/api/agents/same",
        json!({"target":"right", "linkMode":"subagent"}),
        StatusCode::OK,
    )
    .await;
    f.request(
        "PUT",
        "/api/singles/same",
        json!({"name":"renamed"}),
        StatusCode::OK,
    )
    .await;
    assert!(registry.agents_in_group("left")[0].link.is_none());
    assert_eq!(
        registry.agents_in_group("right")[0].link_mode,
        LinkMode::Subagent
    );
    let single = registry.single("same").unwrap();
    assert_eq!(single.name, "renamed");
    assert_eq!(single.link_mode, LinkMode::Backend);
    let receipt = f
        .request(
            "DELETE",
            "/api/nexus/links/cli",
            Value::Null,
            StatusCode::OK,
        )
        .await;
    assert_eq!(receipt["pruned"], 2);
    assert!(registry.single("same").unwrap().link.is_none());
    assert!(registry.agents_in_group("right")[0].link.is_none());
}

#[tokio::test]
async fn saved_and_listed_links_are_write_only_for_credentials_and_preserve_old_client_edits() {
    let f = Rig::new();
    let saved = f.save(codex(), StatusCode::OK).await;
    assert_eq!(saved["link"]["apiKeyConfigured"], true);
    assert!(saved["link"].get("apiKey").is_none());
    let list = f
        .request("GET", "/api/nexus/links", Value::Null, StatusCode::OK)
        .await;
    assert_eq!(list["cliAgentBackend"], true);
    assert_eq!(list["links"][0], saved["link"]);
    f.save(
        json!({"id":"cli", "name":"renamed", "kind":"codex", "apiKey":"", "enabled":false}),
        StatusCode::OK,
    )
    .await;
    let link = f.link();
    assert_eq!(link.api_key, "fixture-secret-A");
    assert_eq!(link.cli_provider, "responses");
    assert_eq!(link.cli_effort, "high");
    assert!(!link.enabled);
    f.save(
        json!({"id":"cli", "name":"new-model", "cliModel":"model-two"}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(f.link().cli_model, "model-two");
    assert_eq!(f.link().api_key, "fixture-secret-A");
    assert!(!f.link().enabled);
    let reloaded = ExmConfig::load_readonly(&f.root);
    assert_eq!(reloaded.nexus.links[0].cli_model, "model-two");
    assert_eq!(reloaded.nexus.links[0].api_key, "fixture-secret-A");
}

#[tokio::test]
async fn changing_program_endpoint_kind_or_protocol_cannot_forward_an_old_key() {
    let f = Rig::new();
    f.save(codex(), StatusCode::OK).await;
    for mutation in [
        json!({"cliBaseUrl":"https://b.invalid/v1"}),
        json!({"command":"codex"}),
        json!({"cliProvider":"anthropic"}),
        json!({"cliProfile":"personal"}),
        json!({"cliBaseUrl":"https://user:password@b.invalid/v1", "apiKey":"fixture-secret-B"}),
        json!({"cliBaseUrl":"http://b.invalid/v1", "apiKey":"fixture-secret-B"}),
        json!({"kind":"claude","cliProvider":"anthropic","cliModel":"model","cliBaseUrl":"https://a.invalid/v1"}),
    ] {
        let mut req = json!({"id":"cli","name":"edited"});
        req.as_object_mut()
            .unwrap()
            .extend(mutation.as_object().unwrap().clone());
        f.save(req, StatusCode::BAD_REQUEST).await;
        assert_eq!(f.link().api_key, "fixture-secret-A");
        assert_eq!(f.link().cli_base_url, "https://a.invalid/v1");
    }
    f.save(json!({"id":"cli","name":"edited","cliBaseUrl":"https://b.invalid/v1","apiKey":"fixture-secret-B"}),StatusCode::OK).await;
    assert_eq!(f.link().api_key, "fixture-secret-B");
    let default = f
        .save(
            json!({"id":"cli","name":"default","cliProvider":"","cliProfile":"work","cliModel":""}),
            StatusCode::OK,
        )
        .await;
    assert_eq!(default["link"]["apiKeyConfigured"], false);
    assert!(f.link().api_key.is_empty() && f.link().cli_base_url.is_empty());
    assert_eq!(f.link().cli_profile, "work");
    f.save(
        json!({"id":"cli","name":"claude","kind":"claude","cliProvider":"anthropic","cliModel":"m",
        "cliBaseUrl":"https://c.invalid","apiKey":"fixture-secret-C"}),
        StatusCode::OK,
    )
    .await;
    f.save(
        json!({"id":"cli","name":"claude","cliProvider":"anthropic-bearer"}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    f.save(
        json!({"id":"cli","name":"remote","kind":"exmachina","endpoint":"https://c.invalid"}),
        StatusCode::OK,
    )
    .await;
    assert!(f.link().api_key.is_empty() && f.link().cli_model.is_empty());
    f.save(
        json!({"id":"cli","name":"remote","apiKey":"fixture-secret-D"}),
        StatusCode::OK,
    )
    .await;
    f.save(
        json!({"id":"cli","name":"remote","endpoint":"https://d.invalid"}),
        StatusCode::OK,
    )
    .await;
    assert!(f.link().api_key.is_empty());
}

#[tokio::test]
async fn same_target_allows_explicit_mode_change_and_conditional_unbind_and_removal() {
    let f = Rig::new();
    f.save(codex(), StatusCode::OK).await;
    let agent = f
        .request(
            "POST",
            "/api/singles",
            json!({"identifier":"solo","name":"solo","description":"test",
        "link":"cli","linkMode":"subagent"}),
            StatusCode::OK,
        )
        .await;
    assert_eq!(agent["linkMode"], "subagent");
    assert!(agent["tools"].as_array().unwrap().contains(&json!("spawn")));
    let edge =
        |action, mode| json!({"agentId":"solo","linkId":"cli","action":action,"linkMode":mode});
    f.request(
        "PUT",
        "/api/nexus/edges",
        edge("bind", "backend"),
        StatusCode::OK,
    )
    .await;
    f.request(
        "PUT",
        "/api/nexus/edges",
        edge("bind", "backend"),
        StatusCode::CONFLICT,
    )
    .await;
    f.request(
        "PUT",
        "/api/nexus/edges",
        edge("unbind", "subagent"),
        StatusCode::CONFLICT,
    )
    .await;
    let updated = f
        .request(
            "PUT",
            "/api/singles/solo",
            json!({"link":"cli", "name":"renamed"}),
            StatusCode::OK,
        )
        .await;
    assert_eq!(updated["linkMode"], "backend");
    let singles = f
        .request("GET", "/api/singles", Value::Null, StatusCode::OK)
        .await;
    assert_eq!(singles["singles"][0]["linkMode"], "backend");
    let graph = f
        .request("GET", "/api/nexus/graph", Value::Null, StatusCode::OK)
        .await;
    assert_eq!(graph["edges"][0]["linkMode"], "backend");
    assert!(graph["nodes"][0].get("apiKey").is_none());
    f.request(
        "PUT",
        "/api/nexus/edges",
        edge("unbind", "backend"),
        StatusCode::OK,
    )
    .await;
    let registry = f.st.core.registry();
    assert_eq!(
        registry.single("solo").unwrap().link_mode,
        LinkMode::Delegate
    );
    f.request(
        "PUT",
        "/api/singles/solo",
        json!({"linkMode":"backend"}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    f.request(
        "PUT",
        "/api/singles/solo",
        json!({"link":"cli", "linkMode":"backend"}),
        StatusCode::OK,
    )
    .await;
    let deleted = f
        .request(
            "DELETE",
            "/api/nexus/links/cli",
            Value::Null,
            StatusCode::OK,
        )
        .await;
    assert_eq!(deleted["pruned"], 1);
    let solo = registry.single("solo").unwrap();
    assert_eq!((solo.link, solo.link_mode), (None, LinkMode::Delegate));
}

#[tokio::test]
async fn group_create_and_patch_revalidate_the_actual_source_and_legacy_commands_are_delegate_only()
{
    let f = Rig::new();
    let registry = f.st.core.registry();
    let group = registry.create_group(None, "test", "test").unwrap();
    f.save(codex(), StatusCode::OK).await;
    f.save(
        json!({"id":"old","kind":"codex","command":"codex exec --legacy","name":"old"}),
        StatusCode::OK,
    )
    .await;
    f.request(
        "POST",
        "/api/agents",
        json!({"identifier":"member","name":"member","description":"test",
        "group":group.id,"link":"cli","linkMode":"backend"}),
        StatusCode::OK,
    )
    .await;
    let member = || registry.agents_in_group(&group.id).pop().unwrap();
    assert_eq!(member().link_mode, LinkMode::Backend);
    f.request(
        "PUT",
        "/api/agents/member",
        json!({"linkMode":"subagent"}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(member().link_mode, LinkMode::Subagent);
    f.request(
        "PUT",
        "/api/agents/member",
        json!({"link":"old"}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(member().link_mode, LinkMode::Delegate);
    f.request(
        "PUT",
        "/api/agents/member",
        json!({"linkMode":"backend"}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    f.save(
        json!({"id":"cli","name":"disabled","enabled":false}),
        StatusCode::OK,
    )
    .await;
    for mode in ["subagent", "backend"] {
        f.request(
            "PUT",
            "/api/agents/member",
            json!({"link":"cli","linkMode":mode}),
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    assert_eq!(member().link.as_deref(), Some("old"));
    f.request(
        "PUT",
        "/api/agents/member",
        json!({"link":""}),
        StatusCode::OK,
    )
    .await;
    assert!(member().link.is_none());
}
