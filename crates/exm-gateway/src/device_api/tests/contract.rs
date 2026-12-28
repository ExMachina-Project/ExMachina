//! 对账装配后的设备路由、HTTP 文档与管理入口返回的实际错误回执。
use super::*;

const ROOT: &str = "/api/nexus/devices";

fn assert_failure(value: &Value, code: &str) {
    assert_eq!(value["experimental"], true);
    assert_eq!(value["code"], code, "{value}");
    assert_eq!(value["status"], "failed");
    assert!(value["requestId"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(value["error"].as_str().is_some_and(|s| !s.is_empty()));
    for flag in ["replayAllowed", "retryAutomatically", "commitUnconfirmed"] {
        assert_eq!(value[flag], false, "{flag}");
    }
    assert!(value.get("result").is_none());
}

#[tokio::test]
async fn device_rejections_keep_receipts_through_gateway_middleware() {
    let f = Fixture::new(true, "isolated-key");
    let workspace = f.session.workspace.as_deref().unwrap();
    let (status, failure) = f
        .request("GET", "", Value::Null, None, Some(workspace))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_failure(&failure, "device_auth_required");
    for key in ["wrong", "isolated-key "] {
        let (status, failure) = f
            .request("GET", "", Value::Null, Some(key), Some(workspace))
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_failure(&failure, "device_auth_required");
    }
    let response = f
        .app
        .clone()
        .oneshot(
            Request::get(ROOT)
                .header("authorization", "Bearer isolated-key")
                .header("x-exm-workspace", workspace)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let (status, failure) = f
        .request("GET", "", Value::Null, Some("isolated-key"), None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_failure(&failure, "invalid_request");

    for (content_type, data, expected) in [
        ("text/plain", "{}".to_string(), StatusCode::BAD_REQUEST),
        ("application/json", "{".to_string(), StatusCode::BAD_REQUEST),
        (
            "application/json",
            "{}".to_string(),
            StatusCode::BAD_REQUEST,
        ),
        (
            "application/json",
            " ".repeat(16 * 1024 + 1),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        let request = Request::post(format!("{ROOT}/discover"))
            .header("content-type", content_type)
            .header("x-auth-key", "isolated-key")
            .header("x-exm-workspace", workspace)
            .body(Body::from(data))
            .unwrap();
        let response = f.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), expected);
        let bytes = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
        let code = if expected == StatusCode::PAYLOAD_TOO_LARGE {
            "limit_exceeded"
        } else {
            "invalid_request"
        };
        assert_failure(&serde_json::from_slice(&bytes).unwrap(), code);
    }
    assert!(f.core.devices().candidates().is_empty());
    assert!(f.core.devices().audits().is_empty());
    let f = Fixture::new(true, "");
    let (status, failure) = f
        .request("GET", "", Value::Null, None, f.session.workspace.as_deref())
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_failure(&failure, "device_auth_required");
}

#[tokio::test]
async fn invalid_discovery_preserves_the_last_confirmed_candidate_snapshot() {
    let f = Fixture::new(true, "isolated-key");
    let valid = json!({"transport":"bluetooth", "scope":"http-fixture", "durationSecs":1});
    let (status, _) = f
        .call(
            "POST",
            "/discover",
            json!({"request":valid,"confirmed":true}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let service = f.core.devices();
    let original = service.candidates();
    assert_eq!(original.len(), 1);
    assert_eq!(original[0].id, "speaker");
    let audits = service.audits();
    let mut missing = valid.clone();
    missing.as_object_mut().unwrap().remove("scope");
    let mut invalid = vec![missing];
    for (field, value) in [
        ("scope", json!("  ")),
        ("scope", json!("http-fixture\n")),
        ("scope", json!("x".repeat(257))),
        ("durationSecs", json!(0)),
        ("durationSecs", json!(301)),
        ("maxResults", json!(257)),
        ("extra", json!(true)),
    ] {
        let mut request = valid.clone();
        request[field] = value;
        invalid.push(request);
    }
    let mut ids = BTreeSet::new();
    for request in invalid {
        let (status, reply) = f
            .call(
                "POST",
                "/discover",
                json!({"request":request,"confirmed":true}),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{request}");
        assert_failure(&reply, "invalid_request");
        assert!(ids.insert(reply["requestId"].as_str().unwrap().to_owned()));
        assert_eq!(service.candidates(), original);
        assert_eq!(service.audits(), audits);
        assert!(test_evidence::pending(&f.root).is_empty());
    }
    assert!(service.records().is_empty());
    assert!(service.active_requests().is_empty());
    assert!(!service.is_closed());
}

#[tokio::test]
async fn live_device_routes_match_published_methods_inputs_and_responses() {
    let f = Fixture::new(false, "isolated-key");
    let response = f
        .app
        .clone()
        .oneshot(
            Request::get("/api/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap();
    let doc: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(doc, crate::openapi::generate());
    let mut actual = BTreeSet::new();
    for (path, methods) in crate::openapi::router_paths(&f.app) {
        if !path.starts_with(ROOT) {
            continue;
        }
        let normalized = path.replace(":id", "{id}").replace(":request", "{request}");
        for method in methods {
            assert!(actual.insert((method.to_lowercase(), normalized.clone())));
        }
    }
    assert_eq!(actual.len(), 13);
    let mut listed = BTreeSet::new();
    for (path, item) in doc["paths"].as_object().unwrap() {
        let Some(suffix) = path.strip_prefix(ROOT) else {
            continue;
        };
        for (method, op) in item.as_object().unwrap() {
            if method == "parameters" {
                continue;
            }
            listed.insert((method.clone(), path.clone()));
            assert_eq!(op["x-configured-auth-required"], true);
            assert_eq!(op["parameters"][0]["required"], true);
            let input = match suffix {
                "/discover" => Some("DeviceDiscoverInput"),
                "/{id}/pair" | "/{id}/grants" => Some("DeviceGrantInput"),
                "/{id}/camera-confirmation" => Some("DeviceCameraConfirmationInput"),
                "/{id}/actions/audio-play" => Some("DeviceAudioInput"),
                "/{id}/actions/camera-capture" | "/{id}/actions/{request}/cancel" => {
                    Some("DeviceSubjectInput")
                }
                _ => None,
            };
            if let Some(name) = input {
                assert_eq!(op["requestBody"]["required"], true);
                let body = &op["requestBody"]["content"]["application/json"];
                assert_eq!(
                    body["schema"]["$ref"],
                    format!("#/components/schemas/{name}")
                );
                let example = body["example"].clone();
                match name {
                    "DeviceDiscoverInput" => {
                        serde_json::from_value::<DiscoverBody>(example).unwrap();
                    }
                    "DeviceGrantInput" => {
                        serde_json::from_value::<GrantBody>(example).unwrap();
                    }
                    "DeviceCameraConfirmationInput" => {
                        serde_json::from_value::<ConfirmBody>(example).unwrap();
                    }
                    "DeviceAudioInput" => {
                        serde_json::from_value::<AudioBody>(example).unwrap();
                    }
                    _ => {
                        serde_json::from_value::<SubjectBody>(example).unwrap();
                    }
                }
            } else {
                assert!(op.get("requestBody").is_none(), "{path}");
            }
            for code in [
                "200", "400", "401", "403", "404", "409", "413", "501", "503",
            ] {
                let schema = &op["responses"][code]["content"]["application/json"]["schema"];
                let name = match (code, suffix) {
                    ("200", "") => "DeviceDirectory",
                    ("200", _) => "DeviceReceipt",
                    _ => "DeviceError",
                };
                assert_eq!(schema["$ref"], format!("#/components/schemas/{name}"));
                assert!(doc["components"]["schemas"][name].is_object());
            }
        }
    }
    assert_eq!(listed, actual);
}
