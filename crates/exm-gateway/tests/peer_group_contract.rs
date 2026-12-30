//! Isolated peer group creation, legacy editing, and registry bundle contracts.
use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    Router,
};
use exm_core::{config::ExmConfig, types::new_id, Core};
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc};
use tower::ServiceExt;

struct Fixture {
    root: PathBuf,
    core: Arc<Core>,
    app: Router,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("exm-peer-group-api-{}", new_id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        let mut config = ExmConfig::load_readonly(&root);
        config.data_dir = root.join("data");
        config.agents_dir = root.join("registry");
        config.workspace_root = root.join("project");
        config.memory_enabled = false;
        config.use_mock = true;
        config.llm_profiles.clear();
        config.llm.api_key.clear();
        config.llm.api_keys.clear();
        config.llm.base_url.clear();
        config.mcp_servers.clear();
        config.nexus.links.clear();
        config.nexus.devices.clear();
        config.experiments = Default::default();
        config.security.auth_key = "isolated-peer-admin".into();
        let core = Arc::new(Core::with_config(config).unwrap());
        let app = exm_gateway::build_router(core.clone());
        Self { root, core, app }
    }
    async fn request(
        &self,
        method: Method,
        uri: &str,
        body: Value,
        key: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(key) = key {
            request = request.header("x-auth-key", key);
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({"body":String::from_utf8_lossy(&bytes)}));
        (status, value)
    }
    fn creation() -> Value {
        json!({"id":"peer-http", "name":"Isolated peer group", "description":"preserved group description", "groupType":"peer",
            "members":[
                {"identifier":"review-a","name":"Review A","domain":"test","tier":"unit","description":"first preserved responsibility","tools":["read"],"promptFile":"prompt-a","whenToCall":"review the original evidence"},
                {"identifier":"review-b","name":"Review B","domain":"test","tier":"unit","description":"second preserved responsibility","tools":["read"],"promptFile":"prompt-b"}
            ], "prompts":{"prompt-a":"PRIVATE_PROMPT_A","prompt-b":"PRIVATE_PROMPT_B"}})
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn peer_creation_requires_authenticated_admin_before_publishing_any_group() {
    let f = Fixture::new();
    for key in [None, Some("wrong-admin")] {
        let (status, _) = f
            .request(Method::POST, "/api/groups", Fixture::creation(), key)
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(f.core.registry.group_meta("peer-http").is_none());
        assert!(!f.core.config().agents_dir.join("groups/peer-http").exists());
    }
    #[cfg(not(unix))]
    {
        let (status, result) = f
            .request(
                Method::POST,
                "/api/groups",
                Fixture::creation(),
                Some("isolated-peer-admin"),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{result}");
        assert!(f.core.registry.group_meta("peer-http").is_none());
        assert!(!f.core.config().agents_dir.join("groups/peer-http").exists());
    }
}

#[tokio::test]
#[cfg_attr(not(unix), ignore = "requires Unix durable peer group publication")]
async fn peer_without_primary_roundtrips_bundles_and_legacy_http_edits_preserve_its_type_and_members(
) {
    let f = Fixture::new();
    let (status, created) = f
        .request(
            Method::POST,
            "/api/groups",
            Fixture::creation(),
            Some("isolated-peer-admin"),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["groupType"], "peer");
    assert!(created["primary"].is_null());
    let original = f.core.registry.export_group("peer-http").unwrap();
    assert_eq!(original["version"], 2);
    assert_eq!(original["capability"], "peer-agent-groups-v1");
    assert_eq!(original["agents"].as_array().unwrap().len(), 2);

    let (status, edited) = f
        .request(
            Method::PUT,
            "/api/groups/peer-http",
            json!({"name":"Legacy client renamed peer"}),
            Some("isolated-peer-admin"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(edited["groupType"], "peer");
    assert!(edited["primary"].is_null());
    assert_eq!(edited["description"], "preserved group description");
    let after = f.core.registry.export_group("peer-http").unwrap();
    assert_eq!(after["agents"], original["agents"]);
    assert_eq!(after["prompts"], original["prompts"]);
    let (status, refused) = f
        .request(
            Method::PUT,
            "/api/groups/peer-http",
            json!({"name":"must not be applied","groupType":"hierarchical"}),
            Some("isolated-peer-admin"),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(f.core.registry.export_group("peer-http").unwrap(), after);

    let copied = f
        .core
        .registry
        .import_group(&after, Some("peer-imported".into()))
        .unwrap();
    assert_eq!(serde_json::to_value(copied).unwrap()["groupType"], "peer");
    let reexport = f.core.registry.export_group("peer-imported").unwrap();
    assert!(reexport["group"]["primary"].is_null());
    assert_eq!(reexport["agents"], after["agents"]);
    assert_eq!(reexport["prompts"], after["prompts"]);
    assert_eq!(
        reexport["group"]["description"],
        after["group"]["description"]
    );
    let mut invalid = after.clone();
    invalid["version"] = json!(1);
    assert!(f
        .core
        .registry
        .import_group(&invalid, Some("must-not-import".into()))
        .is_err());
    assert!(f.core.registry.group_meta("must-not-import").is_none());

    let (status, _) = f
        .request(
            Method::PUT,
            "/api/target",
            json!({"mode":"group","id":"peer-imported"}),
            Some("isolated-peer-admin"),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, detail) = f
        .request(
            Method::GET,
            "/api/target",
            Value::Null,
            Some("isolated-peer-admin"),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["id"], "peer-imported");
    assert_eq!(detail["groupType"], "peer");
    assert!(detail["primary"].is_null());
    let (status, listed) = f
        .request(
            Method::GET,
            "/api/groups",
            Value::Null,
            Some("isolated-peer-admin"),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        listed["groups"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|group| group["groupType"] == "peer" && group["primary"].is_null())
            .count(),
        2
    );
    assert!(f.core.store.list_sessions().unwrap().is_empty());
}
