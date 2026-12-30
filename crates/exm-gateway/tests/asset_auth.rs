//! 资产端点鉴权集成测试（im-inbound-attach 破图修复）：
//! `<img src>` / `<a target="_blank">` 无法携带自定义请求头——部署实测
//! 聊天流全部附件图恒 401。修复语义锚定：
//! 1. GET /api/asset* 的查询参数密钥通道（与 /ws 同款，仅此两端点）；
//! 2. 带头认证（无 ?key=）的请求不再被 handler 拒（曾写反成「必须带 ?key=」）；
//! 3. 其余 /api/* 维持「仅头部」口径（查询参数密钥不降级到全站）。

use axum::body::Body;
use axum::http::{Request, StatusCode};
use exm_core::config::ExmConfig;
use tower::ServiceExt as _;

struct Fixture {
    app: axum::Router,
    root: std::path::PathBuf,
    core: std::sync::Arc<exm_core::Core>,
    session: exm_core::types::Session,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

async fn app_with(auth_key: &str) -> Fixture {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::path::PathBuf::from("/tmp/opencode").join(format!("exm-asset-auth-{nanos}"));
    std::fs::create_dir_all(dir.join("workspace/.exmachina/inbox/ch1")).unwrap();
    let mut cfg = ExmConfig::load(&dir);
    cfg.use_mock = true;
    cfg.memory_enabled = false;
    cfg.security.auth_key = auth_key.into();
    cfg.data_dir = dir.join("data");
    cfg.workspace_root = dir.join("workspace");
    cfg.agents_dir = dir.join("registry");
    cfg.memory_md_path = dir.join("workspace/MEMORY.md");
    cfg.mcp_servers.clear();
    cfg.nexus.links.clear();
    cfg.nexus.devices.clear();
    cfg.memory_enabled = false;
    let core = std::sync::Arc::new(exm_core::Core::with_config(cfg).unwrap());
    let session = core
        .store
        .create_session_in(
            "original",
            "default",
            Some(
                dir.join("workspace")
                    .canonicalize()
                    .unwrap()
                    .display()
                    .to_string(),
            ),
        )
        .unwrap();
    let message = core
        .store
        .add_message(
            &session.id,
            exm_core::types::MessageRole::User,
            None,
            vec![],
        )
        .unwrap();
    core.store.attach_inbound(
        &session.id,
        &message.id,
        vec![
            exm_core::types::InboundAttachment {
                kind: "image".into(),
                path: ".exmachina/inbox/ch1/pic.png".into(),
                name: "pic.png".into(),
                source_session: None,
            },
            exm_core::types::InboundAttachment {
                kind: "file".into(),
                path: ".exmachina/inbox/ch1/report.bin".into(),
                name: "report.bin".into(),
                source_session: None,
            },
        ],
    );
    std::fs::write(
        dir.join("workspace/.exmachina/inbox/ch1/pic.png"),
        png_bytes(),
    )
    .unwrap();
    std::fs::write(
        dir.join("workspace/.exmachina/inbox/ch1/report.bin"),
        b"file-bytes",
    )
    .unwrap();
    let router = exm_gateway::build_router(core.clone());
    Fixture {
        app: router,
        root: dir,
        core,
        session,
    }
}

fn png_bytes() -> Vec<u8> {
    include_bytes!("../../../webui/public/icon-192.png").to_vec()
}

/// 查询参数密钥通道：<img> 场景只带 ?key= 不带头——应 200 返回图片
#[tokio::test]
async fn 资产端点_查询参数密钥放行() {
    let f = app_with("sk-test").await;
    let rel = ".exmachina/inbox/ch1/pic.png";

    let req = Request::builder()
        .method("GET")
        .uri(format!(
            "/api/asset?path={}&key=sk-test&sessionId={}",
            rel, f.session.id
        ))
        .body(Body::empty())
        .unwrap();
    let resp = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "<img> 查询参数密钥应放行");
}

