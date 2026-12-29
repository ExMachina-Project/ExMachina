//! 隔离API回归，编写后留待统一测试阶段运行；不启动真实模型。
use super::*;
use axum::body::{to_bytes, Body};
use axum::http::Request;
use exm_core::memory::graph::*;
use exm_core::memory::{MemoryDraft, MemoryKind};
use tower::ServiceExt;

struct Fixture {
    root: std::path::PathBuf,
    core: Arc<Core>,
    app: Router,
    group: String,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
impl Fixture {
    fn new(key: &str) -> Self {
        let root = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("memory-graph-api-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        let mut config = exm_core::config::ExmConfig::load(&root);
        config.use_mock = true;
        config.data_dir = root.join("data");
        config.workspace_root = root.join("workspace");
        config.memory_md_path = config.workspace_root.join("MEMORY.md");
        config.agents_dir = root.join("registry");
        config.memory_enabled = true;
        config.security.auth_key = key.into();
        config.mcp_servers.clear();
        config.nexus.links.clear();
        config.nexus.devices.clear();
        let core = Arc::new(Core::with_config(config).unwrap());
        let group = core.active_group();
        Self {
            root,
            app: crate::build_router(core.clone()),
            core,
            group,
        }
    }
    async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<String>,
        key: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json");
        if let Some(key) = key {
            request = request.header("x-auth-key", key);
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
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
    fn path(&self, suffix: &str) -> String {
        format!("/api/memory/graph{suffix}target={}", self.group)
    }
    fn seed_graph(&self) {
        let mut draft =
            MemoryDraft::new(MemoryKind::Fact, "项目数据库", "项目A使用数据库B").group(&self.group);
        draft.scope = "global".into();
        let entry = self.core.memory.remember(&draft).unwrap();
        struct SourceOwner;
        impl GraphExtractionAuthority for SourceOwner {
            fn check_current_source(&self, source: &SourceDocument) -> anyhow::Result<()> {
                source.validate()
            }
        }
        let context = GraphAgentContext::new(Some(self.group.clone()), None, None, None).unwrap();
        let prepared = self
            .core
            .memory
            .graph_prepare_extraction(&entry.id, 1, &context, &SourceOwner)
            .unwrap();
        let prepared = self
            .core
            .memory
            .graph_claim_extraction(prepared, "fixture/summary", &SourceOwner, 9)
            .unwrap();
        let locator =
            json!({"field":"body","startByte":0,"endByte":entry.body.len(),"quote":entry.body});
        let proposal = json!({"sourceId":entry.id,"sourceVersion":1,"entities":[
            {"localId":"p","kind":"project","label":"项目A","identity":null,"evidence":[locator.clone()]},
            {"localId":"d","kind":"software","label":"数据库B","identity":null,"evidence":[locator.clone()]}
        ],"assertions":[{"localId":"use","subject":"p","predicate":"使用","object":{"kind":"entity","localId":"d"},
            "validTime":null,"inferred":false,"confidence":0.8,"evidence":[locator]}]});
        self.core
            .memory
            .graph_apply_extraction(
                prepared,
                &serde_json::to_vec(&proposal).unwrap(),
                GraphExtractionUsage {
                    model: "fixture/summary".into(),
                    input_tokens: Some(20),
                    output_tokens: Some(10),
                },
                &SourceOwner,
                10,
            )
            .unwrap();
    }
}

#[tokio::test]
async fn 只读_get需要显式管理凭据且零迁移零模型调用() {
    let fixture = Fixture::new("graph-fixture-key");
    let path = fixture.path("?");
    assert_eq!(
        fixture.request("GET", &path, None, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, value) = fixture
        .request("GET", &path, None, Some("graph-fixture-key"))
        .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    assert_eq!(value["state"], "source_only");
    assert!(!fixture.core.config().data_dir.join("memory_graph").exists());
    for extra in [
        "&project=other",
        "&session=other",
        "&maxHops=5",
        "&maxNodes=257",
        "&maxTextBytes=100000",
        "&seed=x",
    ] {
        assert_eq!(
            fixture
                .request(
                    "GET",
                    &format!("{path}{extra}"),
                    None,
                    Some("graph-fixture-key")
                )
                .await
                .0,
            StatusCode::BAD_REQUEST,
            "{extra}"
        );
    }
    let unconfigured = Fixture::new("");
    assert_eq!(
        unconfigured
            .request("GET", &unconfigured.path("?"), None, None)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn 图纠错精确绑定对象和版本且失败不报告保存成功或重放() {
    let fixture = Fixture::new("graph-fixture-key");
    fixture.seed_graph();
    let query = format!("{}&q={}", fixture.path("?"), "%E9%A1%B9%E7%9B%AEA");
    let (status, value) = fixture
        .request("GET", &query, None, Some("graph-fixture-key"))
        .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    let revision = value["graph"]["revision"].as_u64().unwrap();
    let assertion = &value["graph"]["neighborhood"]["assertions"][0];
    let body = json!({"expectedRevision":revision,"command":{"action":"set_status","target":{
        "id":assertion["id"],"expectedRevision":assertion["revision"]},"status":"forgotten"}})
    .to_string();
    let path = fixture.path("/edits?");
    let (status, receipt) = fixture
        .request("POST", &path, Some(body.clone()), Some("graph-fixture-key"))
        .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["committed"], true);
    assert_eq!(receipt["target"], fixture.group);
    assert_eq!(receipt["receipt"]["revision"], revision + 1);
    let (status, conflict) = fixture
        .request("POST", &path, Some(body), Some("graph-fixture-key"))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(conflict["code"], "revision_conflict");
    assert_eq!(conflict["replayAllowed"], false);
    let (_, current) = fixture
        .request("GET", &query, None, Some("graph-fixture-key"))
        .await;
    assert!(current["graph"]["neighborhood"]["assertions"]
        .as_array()
        .unwrap()
        .is_empty());
    let (_, history) = fixture
        .request(
            "GET",
            &format!("{query}&includeInactive=true"),
            None,
            Some("graph-fixture-key"),
        )
        .await;
    assert_eq!(
        history["graph"]["neighborhood"]["assertions"][0]["status"],
        "forgotten"
    );
}

#[tokio::test]
async fn 管理写入拒绝缺目标范围注入未知字段重复字段和无界正文() {
    let fixture = Fixture::new("graph-fixture-key");
    fixture.seed_graph();
    for (path, body) in [
        ("/api/memory/graph/edits".into(), json!({"expectedRevision":1,"command":{"action":"undo","changeId":"not-target"}}).to_string()),
        (format!("{}&workspace=other",fixture.path("/edits?")), "{}".into()),
        (fixture.path("/edits?"), "{\"expectedRevision\":1,\"expectedRevision\":2,\"command\":{\"action\":\"undo\",\"changeId\":\"x\"}}".into()),
        (fixture.path("/edits?"), "{\"expectedRevision\":1,\"command\":{\"action\":\"undo\",\"changeId\":\"x\",\"grant\":true}}".into()),
    ] {
        let (status,value) = fixture.request("POST", &path, Some(body), Some("graph-fixture-key")).await;
        assert_eq!(status,StatusCode::BAD_REQUEST,"{path}: {value}"); assert_ne!(value["committed"],true);
    }
    assert_eq!(
        fixture
            .request(
                "POST",
                &fixture.path("/edits?"),
                Some("x".repeat(256 * 1024 + 1)),
                Some("graph-fixture-key")
            )
            .await
            .0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
}

#[tokio::test]
async fn 必需管理审计失败不变更图且导出不给部分正文() {
    let fixture = Fixture::new("graph-fixture-key");
    fixture.seed_graph();
    let query = format!("{}&q={}", fixture.path("?"), "%E9%A1%B9%E7%9B%AEA");
    let (_, before) = fixture
        .request("GET", &query, None, Some("graph-fixture-key"))
        .await;
    let record = &before["graph"]["neighborhood"]["entities"][0];
    let revision = before["graph"]["revision"].as_u64().unwrap();
    let audit = fixture.core.config().data_dir.join("dispatch_audit");
    let saved_audit = fixture.root.join("saved-audit");
    if audit.exists() {
        std::fs::rename(&audit, &saved_audit).unwrap();
    }
    std::fs::write(&audit, b"fixture: unavailable required audit").unwrap();
    let edit = json!({"expectedRevision":revision,"command":{"action":"revise_entity","target":{
        "id":record["id"],"expectedRevision":record["revision"]},"label":"不得出现","aliases":[]}})
    .to_string();
    let (status, value) = fixture
        .request(
            "POST",
            &fixture.path("/edits?"),
            Some(edit),
            Some("graph-fixture-key"),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{value}");
    assert_ne!(value["committed"], true);
    let (status, blocked) = fixture
        .request("GET", &query, None, Some("graph-fixture-key"))
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(blocked.get("graph").is_none());
    let (status, value) = fixture
        .request(
            "GET",
            &fixture.path("/export?"),
            None,
            Some("graph-fixture-key"),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(value.get("payload").is_none());
    std::fs::remove_file(&audit).unwrap();
    if saved_audit.exists() {
        std::fs::rename(saved_audit, &audit).unwrap();
    }
    let (_, after) = fixture
        .request("GET", &query, None, Some("graph-fixture-key"))
        .await;
    assert_eq!(after, before);
}

#[tokio::test]
async fn 图状态与原版本详情均冻结管理对象且只读不启动抽取() {
    let fixture = Fixture::new("graph-fixture-key");
    fixture.seed_graph();
    let (status, counts) = fixture
        .request(
            "GET",
            &fixture.path("/status?"),
            None,
            Some("graph-fixture-key"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{counts}");
    assert_eq!(
        counts["counts"],
        json!({"pending":0,"running":0,"complete":1,"failed":0})
    );
    assert_eq!(counts["extractionTriggered"], false);
    assert_eq!(counts["migrationTriggered"], false);
    let (_, graph) = fixture
        .request(
            "GET",
            &format!("{}&q={}", fixture.path("?"), "%E9%A1%B9%E7%9B%AEA"),
            None,
            Some("graph-fixture-key"),
        )
        .await;
    let id = graph["graph"]["neighborhood"]["sources"][0]["id"]
        .as_str()
        .unwrap();
    let revision = graph["graph"]["revision"].clone();
    fixture
        .core
        .memory
        .update(id, None, Some("已更正的新版本材料"), None, None)
        .unwrap()
        .unwrap();
    let path = format!(
        "/api/memory/graph/source/{id}?target={}&version=1",
        fixture.group
    );
    let (status, original) = fixture
        .request("GET", &path, None, Some("graph-fixture-key"))
        .await;
    assert_eq!(status, StatusCode::OK, "{original}");
    assert_eq!(original["source"]["body"], "项目A使用数据库B");
    assert_eq!(original["source"]["sourceVersion"], 1);
    assert_eq!(original["source"]["currentVersion"], 2);
    let expected_fields: std::collections::BTreeSet<_> = [
        "sourceId",
        "sourceVersion",
        "currentVersion",
        "forgotten",
        "title",
        "body",
        "kind",
    ]
    .into_iter()
    .collect();
    let actual_fields = original["source"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        actual_fields, expected_fields,
        "内部来源指纹或冻结私域不能新增到公开详情字段"
    );
    let (_, missing) = fixture
        .request(
            "GET",
            &path.replace("version=1", "version=999"),
            None,
            Some("graph-fixture-key"),
        )
        .await;
    assert_eq!(missing["code"], "not_found");
    assert!(missing.get("source").is_none());
    assert!(
        !missing.to_string().contains("项目A使用数据库B")
            && !missing.to_string().contains("已更正的新版本材料")
    );
    let (_, counts) = fixture
        .request(
            "GET",
            &fixture.path("/status?"),
            None,
            Some("graph-fixture-key"),
        )
        .await;
    assert_eq!(
        counts["counts"]["complete"], 0,
        "旧图来源不冒充当前版本的完成进度"
    );
    let (_, current) = fixture
        .request("GET", &fixture.path("?"), None, Some("graph-fixture-key"))
        .await;
    assert_eq!(
        current["graph"]["revision"], revision,
        "读取状态/原文不登记或重发抽取"
    );
    for bad in [
        format!("{path}&project=other"),
        format!(
            "/api/memory/graph/source/{id}?target={}&version=0",
            fixture.group
        ),
        "/api/memory/graph/status".into(),
    ] {
        assert!(
            fixture
                .request("GET", &bad, None, Some("graph-fixture-key"))
                .await
                .0
                .is_client_error(),
            "{bad}"
        );
    }
    assert_eq!(
        fixture
            .request(
                "GET",
                &path.replace("version=1", "version=999"),
                None,
                Some("graph-fixture-key")
            )
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn 迁移_http只操作本地登记的隔离副本且拒绝路径登记过期实例与版本重放() {
    let mut fixture = Fixture::new("graph-fixture-key");
    let path = fixture.path("/migration?");
    assert_eq!(
        fixture
            .request("GET", &path, None, Some("graph-fixture-key"))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let root = fixture.root.join("isolated-copy");
    let memory = exm_core::memory::MemoryStore::open(&root).unwrap();
    for index in 0..2 {
        let mut draft = MemoryDraft::new(MemoryKind::Fact, format!("批准{index}"), "独立材料")
            .group(&fixture.group);
        draft.scope = "global".into();
        memory.remember(&draft).unwrap();
    }
    let copy = Arc::new(GraphMigrationCopy::open(&fixture.core.config().data_dir, &root).unwrap());
    fixture.app = fixture.app.clone().layer(axum::Extension(copy.clone()));
    let (status, before) = fixture
        .request("GET", &path, None, Some("graph-fixture-key"))
        .await;
    assert_eq!(status, StatusCode::OK, "{before}");
    assert_eq!(before["migrationTriggered"], false);
    assert_eq!(before["workspace"]["revision"], 0);
    assert!(!root.join("memory_graph/head.json").exists());
    let body = json!({"copyId":copy.id(),"confirm":true,"command":{"action":"accept","expectedRevision":0,
        "fingerprint":before["workspace"]["preflight"]["fingerprint"],"batchSize":1,"resume":false}});
    let mut invalid = body.clone();
    invalid["copyId"] = "copy-obsolete".into();
    assert_eq!(
        fixture
            .request(
                "POST",
                &path,
                Some(invalid.to_string()),
                Some("graph-fixture-key")
            )
            .await
            .0,
        StatusCode::CONFLICT
    );
    let mut invalid = body.clone();
    invalid["isolatedCopy"] = fixture.core.config().data_dir.display().to_string().into();
    assert_eq!(
        fixture
            .request(
                "POST",
                &path,
                Some(invalid.to_string()),
                Some("graph-fixture-key")
            )
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let (status, accepted) = fixture
        .request(
            "POST",
            &path,
            Some(body.to_string()),
            Some("graph-fixture-key"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    assert_eq!(accepted["workspace"]["revision"], 1);
    assert_eq!(accepted["extractionTriggered"], false);
    assert_eq!(
        fixture
            .request(
                "POST",
                &path,
                Some(body.to_string()),
                Some("graph-fixture-key")
            )
            .await
            .0,
        StatusCode::CONFLICT
    );
    let pause = json!({"copyId":copy.id(),"confirm":true,"command":{"action":"pause","expectedRevision":1}});
    let (status, paused) = fixture
        .request(
            "POST",
            &path,
            Some(pause.to_string()),
            Some("graph-fixture-key"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    assert_eq!(paused["workspace"]["checkpoint"]["state"], "paused");
    assert!(
        !fixture.core.config().data_dir.join("memory_graph").exists(),
        "登记副本与HTTP操作都不写生产图"
    );
}
