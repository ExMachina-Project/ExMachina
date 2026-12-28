//! B3后端管理投影的隔离HTTP回归，仅编写未运行；不启动后端或模型。
use super::*;
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use exm_core::{
    exec_backend::{
        JobEndReason, JobEvidence, JobOperation, JobSnapshot, JobState, EXEC_BACKEND_SCHEMA_VERSION,
    },
    types::{LearningSourceScope, Session},
};
use sha2::{Digest, Sha256};
use std::path::{Path as FsPath, PathBuf};
use tower::ServiceExt;

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let root = PathBuf::from("/tmp/opencode")
            .join(format!("backend-scope-http-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("project-a")).unwrap();
        std::fs::create_dir_all(root.join("project-b")).unwrap();
        Self(root)
    }
    fn project(&self, name: &str) -> String {
        self.0
            .join(name)
            .canonicalize()
            .unwrap()
            .display()
            .to_string()
    }
    fn ledger(&self) -> PathBuf {
        self.0.join("data/execution_backend/jobs.json")
    }
    fn source_files(&self) -> (Vec<u8>, Vec<u8>) {
        let directory = self.0.join("data/session_source");
        (
            std::fs::read(directory.join("registry.json")).unwrap(),
            std::fs::read(directory.join("marker.json")).unwrap(),
        )
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_core(temp: &Temp) -> Arc<Core> {
    let mut config = exm_core::config::ExmConfig::load(&temp.0);
    config.use_mock = true;
    config.memory_enabled = false;
    config.mcp_servers.clear();
    config.nexus.links.clear();
    config.nexus.devices.clear();
    config.llm_profiles.clear();
    config.active_profile.clear();
    config.llm.api_key.clear();
    config.llm.api_keys.clear();
    config.llm.base_url.clear();
    config.data_dir = temp.0.join("data");
    config.agents_dir = temp.0.join("registry");
    config.workspace_root = temp.0.join("project-a");
    config.memory_md_path = temp.0.join("project-a/MEMORY.md");
    config.security.auth_key = "backend-isolated-key".into();
    Arc::new(Core::with_config(config).unwrap())
}

fn fixture_digest(value: &impl serde::Serialize) -> String {
    format!("{:x}", Sha256::digest(serde_json::to_vec(value).unwrap()))
}

fn fixture_canonical(value: Value) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>()
                .into_iter()
                .map(|(key, value)| (key, fixture_canonical(value)))
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.into_iter().map(fixture_canonical).collect()),
        value => value,
    }
}

fn fixture_generation_digest(value: Value) -> String {
    fixture_digest(&fixture_canonical(value))
}

// 以下证明拼装仅限隔离fixture首次准入：只读Store写入口已经完成的registry/marker，
// 不写/补source_generation，也不供handler、查询或恢复旧历史使用；不扩大私有API可见性。
fn fixture_source_scope(registry: &Value, session: &Session) -> LearningSourceScope {
    let record = registry["sessions"]
        .get(session.id.as_str())
        .expect("首次准入必须已有宿主来源记录");
    let identity = fixture_generation_digest(json!([
        session.id,
        session.created_at,
        session.group_id,
        session.group_type,
        session.group_snapshot,
        session.workspace,
        session.memory_partition,
        session.parent_session,
        session.parent_upto,
        session.collaboration_id,
        session.archived_at
    ]));
    assert_eq!(
        record["binding"], identity,
        "只接受完整当前来源，不能拿当前字段给旧代际补签"
    );
    let revision = record["revision"].as_u64().unwrap();
    assert!(revision > 0 && revision <= registry["revision"].as_u64().unwrap());
    assert!(!uuid::Uuid::parse_str(record["nonce"].as_str().unwrap())
        .unwrap()
        .is_nil());
    let generation = fixture_generation_digest(json!([
        1,
        registry["root"],
        session.id,
        revision,
        record["nonce"],
        record["binding"]
    ]));
    assert!(session.archived_at.is_none());
    let workspace = session
        .workspace
        .as_deref()
        .map(exm_core::workspace::pinned)
        .transpose()
        .unwrap();
    // freeze_source的domain使用普通JSON摘要；仅generation文档使用上面的canonical摘要。
    let domain = fixture_digest(&json!([
        session.group_id,
        session.group_type,
        session.group_snapshot,
        workspace,
        session.memory_partition,
        session.parent_session,
        session.parent_upto,
        session.collaboration_id
    ]));
    LearningSourceScope {
        version: 1,
        source_session: session.id.clone(),
        source_created_at: session.created_at.clone(),
        source_generation: Some(generation),
        domain,
        session_only: session.workspace.is_none()
            || session.parent_session.is_some()
            || session.collaboration_id.is_some(),
        agent: None,
    }
}