/// 头部认证无 ?key=：不被 handler 二次拒（曾写反成必须带 ?key=）
#[tokio::test]
async fn 资产端点_头部认证无需查询参数() {
    let f = app_with("sk-test").await;
    let rel = ".exmachina/inbox/ch1/pic.png";

    let req = Request::builder()
        .method("GET")
        .uri(format!("/api/asset?path={rel}&sessionId={}", f.session.id))
        .header("x-auth-key", "sk-test")
        .body(Body::empty())
        .unwrap();
    let resp = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "带头认证（无 ?key=）应放行");
}

/// 下载端点同通道：<a target="_blank"> 导航同样无法带头
#[tokio::test]
async fn 下载端点_查询参数密钥放行() {
    let f = app_with("sk-test").await;
    let rel = ".exmachina/inbox/ch1/report.bin";

    let req = Request::builder()
        .method("GET")
        .uri(format!(
            "/api/asset/download?path={}&key=sk-test&sessionId={}",
            rel, f.session.id
        ))
        .body(Body::empty())
        .unwrap();
    let resp = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "下载链接查询参数密钥应放行");
}

/// 错误密钥仍 401：查询参数通道不是免鉴权
#[tokio::test]
async fn 资产端点_错误密钥拒绝() {
    let f = app_with("sk-test").await;
    for (path, note) in [
        ("/api/asset?path=x.png&key=wrong", "inline 错误 key"),
        (
            "/api/asset/download?path=x.png&key=wrong",
            "download 错误 key",
        ),
    ] {
        let req = Request::builder()
            .method("GET")
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let resp = f.app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{note}");
    }
}

/// 查询参数密钥不降级到全站：其余 /api/* 只带头部密钥
#[tokio::test]
async fn 查询密钥_仅资产端点开放() {
    let f = app_with("sk-test").await;
    let req = Request::builder()
        .method("GET")
        .uri("/api/sessions?key=sk-test")
        .body(Body::empty())
        .unwrap();
    let resp = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "其余 API 的查询参数密钥不应放行"
    );
}

#[tokio::test]
async fn 旧资产入口拒绝无原会话_同项目其他会话和任意文件() {
    let f = app_with("sk-test").await;
    let other = f
        .core
        .store
        .create_session_in("other", "default", f.session.workspace.clone())
        .unwrap();
    std::fs::write(
        f.root.join("workspace/unregistered.txt"),
        b"PRIVATE-UNREGISTERED",
    )
    .unwrap();
    for endpoint in ["/api/asset", "/api/asset/download"] {
        for (query, expected) in [
            (
                "path=.exmachina/inbox/ch1/pic.png".to_string(),
                StatusCode::BAD_REQUEST,
            ),
            (
                format!("path=.exmachina/inbox/ch1/pic.png&sessionId={}", other.id),
                StatusCode::NOT_FOUND,
            ),
            (
                format!("path=unregistered.txt&sessionId={}", f.session.id),
                StatusCode::NOT_FOUND,
            ),
        ] {
            let req = Request::builder()
                .uri(format!("{endpoint}?{query}&key=sk-test"))
                .body(Body::empty())
                .unwrap();
            let response = f.app.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), expected);
            let bytes = axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap();
            assert!(!String::from_utf8_lossy(&bytes).contains("PRIVATE-UNREGISTERED"));
        }
    }
    assert_eq!(f.core.store.usage_total(&f.session.id), (0, 0, 0));
}

#[tokio::test]
async fn 入站图片仍需完整解码且响应不缓存不执行活动内容() {
    let f = app_with("sk-test").await;
    let uri = format!(
        "/api/asset?path=.exmachina/inbox/ch1/pic.png&sessionId={}&key=sk-test",
        f.session.id
    );
    let response = f
        .app
        .clone()
        .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    assert_eq!(response.headers()["referrer-policy"], "no-referrer");
    assert!(response.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .contains("sandbox"));
    std::fs::write(
        f.root.join("workspace/.exmachina/inbox/ch1/pic.png"),
        b"\x89PNG-invalid",
    )
    .unwrap();
    let response = f
        .app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "文件扩展名与消息登记不能替代真实解码"
    );
}

