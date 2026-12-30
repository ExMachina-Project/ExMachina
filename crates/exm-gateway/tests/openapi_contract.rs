//! Public OpenAPI matches the router, auth policy and model settings payloads.
use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    Router,
};
use exm_core::{config::ExmConfig, Core};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tower::ServiceExt;

struct Fixture {
    app: Router,
    core: Arc<Core>,
    root: PathBuf,
    exchanges: Mutex<Vec<Value>>,
}

impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("exm-openapi-contract-{}", uuid::Uuid::new_v4()));
        let mut config = ExmConfig::load(&root);
        config.memory_enabled = false;
        config.security.auth_key = "contract-fixture".into();
        let core = Arc::new(Core::with_config(config).unwrap());
        Self {
            app: exm_gateway::build_router(core.clone()),
            core,
            root,
            exchanges: Mutex::new(Vec::new()),
        }
    }

    async fn request(
        &self,
        method: Method,
        uri: &str,
        body: Value,
        auth: Option<(&str, &str)>,
    ) -> (StatusCode, Value) {
        let operation = method.as_str().to_lowercase();
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        if let Some((name, value)) = auth {
            request = request.header(name, value);
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 5_000_000).await.unwrap();
        let response: Value = serde_json::from_slice(&bytes).unwrap();
        let path = if uri == "/api/llm/profiles/primary" {
            "/api/llm/profiles/{id}".to_owned()
        } else {
            let mut segments: Vec<_> = uri.split('/').collect();
            if segments.get(2) == Some(&"sessions") && segments.len() > 3 {
                segments[3] = "{id}";
                if segments.get(4) == Some(&"queue")
                    && segments.len() > 5
                    && !["run", "stop"].contains(&segments[5])
                {
                    segments[5] = "{qid}";
                }
            }
            segments.join("/")
        };
        self.exchanges.lock().unwrap().push(json!({
            "path": path, "method": operation, "status": status.as_u16(),
            "request": body, "response": response,
        }));
        (status, response)
    }

    async fn authorized(&self, method: Method, uri: &str, body: Value) -> Value {
        let (status, response) = self
            .request(method, uri, body, Some(("x-auth-key", "contract-fixture")))
            .await;
        assert_eq!(status, StatusCode::OK, "{uri}: {response}");
        response
    }

    async fn accepted(&self, uri: &str, body: Value) -> Value {
        let (status, response) = self
            .request(
                Method::POST,
                uri,
                body,
                Some(("x-auth-key", "contract-fixture")),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{uri}: {response}");
        response
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn normalized(path: &str) -> String {
    path.split('/')
        .map(|part| {
            part.strip_prefix(':')
                .map(|name| format!("{{{name}}}"))
                .unwrap_or_else(|| part.into())
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[tokio::test]
async fn public_document_uses_standard_paths_and_matches_all_router_operations() {
    let f = Fixture::new();
    let (status, doc) = f
        .request(Method::GET, "/api/openapi.json", Value::Null, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        doc,
        exm_gateway::openapi::generate(),
        "HTTP and offline exports must be identical"
    );
    let actual: BTreeMap<String, BTreeSet<String>> = exm_gateway::openapi::router_paths(&f.app)
        .into_iter()
        .filter(|(path, _)| path.starts_with("/api/"))
        .map(|(path, methods)| {
            (
                normalized(&path),
                methods.into_iter().map(|m| m.to_lowercase()).collect(),
            )
        })
        .collect();
    assert!(
        actual.len() >= 130,
        "Router extraction must not silently produce an empty catalog"
    );
    let mut listed = BTreeMap::new();
    let mut ids = BTreeSet::new();
    for (path, entry) in doc["paths"].as_object().unwrap() {
        assert!(!path.contains(':'));
        let expected: BTreeSet<&str> = path
            .split('/')
            .filter_map(|part| part.strip_prefix('{').and_then(|p| p.strip_suffix('}')))
            .collect();
        let parameters: BTreeSet<&str> = entry["parameters"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| {
                assert_eq!(p["in"], "path");
                assert_eq!(p["required"], true);
                assert_eq!(p["schema"]["type"], "string");
                p["name"].as_str().unwrap()
            })
            .collect();
        assert_eq!(parameters, expected, "{path}");
        let mut methods = BTreeSet::new();
        for (method, op) in entry.as_object().unwrap() {
            if method == "parameters" {
                continue;
            }
            assert!(
                ["get", "post", "put", "delete", "patch", "options", "head", "trace"]
                    .contains(&method.as_str())
            );
            assert!(
                ids.insert(op["operationId"].as_str().unwrap()),
                "Operation ids must be unique"
            );
            methods.insert(method.to_string());
        }
        listed.insert(path.clone(), methods);
    }
    assert_eq!(listed, actual);
    fn references_exist(value: &Value, doc: &Value) {
        match value {
            Value::Object(map) => {
                if let Some(Value::String(reference)) = map.get("$ref") {
                    assert!(
                        doc.pointer(reference.strip_prefix('#').unwrap()).is_some(),
                        "Unresolved reference: {reference}"
                    );
                }
                for child in map.values() {
                    references_exist(child, doc);
                }
            }
            Value::Array(values) => {
                for child in values {
                    references_exist(child, doc);
                }
            }
            _ => {}
        }
    }
    references_exist(&doc, &doc);
}

#[tokio::test]
async fn security_requirements_match_public_endpoints_and_both_auth_headers() {
    let f = Fixture::new();
    let doc = exm_gateway::openapi::generate();
    assert_eq!(
        doc["components"]["securitySchemes"]["bearerAuth"]["scheme"],
        "bearer"
    );
    for path in ["/api/health", "/api/version", "/api/llm/profiles"] {
        assert_eq!(
            doc["paths"][path]["get"]["security"],
            json!([{ "authKey": [] }, { "bearerAuth": [] }])
        );
        assert_eq!(
            f.request(Method::GET, path, Value::Null, None).await.0,
            StatusCode::UNAUTHORIZED
        );
        for auth in [
            ("x-auth-key", "contract-fixture"),
            ("authorization", "Bearer contract-fixture"),
        ] {
            assert_eq!(
                f.request(Method::GET, path, Value::Null, Some(auth))
                    .await
                    .0,
                StatusCode::OK
            );
        }
    }
    for (method, path) in [
        (Method::GET, "/api/openapi.json"),
        (Method::GET, "/api/auth/status"),
        (Method::POST, "/api/auth/verify"),
        (Method::POST, "/api/auth/snooze"),
        (Method::POST, "/api/auth/dismiss"),
    ] {
        assert_eq!(
            doc["paths"][path][method.as_str().to_lowercase()]["security"],
            json!([])
        );
    }
    assert_eq!(
        f.request(Method::GET, "/api/auth/status", Value::Null, None)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        f.request(
            Method::POST,
            "/api/auth/verify",
            json!({ "key": "contract-fixture" }),
            None
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        f.request(Method::POST, "/api/auth/snooze", json!({}), None)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        f.request(Method::POST, "/api/auth/dismiss", json!({}), None)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn published_model_examples_work_with_the_real_handlers_and_mask_keys() {
    let f = Fixture::new();
    let doc = exm_gateway::openapi::generate();
    let request = |path: &str, method: &str| {
        doc["paths"][path][method]["requestBody"]["content"]["application/json"]["example"].clone()
    };
    for (path, entry) in doc["paths"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(path, _)| path.starts_with("/api/llm/"))
    {
        for (method, op) in entry.as_object().unwrap() {
            if method == "parameters" {
                continue;
            }
            assert!(
                op["responses"]["200"]["content"]["application/json"]["schema"]["$ref"].is_string(),
                "Missing response schema: {method} {path}"
            );
            if ["post", "put"].contains(&method.as_str()) {
                assert_eq!(op["requestBody"]["required"], true, "{method} {path}");
                assert!(
                    op["requestBody"]["content"]["application/json"]["schema"]["$ref"].is_string()
                );
            }
        }
    }
    // Save the published example without credentials so probes never contact an external endpoint.
    let input = request("/api/llm/profiles", "post");
    let saved = f
        .authorized(Method::POST, "/api/llm/profiles", input.clone())
        .await;
    assert_eq!(saved["id"], "primary");
    f.authorized(
        Method::PUT,
        "/api/llm/active",
        request("/api/llm/active", "put"),
    )
    .await;
    let profiles = f
        .authorized(Method::GET, "/api/llm/profiles", Value::Null)
        .await;
    let profile = profiles["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "primary")
        .unwrap();
    assert_eq!(profile["clientIdentity"], input["clientIdentity"]);
    assert_eq!(profile["apiKey"], "");
    assert_eq!(profile["models"][0]["contextWindow"], 128000);
    let identity = f
        .authorized(
            Method::POST,
            "/api/llm/identity",
            request("/api/llm/identity", "post"),
        )
        .await;
    assert_eq!(identity["effectiveFormat"], "responses");
    assert_eq!(identity["path"], "/v1/responses");
    assert_eq!(identity["upstreamVerified"], false);
    for path in ["/api/llm/test", "/api/llm/models"] {
        let result = f
            .authorized(Method::POST, path, request(path, "post"))
            .await;
        assert_eq!(result["ok"], false);
        assert_eq!(result["configured"], false);
    }
    let caps = f
        .authorized(
            Method::PUT,
            "/api/llm/capabilities",
            request("/api/llm/capabilities", "put"),
        )
        .await;
    assert_eq!(caps["speech"], "primary/tts-1");
    f.authorized(
        Method::POST,
        "/api/llm/profiles",
        json!({ "id": "primary", "apiKey": "private-fixture-key" }),
    )
    .await;
    let profiles = f
        .authorized(Method::GET, "/api/llm/profiles", Value::Null)
        .await;
    assert!(!profiles.to_string().contains("private-fixture-key"));
    for path in [
        "/api/llm/test",
        "/api/llm/models",
        "/api/llm/active",
        "/api/llm/identity",
    ] {
        let method = if path.ends_with("active") {
            Method::PUT
        } else {
            Method::POST
        };
        let (status, _) = f
            .request(
                method,
                path,
                json!({ "id": "missing" }),
                Some(("x-auth-key", "contract-fixture")),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    let (status, _) = f.request(Method::POST, "/api/llm/profiles", json!({
        "id": "primary", "clientIdentity": { "preset": "custom", "headers": { "authorization": "forbidden" } },
    }), Some(("x-auth-key", "contract-fixture"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    f.authorized(
        Method::POST,
        "/api/llm/profiles",
        json!({ "id": "primary", "clientIdentity": null }),
    )
    .await;
    let profiles = f
        .authorized(Method::GET, "/api/llm/profiles", Value::Null)
        .await;
    assert_eq!(
        profiles["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "primary")
            .unwrap()["clientIdentity"],
        input["clientIdentity"]
    );
    f.authorized(
        Method::POST,
        "/api/llm/profiles",
        json!({ "id": "primary", "clientIdentity": { "preset": "default" } }),
    )
    .await;
    let profiles = f
        .authorized(Method::GET, "/api/llm/profiles", Value::Null)
        .await;
    assert_eq!(
        profiles["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "primary")
            .unwrap()["clientIdentity"]["preset"],
        "default"
    );
    f.authorized(Method::GET, "/api/llm/capabilities", Value::Null)
        .await;
    f.authorized(Method::GET, "/api/llm/effort", Value::Null)
        .await;
    let old_effort = exm_core::provider::reasoning_effort();
    let old_cap = exm_core::provider::reasoning_token_cap();
    let updated = f
        .authorized(
            Method::PUT,
            "/api/llm/effort",
            request("/api/llm/effort", "put"),
        )
        .await;
    assert_eq!(updated["effectiveCap"], 8192);
    let unchanged = f
        .authorized(
            Method::PUT,
            "/api/llm/effort",
            json!({ "effort": null, "reasoningTokenCap": null }),
        )
        .await;
    assert_eq!(unchanged["effectiveCap"], 8192);
    exm_core::provider::set_reasoning_effort(old_effort.as_deref());
    exm_core::provider::set_reasoning_token_cap(old_cap);
    f.authorized(Method::DELETE, "/api/llm/profiles/primary", Value::Null)
        .await;
    // The existing exchange artifact also validates real directory/capability
    // responses against the Core-backed schemas in the exported document.
    let directory = f
        .authorized(Method::GET, "/api/commands", Value::Null)
        .await;
    let snapshot = f
        .authorized(Method::GET, "/api/capabilities", Value::Null)
        .await;
    let typed_directory: exm_core::command::CommandDirectorySnapshot =
        serde_json::from_value(directory).unwrap();
    let typed_snapshot: exm_core::command::CapabilitySnapshot =
        serde_json::from_value(snapshot.clone()).unwrap();
    assert_eq!(typed_snapshot.entry, exm_core::command::CommandEntry::Http);
    let executable: BTreeSet<_> = typed_directory
        .entries
        .iter()
        .filter(|entry| entry.executable)
        .map(|entry| entry.descriptor.name.clone())
        .collect();
    assert_eq!(
        typed_snapshot.commands.into_iter().collect::<BTreeSet<_>>(),
        executable
    );
    let _: exm_core::capabilities::TaskCapabilitySnapshot =
        serde_json::from_value(snapshot["taskEnvironment"].clone()).unwrap();
    verify_workflow_exchanges(&f).await;
    if let Ok(path) = std::env::var("EXM_OPENAPI_CONTRACT_EXCHANGES") {
        std::fs::write(
            path,
            serde_json::to_vec_pretty(&*f.exchanges.lock().unwrap()).unwrap(),
        )
        .unwrap();
    }
}

async fn verify_workflow_exchanges(f: &Fixture) {
    let session = f.core.create_session("workflow contract fixture").unwrap();
    let base = format!("/api/sessions/{}", session.id);
    let empty = f
        .authorized(Method::GET, &format!("{base}/workflow"), Value::Null)
        .await;
    assert!(empty["goal"].is_null() && empty["spec"].is_null());
    f.core
        .goal_update(
            &session.id,
            "start",
            Some("Inspect local fixture"),
            None,
            None,
            None,
        )
        .unwrap();
    f.core
        .goal_update(&session.id, "pause", None, None, None, None)
        .unwrap();
    f.core
        .spec_update(
            &session.id,
            "Inspect local fixture",
            vec!["temporary project".into()],
            vec!["No external effects".into()],
            vec!["Read original bytes".into()],
            Vec::new(),
            None,
        )
        .unwrap();
    f.core.set_plan_mode(&session.id, true);
    exm_core::plan::push_item(
        &session.id,
        exm_core::plan::PlanItem {
            id: "contract-plan".into(),
            tool: "edit".into(),
            target: "unused-fixture.txt".into(),
            action: "edit".into(),
            args: json!({"path":"unused-fixture.txt"}),
            created_at: exm_core::types::now_iso(),
        },
    );
    let view = f
        .authorized(Method::GET, &format!("{base}/workflow"), Value::Null)
        .await;
    assert_eq!(view["goal"]["status"], "paused");
    assert_eq!(view["spec"]["revision"], 1);
    assert_eq!(view["plan"]["count"], 1);
    assert!(view["goal"].get("autoContinue").is_none());
    let plan = f
        .authorized(Method::GET, &format!("{base}/plan"), Value::Null)
        .await;
    assert_eq!(plan["items"][0]["id"], "contract-plan");
    let rejected = f
        .authorized(
            Method::POST,
            &format!("{base}/plan"),
            json!({"action":"reject"}),
        )
        .await;
    assert_eq!(rejected["kept"], 1);
    let switched = f
        .authorized(
            Method::POST,
            &format!("{base}/plan"),
            json!({"action":"setMode","plan":false}),
        )
        .await;
    assert_eq!(switched["mode"], "execute");
    assert_eq!(
        f.core.plan_list(&session.id).len(),
        1,
        "rejected plan is retained without executing edit"
    );
    let queued = f
        .accepted(
            &format!("{base}/queue"),
            json!({"task":"Never execute this queued contract fixture","source":"contract"}),
        )
        .await;
    assert_eq!(queued["pending"], true);
    let id = queued["queueId"].as_str().unwrap();
    let edited = f
        .authorized(
            Method::PATCH,
            &format!("{base}/queue/{id}"),
            json!({"task":"Keep pending corrected fixture","revision":1}),
        )
        .await;
    assert_eq!(edited["item"]["revision"], 2);
    assert!(edited["item"].get("created_at").is_some());
    f.authorized(
        Method::POST,
        &format!("{base}/queue/{id}/move"),
        json!({"position":1}),
    )
    .await;
    let snapshot = f
        .authorized(Method::GET, &format!("{base}/queue"), Value::Null)
        .await;
    assert_eq!(snapshot["queued"], 1);
    assert_eq!(snapshot["running"], 0);
    assert!(snapshot["batch"].is_null());
    f.authorized(Method::DELETE, &format!("{base}/queue/{id}"), Value::Null)
        .await;
    f.authorized(Method::DELETE, &format!("{base}/queue"), Value::Null)
        .await;
    assert!(exm_core::task_queue::list(&session.id).is_empty());
    exm_core::plan::approve(&session.id);
    // Session files are owned by Fixture's disposable root. Deletion through
    // the durable execution ledger is a separate, Unix-only lifecycle test.
}
