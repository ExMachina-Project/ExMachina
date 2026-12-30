//! 隔离HTTP开发夹具；尚未运行，不调用真实模型、不改生产配置。
use super::*;
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use tower::ServiceExt;

struct Fixture {
    root: std::path::PathBuf,
    core: Arc<Core>,
    session: exm_core::types::Session,
    app: Router,
}
impl Fixture {
    fn new(key: &str) -> Self {
        let root = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("instruction-api-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        let mut config = exm_core::config::ExmConfig::load(&root);
        config.use_mock = true;
        config.data_dir = root.join("data");
        config.workspace_root = root.join("workspace");
        config.agents_dir = root.join("registry");
        config.memory_md_path = root.join("workspace/MEMORY.md");
        config.mcp_servers.clear();
        config.nexus.links.clear();
        config.nexus.devices.clear();
        config.memory_enabled = false;
        config.security.auth_key = key.into();
        config.experiments.instruction_memory = true;
        let core = Arc::new(Core::with_config(config).unwrap());
        let project = root
            .join("workspace")
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let session = core
            .store
            .create_session_in("instruction fixture", &core.active_group(), Some(project))
            .unwrap();
        let app = crate::build_router(core.clone());
        Self {
            root,
            core,
            session,
            app,
        }
    }
    fn path(&self, suffix: &str) -> String {
        format!("/api/sessions/{}/instructions{suffix}", self.session.id)
    }
    async fn request(
        &self,
        method: &str,
        suffix: &str,
        body: Option<String>,
        key: Option<&str>,
        workspace: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(self.path(suffix))
            .header("content-type", "application/json");
        if let Some(key) = key {
            request = request.header("x-auth-key", key);
        }
        if let Some(workspace) = workspace {
            request = request.header("X-Exm-Workspace", workspace);
        }
        let response = self
            .app
            .clone()
            .oneshot(
                request
                    .body(body.map(Body::from).unwrap_or_else(Body::empty))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn reads_require_configured_key_and_frozen_project_without_model_work() {
    let fixture = Fixture::new("isolated-key");
    let project = fixture.session.workspace.as_deref();
    assert_eq!(
        fixture.request("GET", "", None, None, project).await.0,
        StatusCode::UNAUTHORIZED
    );
    // 项目中间件先隐藏固定会话；不把资源是否存在泄露给无项目请求。
    assert_eq!(
        fixture
            .request("GET", "", None, Some("isolated-key"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        fixture
            .request(
                "GET",
                "",
                None,
                Some("isolated-key"),
                Some("/another-project")
            )
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let (status, value) = fixture
        .request("GET", "/history", None, Some("isolated-key"), project)
        .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    assert_eq!(value["revision"], 0);
    assert_eq!(value["enabled"], true);
    assert_eq!(
        fixture.core.store.usage_total(&fixture.session.id),
        (0, 0, 0)
    );
    assert!(!fixture
        .core
        .config()
        .data_dir
        .join("instruction_memories")
        .join(format!("{}.json", fixture.session.id))
        .exists());
    let no_key = Fixture::new("");
    // 项目中间件将无法认证的项目资源隐藏为404，管理handler不会被调用。
    assert_eq!(
        no_key
            .request("GET", "", None, None, no_key.session.workspace.as_deref())
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(no_key.core.store.usage_total(&no_key.session.id), (0, 0, 0));
    assert!(!no_key
        .core
        .config()
        .data_dir
        .join("instruction_memories")
        .exists());
}

#[tokio::test]
async fn user_controls_are_versioned_and_reject_private_children_and_body_forgery() {
    let fixture = Fixture::new("isolated-key");
    let project = fixture.session.workspace.as_deref();
    let request =
        json!({"expectedRevision":0,"command":{"action":"begin_task","taskRef":"task-a"}})
            .to_string();
    let (status, first) = fixture
        .request(
            "POST",
            "/control",
            Some(request.clone()),
            Some("isolated-key"),
            project,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["revision"], 1);
    assert_eq!(first["taskRef"], "task-a");
    let (status, stale) = fixture
        .request(
            "POST",
            "/control",
            Some(request),
            Some("isolated-key"),
            project,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{stale}");
    assert_eq!(
        stale["error"]["details"]["code"],
        "instruction_revision_conflict"
    );
    let forged = "{\"expectedRevision\":1,\"command\":{\"action\":\"close_session\"},\"actor\":\"model-owner\"}";
    assert!(fixture
        .request(
            "POST",
            "/control",
            Some(forged.into()),
            Some("isolated-key"),
            project
        )
        .await
        .0
        .is_client_error());
    let child = fixture
        .core
        .store
        .create_child_session(&fixture.session.id, "private child")
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("x-auth-key", "isolated-key".parse().unwrap());
    headers.insert("X-Exm-Workspace", project.unwrap().parse().unwrap());
    let state = AppState {
        core: fixture.core.clone(),
    };
    assert!(context(&state, &headers, &child.id).is_err());
    assert_eq!(
        fixture.core.store.usage_total(&fixture.session.id),
        (0, 0, 0)
    );
}
