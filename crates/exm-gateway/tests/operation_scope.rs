//! Real-router regressions for request-local console browsing; no external services.
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use exm_core::{
    config::ExmConfig,
    memory::{MemoryDraft, MemoryKind},
    types::ChannelFlow,
    Core,
};
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc};
use tower::ServiceExt;

struct Fixture {
    core: Arc<Core>,
    app: Router,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("exm-operation-scope-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut config = ExmConfig::load(&root);
        config.agents_dir = root.join("entities");
        config.data_dir = root.join("data");
        config.memory_md_path = root.join("global-memory.md");
        config.workspace_root = root.join("workspace");
        config.memory_half_life_days = 30.0;
        config.use_mock = true;
        config.security.auth_key = "scope-fixture".into();
        let core = Arc::new(Core::with_config(config).unwrap());
        for (id, name) in [("alpha", "Alpha"), ("beta", "Beta")] {
            core.registry()
                .create_group(Some(id.into()), &format!("{name} Group"), "fixture")
                .unwrap();
            core.registry().upsert_agent(id, serde_json::from_value(json!({
                "identifier": "chief", "name": name, "tier": "orchestrator", "description": "fixture", "domain": "fixture"
            })).unwrap(), None).unwrap();
            core.registry().set_primary(id, "chief").unwrap();
            core.store
                .create_session_in(&format!("scope {name}"), id, None)
                .unwrap();
            let job = serde_json::from_value(json!({ "id": format!("job-{id}"), "name": name, "prompt": "fixture", "cron": "0 9 * * *", "group": id, "enabled": true, "createdAt": "" })).unwrap();
            core.cron.upsert(job).unwrap();
            let session = core.store.list_sessions_in_group(id).unwrap().remove(0);
            let flow: ChannelFlow = serde_json::from_value(json!({ "id": format!("channel:{id}"), "channelId": "channel", "chatKey": id,
                "displayName": name, "activeSession": session.id, "lastActiveAt": "", "createdAt": "" })).unwrap();
            core.store.put_channel_flow(&flow).unwrap();
            core.memory
                .remember(
                    &MemoryDraft::new(
                        MemoryKind::Fact,
                        format!("scope {name}"),
                        format!("scope fixture {name}"),
                    )
                    .group(id),
                )
                .unwrap();
            let dir = core.registry().group_dir(id).unwrap();
            std::fs::write(dir.join("MEMORY.md"), format!("File {name}")).unwrap();
        }
        core.registry().upsert_single(serde_json::from_value(json!({ "identifier":"solo", "name":"Solo", "tier":"unit", "domain":"fixture", "description":"fixture" })).unwrap(), None).unwrap();
        core.registry().set_active_group("alpha").unwrap();
        std::fs::write(
            core.config().memory_md_path.clone(),
            "Global file must not change",
        )
        .unwrap();
        Self {
            app: exm_gateway::build_router(core.clone()),
            core,
            root,
        }
    }

