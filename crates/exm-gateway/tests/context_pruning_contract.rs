//! Real router coverage for original-session context projection management.
use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    Router,
};
use exm_core::{config::ExmConfig, types::*, Core};
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc};
use tower::ServiceExt;

struct Fixture {
    core: Arc<Core>,
    app: Router,
    root: PathBuf,
    session: Session,
    other: Session,
    project: String,
    exchanges: std::sync::Mutex<Vec<Value>>,
}
impl Fixture {
    fn new(key: &str) -> Self {
        let root = std::env::temp_dir().join(format!("exm-prune-api-{}", new_id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        std::fs::create_dir_all(root.join("other-project")).unwrap();
        let project = root
            .join("project")
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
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
        config.experiments.context_pruning = true;
        config.security.auth_key = key.into();
        let core = Arc::new(Core::with_config(config).unwrap());
        let definition = serde_json::from_value(json!({"identifier":"fixture","name":"fixture",
            "description":"isolated API fixture","domain":"test","tier":"unit"}))
        .unwrap();
        core.registry
            .upsert_single(definition, Some("No external effects".into()))
            .unwrap();
        let create = |title: &str| {
            core.create_session_for_target_in(title, "single:fixture", Some(project.clone()))
                .unwrap()
        };
        let session = create("original projection session");
        let other = create("independent projection session");
        for original in [&session, &other] {
            core.store
                .add_message(
                    &original.id,
                    MessageRole::User,
                    None,
                    vec![Statement::new(
                        SpeechTag::要求,
                        format!("Never publish. PRIVATE_{}", original.id),
                    )],
                )
                .unwrap();
            core.store
                .add_message(
                    &original.id,
                    MessageRole::Orchestrator,
                    None,
                    vec![Statement::report("An isolated local observation.")],
                )
                .unwrap();
        }
        let app = exm_gateway::build_router(core.clone());
        Self {
            core,
            app,
            root,
            session,
            other,
            project,
            exchanges: Default::default(),
        }
    }
    async fn request(
        &self,
        session: &str,
        suffix: &str,
        method: Method,
        body: Value,
        key: Option<&str>,
        project: Option<&str>,
    ) -> (StatusCode, Value) {
        let operation = method.as_str().to_lowercase();
        let uri = format!("/api/sessions/{session}/context-pruning{suffix}");
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(key) = key {
            request = request.header("x-auth-key", key);
        }
        if let Some(project) = project {
            let encoded = project
                .bytes()
                .map(|byte| format!("%{byte:02X}"))
                .collect::<String>();
            request = request.header("x-exm-workspace", encoded);
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 5_000_000).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        let suffix = if suffix.starts_with("/fragments/") {
            "/fragments/{fragment}"
        } else {
            suffix
        };
        self.exchanges.lock().unwrap().push(json!({
            "path":format!("/api/sessions/{{session}}/context-pruning{suffix}"),
            "method":operation,"status":status.as_u16(),"request":body,"response":value
        }));
        (status, value)
    }
    fn export_exchanges(&self) {
        if let Ok(path) = std::env::var("EXM_CONTEXT_PRUNING_CONTRACT_EXCHANGES") {
            std::fs::write(
                path,
                serde_json::to_vec_pretty(&*self.exchanges.lock().unwrap()).unwrap(),
            )
            .unwrap();
        }
    }
    async fn get(&self, suffix: &str) -> Value {
        let (status, body) = self
            .request(
                &self.session.id,
                suffix,
                Method::GET,
                Value::Null,
                Some("fixture-key"),
                Some(&self.project),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
    async fn control(&self, revision: u64, command: Value) -> (StatusCode, Value) {
        self.request(
            &self.session.id,
            "/control",
            Method::POST,
            json!({"expectedRevision":revision,"command":command}),
            Some("fixture-key"),
            Some(&self.project),
        )
        .await
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn projection_routes_require_configured_auth_and_the_original_project() {
    let f = Fixture::new("fixture-key");
    for key in [None, Some("wrong-key")] {
        let (status, value) = f
            .request(
                &f.session.id,
                "",
                Method::GET,
                Value::Null,
                key,
                Some(&f.project),
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(!value.to_string().contains("PRIVATE_"));
    }
    let (status, _) = f
        .request(
            &f.session.id,
            "",
            Method::GET,
            Value::Null,
            Some("fixture-key"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let other = f
        .root
        .join("other-project")
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let (status, value) = f
        .request(
            &f.session.id,
            "",
            Method::GET,
            Value::Null,
            Some("fixture-key"),
            Some(&other),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!value.to_string().contains("PRIVATE_"));
    let (status, _) = f
        .request(
            "absent-session",
            "",
            Method::GET,
            Value::Null,
            Some("fixture-key"),
            Some(&f.project),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let disabled = Fixture::new("");
    let (status, value) = disabled
        .request(
            &disabled.session.id,
            "",
            Method::GET,
            Value::Null,
            Some("fixture-key"),
            Some(&disabled.project),
        )
        .await;
    // The project middleware conceals a bound resource when a project
    // connection cannot be authenticated. Without that header its explicit
    // missing-key guard is reached before the route handler.
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(value["error"].is_string());
    assert!(!value.to_string().contains("PRIVATE_"));
    let (status, value) = disabled
        .request(
            &disabled.session.id,
            "",
            Method::GET,
            Value::Null,
            Some("fixture-key"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(value["error"].is_string());
    assert!(!value.to_string().contains("PRIVATE_"));
}

#[tokio::test]
#[cfg_attr(
    not(unix),
    ignore = "requires Unix durable command audit and projection CAS"
)]
async fn projection_gets_preserve_sources_usage_and_state_and_controls_share_cas() {
    let f = Fixture::new("fixture-key");
    let original =
        serde_json::to_value(f.core.store.list_messages(&f.session.id, 0).unwrap()).unwrap();
    let initial = f.get("").await;
    assert_eq!(initial["revision"], 0);
    assert_eq!(initial["enabled"], true);
    assert_eq!(initial["fragments"].as_array().unwrap().len(), 2);
    assert_eq!(initial["attempts"], json!([]));
    assert_eq!(initial["history"], json!([]));
    let index = initial["fragments"]
        .as_array()
        .unwrap()
        .iter()
        .position(|item| item["source"]["role"] == "user")
        .unwrap();
    let id = initial["fragments"][index]["source"]["fragmentId"]
        .as_str()
        .unwrap();
    let detail = f.get(&format!("/fragments/{id}")).await;
    assert_eq!(detail["originalAvailable"], true);
    assert!(detail["messages"]
        .to_string()
        .contains(&format!("PRIVATE_{}", f.session.id)));
    assert!(!detail
        .to_string()
        .contains(&format!("PRIVATE_{}", f.other.id)));
    assert_eq!(
        f.get("").await,
        initial,
        "GET must not govern or mutate a projection"
    );
    let pin = json!({"action":"pin","fragmentId":id});
    let (one, two) = tokio::join!(f.control(0, pin.clone()), f.control(0, pin));
    assert!(
        (one.0 == StatusCode::OK && two.0 == StatusCode::CONFLICT)
            || (two.0 == StatusCode::OK && one.0 == StatusCode::CONFLICT),
        "{one:?} {two:?}"
    );
    let pinned = f.get("").await;
    assert_eq!(pinned["revision"], 1);
    assert_eq!(pinned["history"].as_array().unwrap().len(), 1);
    assert_eq!(pinned["fragments"][index]["state"]["pinned"], true);
    let batch = pinned["history"][0]["id"].as_str().unwrap();
    let (status, refused) = f.control(1, json!({"action":"undo","batchId":batch})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(
        f.get("").await,
        pinned,
        "undo cannot remove manual protection"
    );
    let (status, restored) = f
        .control(1, json!({"action":"restore","fragmentId":id}))
        .await;
    assert_eq!(status, StatusCode::OK, "{restored}");
    assert_eq!(restored["revision"], 2);
    assert_eq!(restored["fragments"][index]["state"]["restored"], true);
    let (status, _) = f
        .control(1, json!({"action":"unpin","fragmentId":id}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, value) = f
        .request(
            &f.other.id,
            "/control",
            Method::POST,
            json!({"expectedRevision":0,"command":{"action":"restore","fragmentId":id}}),
            Some("fixture-key"),
            Some(&f.project),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{value}");
    assert!(!value
        .to_string()
        .contains(&format!("PRIVATE_{}", f.session.id)));
    assert_eq!(f.get("").await, restored);
    assert_eq!(
        serde_json::to_value(f.core.store.list_messages(&f.session.id, 0).unwrap()).unwrap(),
        original
    );
    assert_eq!(f.core.store.usage_total(&f.session.id), (0, 0, 0));
    assert!(f.core.store.usage_recent(&f.session.id, 0).is_empty());
    assert!(!std::path::PathBuf::from(f.core.store.root())
        .join("usage")
        .join(format!("{}.jsonl", &f.session.id))
        .exists());
    assert_eq!(restored["attempts"], json!([]));
    assert!(!f
        .core
        .store
        .list_events(&f.session.id)
        .unwrap()
        .iter()
        .any(|event| {
            let kind = event["kind"].as_str().unwrap_or_default();
            kind.starts_with("run.") || kind.starts_with("llm.") || kind == "context.prune.applied"
        }));
    f.export_exchanges();
}

#[tokio::test]
#[cfg_attr(
    not(unix),
    ignore = "requires Unix durable command audit and projection CAS"
)]
async fn projection_undo_restores_a_synthetic_automatic_batch_once_without_running_governance() {
    let f = Fixture::new("fixture-key");
    let original =
        serde_json::to_value(f.core.store.list_messages(&f.session.id, 0).unwrap()).unwrap();
    let initial = f.get("").await;
    let index = initial["fragments"]
        .as_array()
        .unwrap()
        .iter()
        .position(|item| item["source"]["role"] == "assistant")
        .unwrap();
    let source = &initial["fragments"][index]["source"];
    let id = source["fragmentId"].as_str().unwrap();
    let decision = json!({"sourceVersion":source["sourceVersion"],"reason":"synthetic recorded keep decision",
        "action":{"action":"keep"}});
    let mut decisions = serde_json::Map::new();
    decisions.insert(id.into(), decision.clone());
    // Seed a typed historical automatic batch only in this disposable root.
    // This tests HTTP undo semantics and does not claim a governance model ran.
    let seed: exm_core::context_pruning::ProjectionState = serde_json::from_value(json!({
        "format":1,"session":f.session.id,"revision":1,"decisions":decisions,
        "pins":[],"restored":[],"attempts":[],"wireSources":{},
        "history":[{"id":"synthetic-automatic-batch","revision":1,"origin":"automatic","changes":[{
            "fragmentId":id,"before":{"decision":null,"pinned":false,"restored":false},
            "after":{"decision":decision,"pinned":false,"restored":false}
        }]}]
    }))
    .unwrap();
    exm_core::fsdb::FsDb::open(f.core.store.root())
        .unwrap()
        .put("context_projections", &f.session.id, &seed)
        .unwrap();
    let seeded = f.get("").await;
    assert_eq!(seeded["revision"], 1);
    assert_eq!(seeded["history"][0]["origin"], "automatic");
    let (status, restored) = f
        .control(
            1,
            json!({"action":"undo","batchId":"synthetic-automatic-batch"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{restored}");
    assert_eq!(restored["revision"], 2);
    assert_eq!(restored["fragments"][index]["state"]["restored"], true);
    assert_eq!(
        restored["fragments"][index]["state"]["decision"],
        Value::Null
    );
    let (status, refused) = f
        .control(
            2,
            json!({"action":"undo","batchId":"synthetic-automatic-batch"}),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(f.get("").await, restored);
    assert_eq!(restored["attempts"], json!([]));
    assert_eq!(f.core.store.usage_total(&f.session.id), (0, 0, 0));
    assert_eq!(
        serde_json::to_value(f.core.store.list_messages(&f.session.id, 0).unwrap()).unwrap(),
        original
    );
}

#[tokio::test]
async fn projection_control_extractors_reject_oversize_and_incomplete_json_before_domain_writes() {
    let f = Fixture::new("fixture-key");
    let before =
        serde_json::to_value(f.core.store.list_messages(&f.session.id, 0).unwrap()).unwrap();
    let project = f
        .project
        .bytes()
        .map(|byte| format!("%{byte:02X}"))
        .collect::<String>();
    for (body, expected) in [
        (
            json!({"expectedRevision":0,"command":{"action":"pin","fragmentId":"synthetic"},
            "padding":"x".repeat(20*1024)}),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (
            json!({"command":{"action":"pin","fragmentId":"synthetic"}}),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let response = f
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!(
                        "/api/sessions/{}/context-pruning/control",
                        f.session.id
                    ))
                    .header("content-type", "application/json")
                    .header("x-auth-key", "fixture-key")
                    .header("x-exm-workspace", &project)
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let content_type = response.headers()["content-type"]
            .to_str()
            .unwrap()
            .to_string();
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        assert_eq!(status, expected, "{}", String::from_utf8_lossy(&bytes));
        if expected == StatusCode::PAYLOAD_TOO_LARGE {
            assert!(content_type.starts_with("text/plain"));
        } else {
            assert!(content_type.starts_with("application/json"));
            let rejection: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(rejection["error"]
                .as_str()
                .unwrap()
                .contains("expectedRevision"));
        }
        assert!(!String::from_utf8_lossy(&bytes).contains("PRIVATE_"));
    }
    assert_eq!(
        serde_json::to_value(f.core.store.list_messages(&f.session.id, 0).unwrap()).unwrap(),
        before
    );
    assert_eq!(f.core.store.usage_total(&f.session.id), (0, 0, 0));
    assert!(f.core.store.usage_recent(&f.session.id, 0).is_empty());
    assert!(!PathBuf::from(f.core.store.root())
        .join("usage")
        .join(format!("{}.jsonl", f.session.id))
        .exists());
    assert!(!PathBuf::from(f.core.store.root())
        .join("context_projections")
        .join(format!("{}.json", f.session.id))
        .exists());
}
