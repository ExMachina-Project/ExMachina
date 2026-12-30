//! 专用计划/确认 HTTP 回归；仅编写未运行，不使用模型、真实会话或生产配置。
use super::*;
use axum::body::{to_bytes, Body};
use axum::http::Request;
use exm_core::memory::graph::GraphLocation;
use exm_core::memory::{MemoryDraft, MemoryKind};
use std::path::PathBuf;
use tower::ServiceExt;

struct Fixture {
    root: PathBuf,
    core: Arc<Core>,
    app: Router,
    target: String,
    workspace: String,
    source_id: String,
}
impl Fixture {
    fn new() -> Self {
        let root =
            PathBuf::from("/tmp/opencode").join(format!("repair-api-{}", uuid::Uuid::new_v4()));
        let project = root.join("approved-project");
        std::fs::create_dir_all(&project).unwrap();
        let workspace = project.to_str().unwrap().to_owned();
        let mut config = exm_core::config::ExmConfig::load(&root);
        config.use_mock = true;
        config.data_dir = root.join("data");
        config.workspace_root = project.clone();
        config.memory_md_path = project.join("MEMORY.md");
        config.agents_dir = root.join("registry");
        config.memory_enabled = true;
        config.security.auth_key = "isolated-repair-key".into();
        config.mcp_servers.clear();
        config.nexus.links.clear();
        config.nexus.devices.clear();
        let core = Arc::new(Core::with_config(config).unwrap());
        let target = core.active_group();
        let entry = core
            .memory
            .remember(
                &MemoryDraft::new(MemoryKind::Fact, "Legacy 项目", "原始隔离材料").group(&target),
            )
            .unwrap();
        core.memory_graph_source_accepted(&entry);
        Self {
            app: crate::build_router(core.clone()),
            core,
            root,
            target,
            workspace,
            source_id: entry.id,
        }
    }
    fn route(&self, endpoint: &str) -> String {
        format!(
            "/api/memory/graph/scope-repair/{endpoint}?target={}",
            self.target
        )
    }
    fn input(&self) -> Value {
        json!({"expectedRevision":1,"targets":[{"id":self.source_id,"expectedRevision":1}]})
    }
    async fn post(
        &self,
        path: &str,
        body: String,
        workspace: Option<&str>,
        authenticated: bool,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json");
        if authenticated {
            request = request.header("x-auth-key", "isolated-repair-key");
        }
        if let Some(workspace) = workspace {
            request = request.header("x-exm-workspace", workspace);
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }
    async fn plan(&self) -> Value {
        let (status, value) = self
            .post(
                &self.route("plan"),
                self.input().to_string(),
                Some(&self.workspace),
                true,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        value
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn 计划只读且必须显式可信项目完整目标和管理凭据_响应不包含正文或授权摘要() {
    let fixture = Fixture::new();
    let directory = fixture.core.config().data_dir.clone();
    let head = std::fs::read(directory.join("memory_graph/head.json")).unwrap();
    let entry = fixture
        .core
        .memory_get_entry(&fixture.source_id)
        .unwrap()
        .unwrap();
    let plan = fixture.plan().await;
    assert_eq!(plan["committed"], false);
    assert_eq!(plan["replayAllowed"], false);
    assert_eq!(plan["target"], fixture.target);
    assert_eq!(plan["projectId"], project_key(&fixture.workspace).unwrap());
    assert_eq!(
        plan["plan"]["sourceVersions"],
        json!([{"id":fixture.source_id,"expectedVersion":1}])
    );
    assert!(!plan.to_string().contains(&entry.body));
    assert!(!plan.to_string().contains("recordDigest"));
    assert_eq!(
        std::fs::read(directory.join("memory_graph/head.json")).unwrap(),
        head
    );
    assert!(!directory.join("memory_graph_scope_repair_pending").exists());
    assert!(matches!(
        exm_core::memory::graph::GraphDomain::from_legacy(
            &fixture
                .core
                .memory_get_entry(&fixture.source_id)
                .unwrap()
                .unwrap()
        )
        .location,
        GraphLocation::LegacyUnresolved { .. }
    ));
    assert_eq!(
        fixture
            .post(
                &fixture.route("plan"),
                fixture.input().to_string(),
                None,
                true
            )
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        fixture
            .post(
                &fixture.route("plan"),
                fixture.input().to_string(),
                Some(&fixture.workspace),
                false
            )
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    for workspace in [".", "relative-project", ""] {
        assert_eq!(
            fixture
                .post(
                    &fixture.route("plan"),
                    fixture.input().to_string(),
                    Some(workspace),
                    true
                )
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    let mut injected = fixture.input();
    injected["projectId"] = "client-arbitrary-project".into();
    assert_eq!(
        fixture
            .post(
                &fixture.route("plan"),
                injected.to_string(),
                Some(&fixture.workspace),
                true
            )
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert!(fixture
        .post(
            "/api/memory/graph/scope-repair/plan",
            fixture.input().to_string(),
            Some(&fixture.workspace),
            true
        )
        .await
        .0
        .is_client_error());
    assert_eq!(
        fixture
            .post(
                &format!("{}&workspace=guess", fixture.route("plan")),
                fixture.input().to_string(),
                Some(&fixture.workspace),
                true
            )
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn 确认全部来源到header项目_项目不符或未确认拒绝_成功保原版且重放冲突() {
    let fixture = Fixture::new();
    let prepared = fixture.plan().await;
    let confirm = json!({"plan":prepared["plan"],"confirmed":true});
    let mut denied = confirm.clone();
    denied["confirmed"] = false.into();
    assert_eq!(
        fixture
            .post(
                &fixture.route("confirm"),
                denied.to_string(),
                Some(&fixture.workspace),
                true
            )
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let other = fixture.root.join("other-project");
    std::fs::create_dir_all(&other).unwrap();
    assert_eq!(
        fixture
            .post(
                &fixture.route("confirm"),
                confirm.to_string(),
                Some(other.to_str().unwrap()),
                true
            )
            .await
            .0,
        StatusCode::CONFLICT
    );
    let mut missing = confirm.clone();
    missing["plan"]["sourceVersions"] = json!([]);
    assert_eq!(
        fixture
            .post(
                &fixture.route("confirm"),
                missing.to_string(),
                Some(&fixture.workspace),
                true
            )
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let (status, committed) = fixture
        .post(
            &fixture.route("confirm"),
            confirm.to_string(),
            Some(&fixture.workspace),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{committed}");
    assert_eq!(committed["committed"], true);
    assert_eq!(committed["replayAllowed"], false);
    assert_eq!(committed["receipt"]["revision"], 2);
    assert_eq!(committed["projectId"], prepared["projectId"]);
    let current = fixture
        .core
        .memory_get_entry(&fixture.source_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        current.project_id.as_deref(),
        prepared["projectId"].as_str()
    );
    assert_eq!(current.version, 2);
    let history = fixture.core.memory_history(&fixture.source_id).unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].body, history[1].body);
    let (status, conflict) = fixture
        .post(
            &fixture.route("confirm"),
            confirm.to_string(),
            Some(&fixture.workspace),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(conflict["replayAllowed"], false);
}

#[tokio::test]
async fn 普通edit不升级repair权限_超限或坏学习来源仍拒绝() {
    let fixture = Fixture::new();
    let prepared = fixture.plan().await;
    let plan = prepared["plan"].clone();
    let edit = json!({"expectedRevision":1,"command":{"action":"resolve_legacy_project","targets":plan["targets"],
        "projectId":plan["projectId"],"sourceVersions":plan["sourceVersions"],"planFingerprint":plan["fingerprint"],"confirmed":true}});
    let (status, value) = fixture
        .post(
            &format!("/api/memory/graph/edits?target={}", fixture.target),
            edit.to_string(),
            None,
            true,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{value}");
    assert_eq!(value["code"], "scope_repair_authority_required");
    for input in [
        json!({"expectedRevision":9_007_199_254_740_991u64,"targets":fixture.input()["targets"]}),
        json!({"expectedRevision":1,"targets":[{"id":fixture.source_id,"expectedRevision":9_007_199_254_740_991u64}]}),
        json!({"expectedRevision":1,"targets":vec![json!({"id":fixture.source_id,"expectedRevision":1});257]}),
    ] {
        assert_eq!(
            fixture
                .post(
                    &fixture.route("plan"),
                    input.to_string(),
                    Some(&fixture.workspace),
                    true
                )
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    let mut draft = MemoryDraft::new(
        MemoryKind::Fact,
        "未冻结学习来源",
        "不能以项目修复补发来源身份",
    )
    .group(&fixture.target);
    draft.source_ref = Some("learning-candidate:legacy-unbound".into());
    let entry = fixture.core.memory.remember(&draft).unwrap();
    fixture.core.memory_graph_source_accepted(&entry);
    let input = json!({"expectedRevision":2,"targets":[{"id":entry.id,"expectedRevision":1}]});
    let (status, denied) = fixture
        .post(
            &fixture.route("plan"),
            input.to_string(),
            Some(&fixture.workspace),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{denied}");
    assert_eq!(denied["replayAllowed"], false);
    assert!(!fixture
        .core
        .config()
        .data_dir
        .join("memory_graph_scope_repair_pending")
        .exists());
}

#[tokio::test]
async fn 待核验屏障不会被计划确认或原reopen清除_未知分类优先于失权冲突() {
    let fixture = Fixture::new();
    let prepared = fixture.plan().await;
    let directory = fixture
        .core
        .config()
        .data_dir
        .join("memory_graph_scope_repair_pending");
    std::fs::create_dir_all(&directory).unwrap();
    let evidence = b"fixture: retain unknown evidence";
    std::fs::write(directory.join("active.json"), evidence).unwrap();
    for (path, body, project) in [
        (
            fixture.route("plan"),
            fixture.input(),
            Some(fixture.workspace.as_str()),
        ),
        (
            fixture.route("confirm"),
            json!({"plan":prepared["plan"],"confirmed":true}),
            Some(fixture.workspace.as_str()),
        ),
        (
            format!("/api/memory/graph/reopen?target={}", fixture.target),
            json!({"confirm":true}),
            None,
        ),
    ] {
        let (status, _) = fixture.post(&path, body.to_string(), project, true).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }
    assert_eq!(
        std::fs::read(directory.join("active.json")).unwrap(),
        evidence
    );
    for cause in [
        anyhow::Error::from(GraphAccessDenied),
        anyhow::Error::from(GraphConflict),
        anyhow::Error::from(GraphScopeRepairDenied),
    ] {
        let response = scope_repair_error(cause.context(GraphScopeRepairUnconfirmed));
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let value: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(value["code"], "scope_repair_unconfirmed");
        assert_eq!(value["replayAllowed"], false);
        assert!(value.get("receipt").is_none());
    }
    assert_eq!(
        scope_repair_error(GraphScopeRepairAuthorityRequired.into()).status(),
        StatusCode::FORBIDDEN
    );
}

struct ProbeOwner(std::sync::atomic::AtomicUsize);
impl GraphScopeRepairAuthority for ProbeOwner {
    fn check_target_project(
        &self,
        _: &GraphRecordTarget,
        _: &GraphRecord,
        _: &str,
    ) -> anyhow::Result<()> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    fn check_current_source(
        &self,
        _: &SourceDocument,
        _: &exm_core::memory::MemoryEntry,
    ) -> anyhow::Result<()> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn 专用owner在每次来源与目标提交检查中复核当前控制权_不是入站凭据快照() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let fixture = Fixture::new();
    let owner = ProbeOwner(AtomicUsize::new(0));
    let active = AtomicBool::new(true);
    let check = || -> anyhow::Result<()> {
        anyhow::ensure!(active.load(Ordering::SeqCst), GraphScopeRepairDenied);
        Ok(())
    };
    let guarded = CurrentRepairOwner {
        inner: &owner,
        current: &check,
    };
    let entry = fixture
        .core
        .memory_get_entry(&fixture.source_id)
        .unwrap()
        .unwrap();
    let source = SourceDocument {
        meta: exm_core::memory::graph::GraphMeta {
            id: entry.id.clone(),
            revision: 1,
            domain: exm_core::memory::graph::GraphDomain::from_legacy(&entry),
            recorded_at_ms: 1,
            status: exm_core::memory::graph::GraphStatus::Active,
            protected: false,
        },
        entry,
        extraction: exm_core::memory::graph::GraphExtractionState::Pending,
    };
    let record = GraphRecord::Source(source.clone());
    let target = GraphRecordTarget {
        id: source.meta.id.clone(),
        expected_revision: 1,
    };
    guarded
        .check_target_project(&target, &record, "approved-project")
        .unwrap();
    guarded
        .check_current_source(&source, &source.entry)
        .unwrap();
    assert_eq!(owner.0.load(Ordering::SeqCst), 2);
    active.store(false, Ordering::SeqCst);
    assert!(guarded
        .check_target_project(&target, &record, "approved-project")
        .is_err());
    assert!(guarded
        .check_current_source(&source, &source.entry)
        .is_err());
    assert_eq!(owner.0.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn 专用修复最终交付失权不带旧计划回执_真实提交事实单独保留() {
    for committed in [false, true] {
        let response = repair_delivery_unconfirmed(committed);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let value: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(value["code"], "scope_repair_delivery_unconfirmed");
        assert_eq!(value["committed"], committed);
        assert_eq!(value["commitUnconfirmed"], false);
        assert_eq!(value["deliveryUnconfirmed"], true);
        assert_eq!(value["actionMayHaveCompleted"], committed);
        assert_eq!(value["replayAllowed"], false);
        assert!(value.get("receipt").is_none() && value.get("plan").is_none());
    }
}