fn fixture_admission_binding(temp: &Temp, snapshot: &JobSnapshot, sessions: &[&Session]) -> String {
    let directory = temp.0.join("data/session_source");
    let registry: Value =
        serde_json::from_slice(&std::fs::read(directory.join("registry.json")).unwrap()).unwrap();
    let marker: Value =
        serde_json::from_slice(&std::fs::read(directory.join("marker.json")).unwrap()).unwrap();
    assert_eq!(registry["version"], 1);
    assert_eq!(marker["version"], 1);
    assert_eq!(marker["pending"], false);
    assert!(!uuid::Uuid::parse_str(registry["root"].as_str().unwrap())
        .unwrap()
        .is_nil());
    assert_eq!(marker["root"], registry["root"]);
    assert_eq!(marker["revision"], registry["revision"]);
    assert_eq!(
        marker["registry"],
        fixture_generation_digest(registry.clone())
    );
    // 使用真实LearningSourceScope的序列化字段顺序，包含Some(source_generation)。
    let scopes = sessions
        .iter()
        .map(|session| fixture_source_scope(&registry, session))
        .collect::<Vec<_>>();
    let source = fixture_digest(&scopes);
    let evidence = &snapshot.evidence;
    fixture_digest(&(
        source,
        &evidence.backend_id,
        &evidence.root_execution_id,
        &evidence.execution_id,
        &evidence.evidence_session_id,
        &evidence.parent_execution_id,
        &evidence.session_id,
        &evidence.project_id,
        &evidence.project_root,
    ))
}

struct Fixture {
    temp: Temp,
    core: Arc<Core>,
    original: Session,
    evidence: Session,
    app: Router,
}
impl Fixture {
    fn new(bound: bool, bad_root: bool) -> Self {
        let temp = Temp::new();
        let core = open_core(&temp);
        let mut original = core
            .store
            .create_session_in("backend scope", "default", Some(temp.project("project-a")))
            .unwrap();
        original.group_snapshot = Some(
            serde_json::from_value(
                json!({"id":"default","name":"Original group","createdAt":"2026-01-01T00:00:00Z"}),
            )
            .unwrap(),
        );
        core.store.insert_session(&original).unwrap();
        let evidence = core
            .store
            .create_child_session(&original.id, "private backend evidence")
            .unwrap();
        // 仅首次准入的隔离替身行，随后重开；证明来自已完成的Store代际，不在查询时合成。
        let snapshot = JobSnapshot {
            schema_version: EXEC_BACKEND_SCHEMA_VERSION,
            job_id: "fixture-backend-job".into(),
            operation_id: "fixture-operation".into(),
            state: JobState::Succeeded,
            operation: JobOperation::Write,
            started_at_ms: 10,
            deadline_ms: 100,
            attempts: 1,
            reaped: true,
            cancel_requested: false,
            end_reason: Some(JobEndReason::Completed),
            summary: "A-ONLY-BACKEND-SUMMARY".into(),
            error: None,
            recoverable_action: None,
            evidence: JobEvidence {
                backend_id: "container".into(),
                root_execution_id: "original-root".into(),
                execution_id: if bad_root {
                    "unrelated-child"
                } else {
                    "original-root"
                }
                .into(),
                evidence_session_id: evidence.id.clone(),
                parent_execution_id: None,
                session_id: original.id.clone(),
                project_id: Some("project-a".into()),
                project_root: original.workspace.clone(),
                artifacts: vec![format!("{}/missing-result.txt", temp.project("project-a"))],
                logs: vec!["A-ONLY-BACKEND-LOG".into()],
            },
        };
        let mut row = json!({"snapshot":&snapshot,"fingerprint":"a".repeat(64)});
        if bound {
            row["sourceBinding"] = json!(fixture_admission_binding(
                &temp,
                &snapshot,
                &[&original, &evidence]
            ));
        }
        drop(core);
        std::fs::write(
            temp.ledger(),
            serde_json::to_vec(
                &json!({"version":1,"admissionClosed":false,"jobs":{"fixture-backend-job":row}}),
            )
            .unwrap(),
        )
        .unwrap();
        let core = open_core(&temp);
        let app = crate::build_router(core.clone());
        Self {
            temp,
            core,
            original,
            evidence,
            app,
        }
    }
    async fn request(&self, auth: bool, project: Option<&str>) -> (StatusCode, Value) {
        request(&self.app, &self.original.id, auth, project).await
    }
}