#[tokio::test]
async fn fork复制附件保留原归属_新入站独立绑定且归档原消息仍可核验() {
    let f = app_with("sk-test").await;
    let mut fork = f
        .core
        .store
        .create_session_in("isolated fork", "default", f.session.workspace.clone())
        .unwrap();
    fork.parent_session = Some(f.session.id.clone());
    fork.parent_upto = Some(1);
    f.core.store.insert_session(&fork).unwrap();
    f.core
        .store
        .copy_messages_prefix(&f.session.id, &fork.id, 1)
        .unwrap();
    let copied = f.core.store.list_messages(&fork.id, 0).unwrap();
    assert_eq!(
        copied[0].attachments[0].source_session.as_deref(),
        Some(f.session.id.as_str())
    );
    for endpoint in ["/api/asset", "/api/asset/download"] {
        let uri = format!(
            "{endpoint}?path=.exmachina/inbox/ch1/pic.png&sessionId={}&key=sk-test",
            fork.id
        );
        assert_eq!(
            f.app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    // A real new inbound message to the fork may bind its own material, not
    // relabel the copied metadata or recover the original task's send grant.
    let own = f
        .core
        .store
        .add_message(&fork.id, exm_core::types::MessageRole::User, None, vec![])
        .unwrap();
    std::fs::write(
        f.root.join("workspace/.exmachina/inbox/ch1/own.png"),
        png_bytes(),
    )
    .unwrap();
    f.core.store.attach_inbound(
        &fork.id,
        &own.id,
        vec![exm_core::types::InboundAttachment {
            kind: "image".into(),
            path: ".exmachina/inbox/ch1/own.png".into(),
            name: "own.png".into(),
            source_session: None,
        }],
    );
    let uri = format!(
        "/api/asset?path=.exmachina/inbox/ch1/own.png&sessionId={}&key=sk-test",
        fork.id
    );
    assert_eq!(
        f.app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    f.core.store.truncate_messages(&f.session.id, 0).unwrap();
    let uri = format!(
        "/api/asset?path=.exmachina/inbox/ch1/pic.png&sessionId={}&key=sk-test",
        f.session.id
    );
    assert_eq!(
        f.app
            .clone()
            .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    // A partial archived row prevents the complete-evidence read; it must not
    // be skipped just because a preceding valid attachment happens to match.
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(
            f.root
                .join("data/message_archive")
                .join(format!("{}.jsonl", f.session.id)),
        )
        .unwrap()
        .write_all(b"{partial")
        .unwrap();
    assert_eq!(
        f.app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(f.core.store.usage_total(&fork.id), (0, 0, 0));
}

#[tokio::test]
async fn 会话删除后重插同_id不能从残留入站历史恢复资产读取() {
    let f = app_with("sk-test").await;
    let messages = f
        .root
        .join("data/messages")
        .join(format!("{}.jsonl", f.session.id));
    let retained = std::fs::read(&messages).unwrap();
    f.core.store.delete_session(&f.session.id).unwrap();
    assert!(!messages.exists());
    assert!(f.core.store.insert_session(&f.session).is_err());
    // 模拟隔离副本中残留的旧文档和原消息，确认墓碑在真实读取路径生效。
    exm_core::fsdb::FsDb::open(f.core.store.root())
        .unwrap()
        .put("sessions", &f.session.id, &f.session)
        .unwrap();
    std::fs::write(messages, retained).unwrap();
    for endpoint in ["/api/asset", "/api/asset/download"] {
        let uri = format!(
            "{endpoint}?path=.exmachina/inbox/ch1/pic.png&sessionId={}&key=sk-test",
            f.session.id
        );
        assert_eq!(
            f.app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    assert_eq!(f.core.store.usage_total(&f.session.id), (0, 0, 0));
}