    async fn request(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("x-auth-key", "scope-fixture")
            .header("content-type", "application/json")
            .body(if body.is_null() {
                Body::empty()
            } else {
                Body::from(body.to_string())
            })
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 2_000_000).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| json!({ "text": String::from_utf8_lossy(&bytes) })),
        )
    }

    async fn get(&self, path: &str) -> Value {
        let (status, body) = self.request("GET", path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        body
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn roster_sessions_search_flows_and_jobs_follow_explicit_targets_without_switching() {
    let f = Fixture::new();
    let health = f.get("/api/health").await;
    assert!(health["features"]
        .as_array()
        .unwrap()
        .contains(&json!("operation-scope-v1")));
    for (id, name) in [("alpha", "Alpha"), ("beta", "Beta")] {
        let roster = f.get(&format!("/api/agents?target={id}")).await;
        assert_eq!(roster[0]["name"], name);
        for path in ["/api/sessions", "/api/channels/flows", "/api/cron"] {
            let rows = f.get(&format!("{path}?target={id}")).await;
            assert_eq!(rows.as_array().unwrap().len(), 1, "{path}: {rows}");
            if path == "/api/sessions" {
                assert_eq!(rows[0]["groupId"], id);
            } else if path == "/api/cron" {
                assert_eq!(rows[0]["group"], id);
            } else {
                assert_eq!(rows[0]["displayName"], name);
            }
        }
        let search = f
            .get(&format!("/api/sessions/search?q=scope&target={id}&limit=1"))
            .await;
        assert_eq!(search["hits"].as_array().unwrap().len(), 1);
        assert_eq!(search["hits"][0]["title"], format!("scope {name}"));
        assert_eq!(f.core.registry().active_scope(), "alpha");
    }
    assert_eq!(
        f.get("/api/agents?target=single%3Asolo").await[0]["name"],
        "Solo"
    );
    assert_eq!(f.get("/api/cron?target=single%3Asolo").await, json!([]));
}

#[tokio::test]
async fn memory_entries_stats_search_and_files_use_the_selected_object() {
    let f = Fixture::new();
    for (id, name) in [("alpha", "Alpha"), ("beta", "Beta")] {
        let entries = f.get(&format!("/api/memory?target={id}")).await;
        assert_eq!(entries.as_array().unwrap().len(), 1);
        assert_eq!(entries[0]["title"], format!("scope {name}"));
        assert_eq!(
            f.get(&format!("/api/memory/stats?target={id}")).await["memory"]["total"],
            1
        );
        assert_eq!(
            f.get(&format!("/api/memory/md?target={id}")).await["content"],
            format!("File {name}")
        );
        let (status, result) = f
            .request(
                "POST",
                &format!("/api/memory/search?target={id}"),
                json!({"query":"scope fixture", "limit":20}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result["hits"].as_array().unwrap().len(), 1);
        assert_eq!(result["hits"][0]["entry"]["title"], format!("scope {name}"));
    }
    let (status, _) = f
        .request(
            "PUT",
            "/api/memory/md?target=beta",
            json!({"content":"Edited Beta only"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        f.get("/api/memory/md?target=alpha").await["content"],
        "File Alpha"
    );
    assert_eq!(
        f.get("/api/memory/md?target=beta").await["content"],
        "Edited Beta only"
    );
    assert_eq!(
        std::fs::read_to_string(f.core.config().memory_md_path.clone()).unwrap(),
        "Global file must not change"
    );
    assert_eq!(f.core.registry().active_scope(), "alpha");
}

#[tokio::test]
async fn memory_mutations_and_tombstones_do_not_cross_objects() {
    let f = Fixture::new();
    let alpha = f.get("/api/memory?target=alpha").await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let beta = f.get("/api/memory?target=beta").await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    for (method, suffix, body) in [
        ("DELETE", "", Value::Null),
        ("POST", "/pin", json!({"pinned":true})),
        ("PUT", "", json!({"title":"wrong"})),
        ("GET", "/versions", Value::Null),
    ] {
        let (status, _) = f
            .request(
                method,
                &format!("/api/memory/{alpha}{suffix}?target=beta"),
                body,
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    // Decay measures whole seconds; age isolated fixture records instead of sleeping.
    let db = exm_core::fsdb::FsDb::open(&f.core.config().data_dir).unwrap();
    for id in [&alpha, &beta] {
        let mut entry = f.core.memory_get_entry(id).unwrap().unwrap();
        entry.updated_at = (chrono::Utc::now() - chrono::Duration::days(60)).to_rfc3339();
        db.put("memory/entries", id, &entry).unwrap();
    }
    let before = f.core.memory_get_entry(&beta).unwrap().unwrap().importance;
    let (status, _) = f
        .request("POST", "/api/memory/decay?target=alpha", Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        f.core.memory_get_entry(&beta).unwrap().unwrap().importance,
        before
    );
    assert!(f.core.memory_get_entry(&alpha).unwrap().unwrap().importance < before);
    assert_eq!(
        f.request(
            "DELETE",
            &format!("/api/memory/{alpha}?target=alpha"),
            Value::Null
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        f.get("/api/memory/forgotten?target=alpha").await["entries"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        f.get("/api/memory/forgotten?target=beta").await["entries"],
        json!([])
    );
    assert_eq!(
        f.request(
            "POST",
            &format!("/api/memory/{alpha}/restore?target=beta"),
            json!({})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn single_memory_scope_follows_private_and_shared_visibility_without_switching() {
    let f = Fixture::new();
    let alpha_shared = f.get("/api/memory?target=alpha").await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut expected = Vec::new();
    for (name, group, agent, visible) in [
        ("alpha solo", Some("alpha"), Some("solo"), false),
        ("single solo", Some("single:solo"), Some("solo"), true),
        ("single other", Some("single:solo"), Some("other"), false),
        ("alpha other", Some("alpha"), Some("other"), false),
        ("beta solo", Some("beta"), Some("solo"), false),
        ("global shared", None, None, true),
        ("global solo", None, Some("solo"), true),
        ("global other", None, Some("other"), false),
    ] {
        let mut draft =
            MemoryDraft::new(MemoryKind::Fact, name, format!("visibility fixture {name}"));
        draft.group_id = group.map(str::to_string);
        draft.agent_id = agent.map(str::to_string);
        let entry = f.core.memory.remember(&draft).unwrap();
        if visible {
            expected.push(entry.id);
        }
    }
    let entries = f.get("/api/memory?target=single%3Asolo").await;
    assert!(entries
        .as_array()
        .unwrap()
        .iter()
        .all(|entry| entry["id"] != alpha_shared));
    let mut actual: Vec<String> = entries
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap().to_string())
        .collect();
    actual.sort();
    expected.sort();
    assert_eq!(actual, expected);
    let stats = f.get("/api/memory/stats?target=single%3Asolo").await;
    assert_eq!(stats["memory"]["total"], expected.len());
    assert_eq!(stats["memory"]["individual"], 2);
    let (status, entry) = f
        .request(
            "POST",
            "/api/memory?target=single%3Asolo",
            json!({
                "title":"New solo memory", "body":"fixture", "agentId":"other",
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{entry}");
    assert_eq!(entry["agentId"], "solo");
    assert_eq!(entry["groupId"], "single:solo");
    assert_eq!(
        f.get("/api/memory/md?target=beta").await["content"],
        "File Beta"
    );
    assert_eq!(
        std::fs::read_to_string(f.core.config().memory_md_path.clone()).unwrap(),
        "Global file must not change"
    );
    assert_eq!(f.core.registry().active_scope(), "alpha");
}

#[tokio::test]
async fn scoped_memory_writes_render_only_the_selected_objects_file() {
    let f = Fixture::new();
    let id = f.get("/api/memory?target=alpha").await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    for (method, suffix, body) in [
        ("POST", "/pin", json!({"pinned":true})),
        ("PUT", "", json!({"title":"Edited alpha"})),
        ("POST", "/rollback", json!({"toVersion":1})),
        ("DELETE", "", Value::Null),
        ("POST", "/restore", json!({})),
    ] {
        let (status, result) = f
            .request(
                method,
                &format!("/api/memory/{id}{suffix}?target=alpha"),
                body,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{method} {suffix}: {result}");
        assert_eq!(
            f.get("/api/memory/md?target=beta").await["content"],
            "File Beta"
        );
        assert_eq!(
            std::fs::read_to_string(f.core.config().memory_md_path.clone()).unwrap(),
            "Global file must not change"
        );
    }
    let (status, entry) = f
        .request(
            "POST",
            "/api/memory?target=alpha",
            json!({"title":"Pinned alpha", "body":"fixture", "pin":true}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{entry}");
    assert!(f.get("/api/memory/md?target=alpha").await["content"]
        .as_str()
        .unwrap()
        .contains("Pinned alpha"));
    assert_eq!(
        f.get("/api/memory/md?target=beta").await["content"],
        "File Beta"
    );
    assert_eq!(
        std::fs::read_to_string(f.core.config().memory_md_path.clone()).unwrap(),
        "Global file must not change"
    );
    assert_eq!(f.core.registry().active_scope(), "alpha");
}

#[tokio::test]
async fn scoped_stats_do_not_mislabel_identifier_only_outcomes_as_group_history() {
    let f = Fixture::new();
    f.core
        .memory
        .record_agent_outcome("chief", "done", 0.8)
        .unwrap();
    assert_eq!(f.get("/api/memory/stats").await["agentStats"][0]["runs"], 1);
    for target in ["alpha", "beta", "single%3Asolo"] {
        let stats = f.get(&format!("/api/memory/stats?target={target}")).await;
        assert_eq!(stats["agentStats"], json!([]));
        assert_eq!(stats["agentStatsScope"], "unavailable");
    }
}

#[tokio::test]
async fn unknown_targets_fail_closed_instead_of_using_the_active_object() {
    let f = Fixture::new();
    for path in [
        "agents",
        "sessions",
        "sessions/search?q=scope",
        "channels/flows",
        "cron",
        "cron/runs",
        "memory",
        "memory/md",
        "memory/stats",
        "memory/forgotten",
    ] {
        let separator = if path.contains('?') { '&' } else { '?' };
        let (status, body) = f
            .request(
                "GET",
                &format!("/api/{path}{separator}target=missing"),
                Value::Null,
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
    }
    assert_eq!(f.core.registry().active_scope(), "alpha");
}
