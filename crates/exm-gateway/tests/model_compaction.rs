//! 真实 Router 的档案契约回归；只用一次性目录与合成档案，不调用模型。
use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    Router,
};
use exm_core::{
    config::{ExmConfig, LlmConfig, LlmProfile, ModelEntry},
    Core,
};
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
        let root =
            std::env::temp_dir().join(format!("exm-model-compaction-api-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let mut config = ExmConfig::load_readonly(&root);
        config.data_dir = root.join(".exmachina/data");
        config.agents_dir = root.join("entities");
        config.memory_enabled = false;
        config.use_mock = true;
        config.security.auth_key = "synthetic-compaction-key".into();
        config.llm = LlmConfig {
            base_url: "http://fixture.invalid".into(),
            api_key: "synthetic-main-key".into(),
            api_keys: vec!["synthetic-pool-key".into()],
            model: "team/chat".into(),
            ..LlmConfig::default()
        };
        config.active_profile = "active".into();
        config.llm_profiles = vec![LlmProfile {
            id: "active".into(),
            name: "Synthetic fixture".into(),
            base_url: "http://fixture.invalid".into(),
            api_key: "synthetic-main-key".into(),
            api_keys: vec!["synthetic-pool-key".into()],
            model: "team/chat".into(),
            models: vec![ModelEntry {
                model: "team/chat".into(),
                vision: true,
                audio: true,
                context_window: 10_000,
                ..Default::default()
            }],
            ..Default::default()
        }];
        config.save().unwrap();
        let core = Arc::new(Core::with_config(config).unwrap());
        let app = exm_gateway::build_router(core.clone());
        Self { root, core, app }
    }

    async fn request(&self, method: Method, path: &str, value: Value) -> (StatusCode, Value) {
        self.raw_request(method, path, value.to_string()).await
    }

    async fn raw_request(&self, method: Method, path: &str, json: String) -> (StatusCode, Value) {
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("x-auth-key", "synthetic-compaction-key")
                    .header("content-type", "application/json")
                    .body(Body::from(json))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 5_000_000).await.unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            json!({
                "message":String::from_utf8_lossy(&bytes)
            })
        });
        (status, body)
    }

    fn config_bytes(&self) -> Vec<u8> {
        std::fs::read(self.root.join(".exmachina/config.json")).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn compaction_api_valid_override_stays_closed_until_runtime_is_ready() {
    let f = Fixture::new();
    let before = f.config_bytes();
    let snapshot = f.core.config();
    for trigger in [
        json!({"mode":"context","ratio":0.10}),
        json!({"mode":"context","ratio":0.65}),
        json!({"mode":"context","ratio":0.95}),
        json!({"mode":"turns","every":1}),
        json!({"mode":"turns","every":8}),
        json!({"mode":"turns","every":exm_core::config::MAX_COMPACTION_TURNS}),
    ] {
        let (status, body) = f
            .request(
                Method::POST,
                "/api/llm/profiles",
                json!({
                    "id":"active","expectedRevision":snapshot.llm_profiles[0].revision,
                    "models":[{"model":"team/chat","compactionTrigger":trigger}]
                }),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
        assert_eq!(body["code"], "compaction_trigger_unavailable");
        assert_eq!(body["retryAutomatically"], false);
        assert!(Arc::ptr_eq(&snapshot, &f.core.config()));
        assert_eq!(f.config_bytes(), before);
    }
}

#[tokio::test]
async fn compaction_api_invalid_shape_identity_and_window_never_publish() {
    let f = Fixture::new();
    let before = f.config_bytes();
    let snapshot = f.core.config();
    // 网关 normalize_rejection 将字段提取失败统一映射为 JSON 400。
    for models in [
        json!([{"model":"team/chat","compactionTrigger":null}]),
        json!([{"model":"team/chat","compactionTrigger":["turns",8]}]),
        json!([{"model":"team/chat","compactionTrigger":{"mode":"context","ratio":0.099}}]),
        json!([{"model":"team/chat","compactionTrigger":{"mode":"context","ratio":0.951}}]),
        json!([{"model":"team/chat","compactionTrigger":{"mode":"turns","every":exm_core::config::MAX_COMPACTION_TURNS + 1}}]),
        json!([{"model":"team/chat","compactionTrigger":{"mode":"turns","every":0}}]),
        json!([{"model":"team/chat","compactionTrigger":{"mode":"context","ratio":0.65,"every":8}}]),
        json!([{"model":"team/chat","compactionTrigger":{"mode":"unknown"}}]),
        json!([{"model":"team/chat","contextWindow":0,"compactionTrigger":{"mode":"context","ratio":0.65}}]),
        json!([{"model":"team/chat"},{"model":" team/chat "}]),
        json!([{"model":" ","compactionTrigger":{"mode":"inherit"}}]),
        json!([{"model":" team/chat ","compactionTrigger":{"mode":"inherit"}}]),
        json!([{"model":"other/chat","compactionTrigger":{"mode":"context","ratio":0.65}}]),
    ] {
        let (status, body) = f
            .request(
                Method::POST,
                "/api/llm/profiles",
                json!({"id":"active","expectedRevision":snapshot.llm_profiles[0].revision,"models":models}),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(Arc::ptr_eq(&snapshot, &f.core.config()));
        assert_eq!(f.config_bytes(), before);
    }
    for trigger in [
        r#"{"mode":"inherit","mode":"turns","every":8}"#,
        r#"{"mode":"turns","every":0,"every":8}"#,
        r#"{"mode":"turns","every":18446744073709551616}"#,
        r#"{"mode":"context","ratio":1e400}"#,
    ] {
        let revision = &snapshot.llm_profiles[0].revision;
        let raw = format!(
            r#"{{"id":"active","expectedRevision":"{revision}","models":[{{"model":"team/chat","compactionTrigger":{trigger}}}]}}"#
        );
        let (status, body) = f.raw_request(Method::POST, "/api/llm/profiles", raw).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(Arc::ptr_eq(&snapshot, &f.core.config()));
        assert_eq!(f.config_bytes(), before);
    }
}

#[tokio::test]
async fn compaction_api_inherit_and_legacy_updates_keep_active_profile_and_keys() {
    let f = Fixture::new();
    let before = f.core.config();
    let original = before.llm_profiles[0].clone();
    for model in [
        json!({"model":"team/chat"}),
        json!({"model":"team/chat","compactionTrigger":{"mode":"inherit"}}),
    ] {
        let revision = f.core.config().llm_profiles[0].revision.clone();
        let (status, body) = f
            .request(
                Method::POST,
                "/api/llm/profiles",
                json!({"id":"active","expectedRevision":revision,"models":[model]}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let config = f.core.config();
        assert_eq!(config.active_profile, "active");
        assert_eq!(
            serde_json::to_value(&config.llm).unwrap(),
            serde_json::to_value(&before.llm).unwrap()
        );
        assert_eq!(config.llm_profiles[0].api_key, original.api_key);
        assert_eq!(config.llm_profiles[0].api_keys, original.api_keys);
        assert_eq!(config.llm_profiles[0].models[0].compaction_trigger, None);
        assert_eq!(config.llm_profiles[0].models[0].context_window, 10_000);
        assert!(config.llm_profiles[0].models[0].vision);
        assert!(config.llm_profiles[0].models[0].audio);
        assert_eq!(body["revision"], config.llm_profiles[0].revision);
        let (status, profiles) = f
            .request(Method::GET, "/api/llm/profiles", Value::Null)
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(profiles["profiles"][0]["apiKey"], "***已配置***");
        assert!(profiles["profiles"][0]["models"][0]
            .get("compactionTrigger")
            .is_none());
    }
}

#[tokio::test]
async fn compaction_api_non_active_catalog_keeps_explicit_pool_entries_and_other_profiles() {
    let f = Fixture::new();
    let before = f.core.config();
    let (status, created) = f.request(Method::POST, "/api/llm/profiles", json!({
        "id":"other", "baseUrl":"http://fixture.invalid", "model":"team/chat",
        "apiKey":"synthetic-other", "apiKeys":["synthetic-other", "synthetic-spare"],
        "models":[{"model":"team/chat","contextWindow":20000},{"model":"other/chat","audio":true}]
    })).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let original = f.core.config().llm_profiles[1].clone();
    assert_eq!(original.api_keys.len(), 2);
    let (status, saved) = f.request(Method::POST, "/api/llm/profiles", json!({
        "id":"other", "expectedRevision":created["revision"],
        "models":[{"model":"team/chat","compactionTrigger":{"mode":"inherit"}},{"model":"other/chat"}]
    })).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let config = f.core.config();
    assert_eq!(config.active_profile, before.active_profile);
    assert_eq!(config.llm_profiles[0], before.llm_profiles[0]);
    assert_eq!(config.llm_profiles[1], original);
    assert_eq!(saved["revision"], original.revision);
    let reloaded = ExmConfig::load_readonly(&f.root);
    assert_eq!(reloaded.llm_profiles[1].api_keys, original.api_keys);
    assert_eq!(reloaded.llm_profiles[1].models, original.models);
}

#[tokio::test]
async fn compaction_api_openapi_declares_closed_parameters_and_unavailable_response() {
    let f = Fixture::new();
    let (status, api) = f
        .request(Method::GET, "/api/openapi.json", Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK);
    let schemas = &api["components"]["schemas"];
    assert_eq!(
        schemas["CompactionTrigger"]["oneOf"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    for name in ["ProfileModel", "ProfileModelInput"] {
        assert_eq!(
            schemas[name]["properties"]["compactionTrigger"]["$ref"],
            "#/components/schemas/CompactionTrigger"
        );
    }
    let responses = &api["paths"]["/api/llm/profiles"]["post"]["responses"];
    assert!(responses.get("409").is_some());
    assert!(responses.get("501").is_some());
    assert!(responses.get("503").is_some());
    assert!(responses.get("400").is_some());
    assert!(responses.get("422").is_none());
    for name in ["LlmProfile", "LlmProfileSaved"] {
        assert!(schemas[name]["required"]
            .as_array()
            .unwrap()
            .contains(&json!("revision")));
    }
    let (_, health) = f.request(Method::GET, "/api/health", Value::Null).await;
    assert!(!health["features"]
        .as_array()
        .unwrap()
        .iter()
        .any(|feature| {
            feature
                .as_str()
                .is_some_and(|name| name.contains("compaction-trigger"))
        }));
}

#[tokio::test]
async fn compaction_api_stale_missing_and_removed_profile_versions_never_write() {
    let f = Fixture::new();
    let (status, list) = f
        .request(Method::GET, "/api/llm/profiles", Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK);
    let original = list["profiles"][0]["revision"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!original.is_empty());
    let (status, saved) = f
        .request(
            Method::POST,
            "/api/llm/profiles",
            json!({
                "id":"active","expectedRevision":original,"name":"changed outside this draft"
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_ne!(saved["revision"], original);
    let before = f.config_bytes();
    let snapshot = f.core.config();
    for body in [
        json!({"id":"active","expectedRevision":original,"name":"stale ordinary patch"}),
        json!({"id":"active","expectedRevision":original,"models":[{
            "model":"team/chat","compactionTrigger":{"mode":"inherit"}
        }]}),
        json!({"id":"active","models":[{
            "model":"team/chat","compactionTrigger":{"mode":"inherit"}
        }]}),
        json!({"id":"no-longer-present","expectedRevision":original,"baseUrl":"http://fixture.invalid"}),
    ] {
        let (status, body) = f.request(Method::POST, "/api/llm/profiles", body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "llm_profile_revision_conflict");
        assert_eq!(body["retryAutomatically"], false);
        assert_eq!(body["replayAllowed"], false);
        assert!(Arc::ptr_eq(&snapshot, &f.core.config()));
        assert_eq!(f.config_bytes(), before);
    }
    let (status, saved) = f
        .request(
            Method::POST,
            "/api/llm/profiles",
            json!({
                "id":"active","expectedRevision":snapshot.llm_profiles[0].revision,
                "models":[{"model":"team/chat","compactionTrigger":{"mode":"inherit"}}]
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(f.core.config().active_profile, "active");
}

#[tokio::test]
async fn compaction_api_delete_and_recreate_the_same_id_cannot_adopt_an_old_draft() {
    let f = Fixture::new();
    let create = json!({"id":"recreated","baseUrl":"http://fixture.invalid","model":"team/chat"});
    let (status, first) = f
        .request(Method::POST, "/api/llm/profiles", create.clone())
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let revision = first["revision"].as_str().unwrap().to_string();
    let (status, _) = f
        .request(Method::DELETE, "/api/llm/profiles/recreated", Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, second) = f.request(Method::POST, "/api/llm/profiles", create).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_ne!(second["revision"], revision);
    let before = f.config_bytes();
    let (status, body) = f
        .request(
            Method::POST,
            "/api/llm/profiles",
            json!({
                "id":"recreated","expectedRevision":revision,"name":"retired draft"
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "llm_profile_revision_conflict");
    assert_eq!(f.config_bytes(), before);
}

#[tokio::test]
async fn context_policy_defaults_and_existing_experiment_combinations_remain_available() {
    let f = Fixture::new();
    let (status, initial) = f.request(Method::GET, "/api/config", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(initial["experiments"]["contextPruning"], false);
    let limits = initial["experiments"]["contextPruningLimits"].clone();
    for (dynamic, sliding, pruning) in [
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (false, false, true),
        (false, false, false),
    ] {
        let (status, saved) = f
            .request(
                Method::PUT,
                "/api/config",
                json!({
                    "experiments":{
                        "dynamicCompaction":dynamic, "slidingContextWindow":sliding,
                        "contextPruning":pruning
                    }
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        let (status, current) = f.request(Method::GET, "/api/config", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(current["experiments"]["dynamicCompaction"], dynamic);
        assert_eq!(current["experiments"]["slidingContextWindow"], sliding);
        assert_eq!(current["experiments"]["contextPruning"], pruning);
        assert_eq!(current["experiments"]["contextPruningLimits"], limits);
    }
}

#[tokio::test]
async fn context_policy_conflicts_reject_the_whole_patch_before_keys_or_profiles_change() {
    for (initial, rejected) in [
        (
            json!({}),
            json!({"contextPruning":true,"dynamicCompaction":true}),
        ),
        (
            json!({}),
            json!({"contextPruning":true,"slidingContextWindow":true}),
        ),
        (
            json!({}),
            json!({"contextPruning":true,"dynamicCompaction":true,"slidingContextWindow":true}),
        ),
        (
            json!({"dynamicCompaction":true}),
            json!({"contextPruning":true}),
        ),
        (
            json!({"slidingContextWindow":true}),
            json!({"contextPruning":true}),
        ),
        (
            json!({"contextPruning":true}),
            json!({"dynamicCompaction":true}),
        ),
        (
            json!({"contextPruning":true}),
            json!({"slidingContextWindow":true}),
        ),
    ] {
        let f = Fixture::new();
        let (status, saved) = f
            .request(Method::PUT, "/api/config", json!({"experiments":initial}))
            .await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        let original = f.core.config();
        let before = f.config_bytes();
        let (status, body) = f
            .request(
                Method::PUT,
                "/api/config",
                json!({
                    "experiments":rejected, "maxConcurrency":19,
                    "llm":{"apiKey":"rejected-synthetic-key","model":"rejected/model"}
                }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "context_policy_invalid");
        assert!(Arc::ptr_eq(&original, &f.core.config()));
        assert_eq!(f.config_bytes(), before);
    }
}

#[tokio::test]
async fn context_policy_limits_are_validated_while_disabled_and_partial_updates_preserve_defaults()
{
    let f = Fixture::new();
    let original = f.core.config();
    let before = f.config_bytes();
    for limits in [
        json!({"maxCandidates":0}),
        json!({"maxCandidates":33}),
        json!({"maxCalls":0}),
        json!({"maxCalls":3}),
        json!({"timeoutMs":0}),
        json!({"timeoutMs":15001}),
        json!({"maxInputChars":255}),
        json!({"maxInputChars":32769}),
        json!({"maxOutputTokens":63}),
        json!({"maxOutputTokens":2049}),
        json!({"cooldownMs":999}),
        json!({"cooldownMs":300001}),
    ] {
        let (status, body) = f
            .request(
                Method::PUT,
                "/api/config",
                json!({"experiments":{"contextPruningLimits":limits}}),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "context_policy_invalid");
        assert!(Arc::ptr_eq(&original, &f.core.config()));
        assert_eq!(f.config_bytes(), before);
    }
    let (status, saved) = f
        .request(
            Method::PUT,
            "/api/config",
            json!({"experiments":{"contextPruningLimits":{"maxCalls":1}}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let mut expected = original.experiments.context_pruning_limits.clone();
    expected.max_calls = 1;
    assert_eq!(
        serde_json::to_value(&f.core.config().experiments.context_pruning_limits).unwrap(),
        serde_json::to_value(expected).unwrap(),
    );
    assert!(!f.core.config().experiments.context_pruning);
}

#[test]
fn context_policy_save_and_startup_reject_conflicts_before_writing_state() {
    let f = Fixture::new();
    let before = f.config_bytes();
    for (dynamic, sliding) in [(true, false), (false, true), (true, true)] {
        let mut invalid = (*f.core.config()).clone();
        invalid.experiments.context_pruning = true;
        invalid.experiments.dynamic_compaction = dynamic;
        invalid.experiments.sliding_context_window = sliding;
        invalid.data_dir = f.root.join("unopened-data");
        invalid.agents_dir = f.root.join("unopened-entities");
        assert!(invalid.save().is_err());
        assert_eq!(f.config_bytes(), before);
        assert!(Core::with_config(invalid).is_err());
        assert!(!f.root.join("unopened-data").exists());
        assert!(!f.root.join("unopened-entities").exists());
    }
}

#[tokio::test]
async fn instruction_policy_limits_reject_invalid_whole_patches_while_disabled() {
    let f = Fixture::new();
    let original = f.core.config();
    let before = f.config_bytes();
    let mut invalid = Vec::new();
    for (key, minimum, maximum) in [
        ("maxEntries", 1u64, 64u64),
        ("maxEntryChars", 1, 1000),
        ("maxTotalChars", 1, 8000),
        ("maxInputChars", 256, 16384),
        ("maxCalls", 1, 2),
        ("timeoutMs", 1, 10000),
        ("maxOutputTokens", 64, 2048),
    ] {
        for value in [
            json!(minimum - 1),
            json!(maximum + 1),
            Value::Null,
            json!("1"),
        ] {
            let mut limits = json!({});
            limits[key] = value;
            invalid.push(json!({"instructionMemoryLimits":limits}));
        }
    }
    invalid.extend([
        json!({"instructionMemoryLimits":null}),
        json!({"instructionMemoryLimits":[]}),
        json!({"instructionMemoryLimits":{"extra":1}}),
        json!({"instructionMemoryLimits":{"maxEntryChars":2,"maxTotalChars":1}}),
        json!({"instructionMemory":null}),
        json!({"instructionMemory":"false"}),
    ]);
    for experiments in invalid {
        let (status, body) = f
            .request(
                Method::PUT,
                "/api/config",
                json!({
                    "experiments":experiments, "maxConcurrency":19,
                    "llm":{"model":"rejected-model","apiKey":"rejected-synthetic-key"}
                }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{experiments} {body}");
        assert!(Arc::ptr_eq(&original, &f.core.config()));
        assert_eq!(f.config_bytes(), before);
    }
}

#[tokio::test]
async fn instruction_policy_partial_updates_keep_defaults_and_unrelated_settings() {
    let f = Fixture::new();
    let original = f.core.config();
    let (status, body) = f
        .request(
            Method::PUT,
            "/api/config",
            json!({
                "experiments":{"instructionMemoryLimits":{"maxCalls":1},"dynamicCompaction":true}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, current) = f.request(Method::GET, "/api/config", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    let mut expected = original.experiments.instruction_memory_limits.clone();
    expected.max_calls = 1;
    assert_eq!(current["experiments"]["instructionMemory"], false);
    assert_eq!(
        current["experiments"]["instructionMemoryLimits"],
        serde_json::to_value(&expected).unwrap()
    );
    assert_eq!(current["experiments"]["dynamicCompaction"], true);
    assert_eq!(
        f.core.config().llm_profiles[0].api_key,
        original.llm_profiles[0].api_key
    );
    assert_eq!(f.core.config().active_profile, original.active_profile);
    assert_eq!(f.core.config().llm.model, original.llm.model);
    let reopened = ExmConfig::load_readonly(&f.root);
    assert!(!reopened.experiments.instruction_memory);
    assert!(reopened.experiments.dynamic_compaction);
    assert_eq!(
        serde_json::to_value(reopened.experiments.instruction_memory_limits).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
}