async fn request(
    app: &Router,
    session: &str,
    auth: bool,
    project: Option<&str>,
) -> (StatusCode, Value) {
    let mut request = Request::builder().uri(format!("/api/sessions/{session}/backend-jobs"));
    if auth {
        request = request.header("x-auth-key", "backend-isolated-key");
    }
    if let Some(project) = project {
        request = request.header("X-Exm-Workspace", project);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

fn assert_no_history(body: &Value) {
    let encoded = body.to_string();
    for marker in [
        "A-ONLY-BACKEND-SUMMARY",
        "A-ONLY-BACKEND-LOG",
        "missing-result.txt",
        "fixture-backend-job",
        "sourceBinding",
        "sourceGeneration",
    ] {
        assert!(!encoded.contains(marker), "拒绝响应不泄漏{marker}");
    }
    assert!(body.get("jobs").is_none(), "拒绝不能降格为成功空清单");
}

#[tokio::test]
async fn 同来源重开后metadata变化仍可查询_请求不取得材料读取执行或重放权() {
    let f = Fixture::new(true, false);
    let before = std::fs::read(f.temp.ledger()).unwrap();
    let source_before = f.temp.source_files();
    for source in [&f.original, &f.evidence] {
        let mut metadata = source.clone();
        metadata.title = "same-source renamed".into();
        metadata.updated_at = "2026-03-01T00:00:00Z".into();
        metadata.ledger.task.goal = "same-source metadata goal".into();
        metadata.rolling_summary = Some("same-source summary".into());
        metadata.summary_upto = Some(2);
        metadata.pinned = true;
        f.core.store.insert_session(&metadata).unwrap();
    }
    assert_eq!(
        f.temp.source_files(),
        source_before,
        "同域metadata不能轮换generation"
    );
    let (status, body) = f.request(true, f.original.workspace.as_deref()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["replayed"], false);
    assert_eq!(body["jobs"].as_array().unwrap().len(), 1);
    assert_eq!(body["jobs"][0]["attempts"], 1);
    assert_eq!(body["jobs"][0]["evidence"]["logs"][0], "A-ONLY-BACKEND-LOG");
    assert!(!body.to_string().contains("sourceBinding"));
    assert!(!body.to_string().contains("sourceGeneration"));
    assert!(!FsPath::new(
        body["jobs"][0]["evidence"]["artifacts"][0]
            .as_str()
            .unwrap()
    )
    .exists());
    assert!(f.core.store.list_events(&f.original.id).unwrap().is_empty());
    assert_eq!(f.core.store.usage_total(&f.original.id), (0, 0, 0));
    assert_eq!(std::fs::read(f.temp.ledger()).unwrap(), before);
    assert_eq!(
        f.temp.source_files(),
        source_before,
        "查询不签发或更新来源证明"
    );
}

#[tokio::test]
async fn 管理身份项目头与原项目冲突均不交付日志_同_id改绑_b不能接管_a() {
    let f = Fixture::new(true, false);
    let a = f.temp.project("project-a");
    let b = f.temp.project("project-b");
    for (auth, project) in [
        (false, Some(a.as_str())),
        (true, None),
        (true, Some(b.as_str())),
    ] {
        let (status, body) = f.request(auth, project).await;
        assert_ne!(status, StatusCode::OK);
        assert_no_history(&body);
    }
    let before = std::fs::read(f.temp.ledger()).unwrap();
    let mut current = f.original.clone();
    current.workspace = Some(b.clone());
    f.core.store.insert_session(&current).unwrap();
    let (status, body) = f.request(true, Some(&b)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_no_history(&body);
    let (status, body) = f.request(true, Some(&a)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_no_history(&body);
    assert!(
        f.core.execution_backend_jobs(&current.id).is_err(),
        "裸ID CLI兼容入口同样不能接管A"
    );
    assert_eq!(std::fs::read(f.temp.ledger()).unwrap(), before);
}

#[tokio::test]
async fn 新版原来源或证据来源创建身份组快照私域归档和根关系变化都不可读() {
    for target in ["origin", "evidence"] {
        for field in [
            "created",
            "snapshot",
            "partition",
            "archived",
            "collaboration",
            "parent",
            "fork",
        ] {
            let f = Fixture::new(true, false);
            let before = std::fs::read(f.temp.ledger()).unwrap();
            let mut changed = if target == "origin" {
                f.original.clone()
            } else {
                f.evidence.clone()
            };
            match field {
                "created" => changed.created_at = "2001-01-01T00:00:00Z".into(),
                "snapshot" => {
                    changed.group_snapshot.as_mut().unwrap().model =
                        Some("different-frozen-model".into())
                }
                "partition" => changed.memory_partition = Some("different-private-domain".into()),
                "archived" => changed.archived_at = Some("2026-02-01T00:00:00Z".into()),
                "collaboration" => changed.collaboration_id = Some("different-room".into()),
                "parent" => changed.parent_session = Some("another-root".into()),
                "fork" => changed.parent_upto = Some(2),
                _ => unreachable!(),
            }
            f.core.store.insert_session(&changed).unwrap();
            let (status, body) = f.request(true, f.original.workspace.as_deref()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{target}/{field}");
            assert_no_history(&body);
            assert_eq!(std::fs::read(f.temp.ledger()).unwrap(), before);
        }
    }
}

#[tokio::test]
async fn 创建身份组快照分区_a到_b到_a未查询_新版同值会话也不复活旧历史() {
    for target in ["origin", "evidence"] {
        for field in ["created", "snapshot", "partition"] {
            let f = Fixture::new(true, false);
            let before = std::fs::read(f.temp.ledger()).unwrap();
            let restored = if target == "origin" {
                &f.original
            } else {
                &f.evidence
            };
            let mut other = restored.clone();
            match field {
                "created" => other.created_at = "2001-01-01T00:00:00Z".into(),
                "snapshot" => {
                    other.group_snapshot.as_mut().unwrap().model =
                        Some("different-frozen-model".into())
                }
                "partition" => other.memory_partition = Some("different-private-domain".into()),
                _ => unreachable!(),
            }
            f.core.store.insert_session(&other).unwrap();
            f.core.store.insert_session(restored).unwrap();
            // B期间没有HTTP/Core查询或读取generation；不能依赖读面曾观察B才撤回旧任务。
            let current = f.core.store.get_session(&f.original.id).unwrap().unwrap();
            let current_evidence = f.core.store.get_session(&f.evidence.id).unwrap().unwrap();
            assert_eq!(
                serde_json::to_value(&current).unwrap(),
                serde_json::to_value(&f.original).unwrap()
            );
            assert_eq!(
                serde_json::to_value(&current_evidence).unwrap(),
                serde_json::to_value(&f.evidence).unwrap()
            );
            let source_before_query = f.temp.source_files();
            let (status, body) = f.request(true, current.workspace.as_deref()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{target}/{field}");
            assert_no_history(&body);
            let project = current.workspace.as_deref().unwrap();
            assert!(f
                .core
                .execution_backend_jobs_in(&f.original, project)
                .is_err());
            assert!(f.core.execution_backend_jobs_in(&current, project).is_err());
            assert!(f.core.execution_backend_jobs(&current.id).is_err());
            assert_eq!(
                f.temp.source_files(),
                source_before_query,
                "请求不得按当前同值来源补签旧任务"
            );
            assert_eq!(
                std::fs::read(f.temp.ledger()).unwrap(),
                before,
                "旧行及证明原样保留，不降为成功空清单"
            );
        }
    }
}

#[tokio::test]
async fn 退役来源或缺失完整冻结证明不变空成功_不回写旧证据() {
    for origin in [true, false] {
        let f = Fixture::new(true, false);
        let before = std::fs::read(f.temp.ledger()).unwrap();
        // 仅隔离夹具注入已退役标记，管理读取不能因同名会话仍存在而绕过。
        exm_core::fsdb::FsDb::open(f.core.store.root())
            .unwrap()
            .put(
                "session_media_retired",
                if origin {
                    &f.original.id
                } else {
                    &f.evidence.id
                },
                &true,
            )
            .unwrap();
        let (status, body) = f.request(true, f.original.workspace.as_deref()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_no_history(&body);
        assert_eq!(std::fs::read(f.temp.ledger()).unwrap(), before);
    }
    let f = Fixture::new(false, false);
    let before = std::fs::read(f.temp.ledger()).unwrap();
    let (status, body) = f.request(true, f.original.workspace.as_deref()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_no_history(&body);
    assert_eq!(std::fs::read(f.temp.ledger()).unwrap(), before);
    let f = Fixture::new(true, true);
    let (status, body) = f.request(true, f.original.workspace.as_deref()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_no_history(&body);
}

#[tokio::test]
async fn 合法_a历史耐久重开_项目_a到_b到_a之间未查询也拒绝恢复旧任务() {
    let Fixture {
        temp,
        core,
        original,
        evidence: _,
        app,
    } = Fixture::new(true, false);
    let a = temp.project("project-a");
    let b = temp.project("project-b");
    let before = std::fs::read(temp.ledger()).unwrap();
    let mut current = original.clone();
    current.workspace = Some(b.clone());
    core.store.insert_session(&current).unwrap();
    drop(app);
    drop(core);
    let core = open_core(&temp);
    let app = crate::build_router(core.clone());
    // 重开B期间也不查询；恢复A后由handler读取新版Session，不得接管原冻结行。
    core.store.insert_session(&original).unwrap();
    let restored = core.store.get_session(&original.id).unwrap().unwrap();
    let source_before_query = temp.source_files();
    let (status, body) = request(&app, &original.id, true, Some(&a)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_no_history(&body);
    assert!(core.execution_backend_jobs_in(&original, &a).is_err());
    assert!(core.execution_backend_jobs_in(&restored, &a).is_err());
    assert_eq!(temp.source_files(), source_before_query);
    assert_eq!(std::fs::read(temp.ledger()).unwrap(), before);
    drop(app);
    drop(core);
    let core = open_core(&temp);
    let app = crate::build_router(core);
    let (status, body) = request(&app, &original.id, true, Some(&a)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_no_history(&body);
    assert_eq!(std::fs::read(temp.ledger()).unwrap(), before);
    let raw: Value = serde_json::from_slice(&before).unwrap();
    assert_eq!(raw["jobs"].as_object().unwrap().len(), 1);
    assert_eq!(
        raw["jobs"]["fixture-backend-job"]["snapshot"]["summary"],
        "A-ONLY-BACKEND-SUMMARY"
    );
}

#[tokio::test]
async fn 原耐久账本不可核验返回服务错误而非空成功_坏文件原样保留() {
    let Fixture {
        temp,
        core,
        original,
        evidence: _,
        app,
    } = Fixture::new(true, false);
    drop(app);
    drop(core);
    // 只向隔离夹具注入损坏原文件；读取不修复、不截断或替换它。
    std::fs::write(temp.ledger(), b"{incomplete-durable-evidence").unwrap();
    let before = std::fs::read(temp.ledger()).unwrap();
    let core = open_core(&temp);
    let app = crate::build_router(core.clone());
    let (status, body) = request(&app, &original.id, true, original.workspace.as_deref()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_no_history(&body);
    assert_eq!(body["code"], "internal");
    assert_eq!(body["retryAutomatically"], false);
    assert_eq!(std::fs::read(temp.ledger()).unwrap(), before);
    assert!(core.execution_backend_jobs(&original.id).is_err());
}

#[tokio::test]
async fn 冻结执行与项目身份不能只改成另一组格式有效的_id冒充原owner() {
    for field in ["root", "parent", "project-id"] {
        let Fixture {
            temp,
            core,
            original,
            evidence: _,
            app,
        } = Fixture::new(true, false);
        drop(app);
        drop(core);
        let mut raw: Value =
            serde_json::from_slice(&std::fs::read(temp.ledger()).unwrap()).unwrap();
        let evidence = &mut raw["jobs"]["fixture-backend-job"]["snapshot"]["evidence"];
        match field {
            "root" => {
                evidence["rootExecutionId"] = json!("different-root");
                evidence["executionId"] = json!("different-root");
            }
            "parent" => {
                evidence["executionId"] = json!("different-child");
                evidence["parentExecutionId"] = json!("original-root");
            }
            "project-id" => evidence["projectId"] = json!("different-project"),
            _ => unreachable!(),
        }
        // JSON与ID关系仍合法，但不再匹配首次准入时的交叉摘要；不得改签。
        std::fs::write(temp.ledger(), serde_json::to_vec(&raw).unwrap()).unwrap();
        let before = std::fs::read(temp.ledger()).unwrap();
        let core = open_core(&temp);
        let app = crate::build_router(core);
        let (status, body) = request(&app, &original.id, true, original.workspace.as_deref()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{field}");
        assert_no_history(&body);
        assert_eq!(std::fs::read(temp.ledger()).unwrap(), before);
    }
}
