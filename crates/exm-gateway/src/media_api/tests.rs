//! 隔离HTTP开发回归，未运行；没有实际平台或模型调用。
#![cfg(unix)]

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
    fn new() -> Self {
        let root = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("media-http-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("workspace/.exmachina/outbox")).unwrap();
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
        config.security.auth_key = "isolated-key".into();
        let core = Arc::new(Core::with_config(config).unwrap());
        let workspace = root
            .join("workspace")
            .canonicalize()
            .unwrap()
            .display()
            .to_string();
        let session = core
            .store
            .create_session_in("media http", "default", Some(workspace))
            .unwrap();
        std::fs::write(
            root.join("workspace/.exmachina/outbox/result.txt"),
            b"real fixture bytes",
        )
        .unwrap();
        core.store
            .outbox_push(
                &session.id,
                "file",
                ".exmachina/outbox/result.txt",
                "fixture",
            )
            .unwrap();
        let app = crate::build_router(core.clone());
        Self {
            root,
            core,
            session,
            app,
        }
    }
    async fn request(
        &self,
        method: &str,
        session: &str,
        suffix: &str,
        body: Value,
        auth: bool,
        project: Option<&str>,
    ) -> Response {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/api/sessions/{session}/media{suffix}"))
            .header("content-type", "application/json");
        if auth {
            request = request.header("x-auth-key", "isolated-key");
        }
        if let Some(project) = project {
            request = request.header("X-Exm-Workspace", project);
        }
        self.app
            .clone()
            .oneshot(
                request
                    .body(if body.is_null() {
                        Body::empty()
                    } else {
                        Body::from(body.to_string())
                    })
                    .unwrap(),
            )
            .await
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn 媒体读取需身份和原项目_非本会话字节不返回() {
    let f = Fixture::new();
    let id = &f.session.id;
    assert_eq!(
        f.request(
            "GET",
            id,
            "",
            Value::Null,
            false,
            f.session.workspace.as_deref()
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_ne!(
        f.request("GET", id, "", Value::Null, true, None)
            .await
            .status(),
        StatusCode::OK
    );
    let other = f
        .core
        .store
        .create_session_in("other", "default", f.session.workspace.clone())
        .unwrap();
    assert_eq!(
        f.request(
            "GET",
            &other.id,
            "/asset?path=.exmachina%2Foutbox%2Fresult.txt",
            Value::Null,
            true,
            other.workspace.as_deref()
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    let child = f
        .core
        .store
        .create_child_session(id, "private evidence")
        .unwrap();
    assert_eq!(
        f.request(
            "GET",
            &child.id,
            "",
            Value::Null,
            true,
            f.session.workspace.as_deref()
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
}

#[cfg(unix)]
#[tokio::test]
async fn 预览回读真实字节并固定安全响应头_伪造身份和版本拒绝() {
    let f = Fixture::new();
    let id = &f.session.id;
    let workspace = f.session.workspace.as_deref();
    let preview = f
        .request(
            "GET",
            id,
            "/asset?path=.exmachina%2Foutbox%2Fresult.txt",
            Value::Null,
            true,
            workspace,
        )
        .await;
    assert_eq!(preview.status(), StatusCode::OK);
    assert_eq!(preview.headers()["x-content-type-options"], "nosniff");
    assert_eq!(preview.headers()["cache-control"], "private, no-store");
    assert_eq!(
        to_bytes(preview.into_body(), 1024).await.unwrap().as_ref(),
        b"real fixture bytes"
    );
    for input in [
        json!({"schemaVersion":2,"command":{"op":"list"}}),
        json!({"schemaVersion":1,"command":{"op":"list","actor":"owner"}}),
    ] {
        assert_eq!(
            f.request("POST", id, "", input, true, workspace)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(f.core.store.usage_total(id), (0, 0, 0));
}
