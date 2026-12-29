//! B3只读管理隔离回归：仅编写，未运行；不启动执行器、容器、远端或模型。
use super::*;
use crate::types::{GroupMeta, Session};
use serde_json::{json, Value};
use std::path::PathBuf;

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let root = PathBuf::from("/tmp/opencode").join(format!("backend-management-{}", new_id()));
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
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_core(temp: &Temp) -> Arc<crate::Core> {
    let mut config = crate::config::ExmConfig::load(&temp.0);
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
    Arc::new(crate::Core::with_config(config).unwrap())
}

fn sources(core: &crate::Core, project: &str) -> (Session, Session) {
    let mut original = core
        .store
        .create_session_in("original", "fixture", Some(project.into()))
        .unwrap();
    let group: GroupMeta = serde_json::from_value(
        json!({"id":"fixture","name":"Original group","createdAt":"2026-01-01T00:00:00Z"}),
    )
    .unwrap();
    original.group_snapshot = Some(group);
    core.store.insert_session(&original).unwrap();
    let evidence = core
        .store
        .create_child_session(&original.id, "private evidence")
        .unwrap();
    (original, evidence)
}

fn binding(core: &crate::Core, original: &Session, evidence: &Session) -> String {
    // 与生产首次准入共用含耐久generation的LearningSourceScope摘要，不复制字段tuple。
    ledger::BackendJobLedger::source_digest(&core.store, &[original.clone(), evidence.clone()])
        .unwrap()
}

fn starting(original: &Session, evidence: &Session, suffix: &str) -> JobSnapshot {
    JobSnapshot {
        schema_version: EXEC_BACKEND_SCHEMA_VERSION,
        job_id: format!("job-{suffix}"),
        operation_id: format!("operation-{suffix}"),
        state: JobState::Starting,
        operation: JobOperation::Write,
        started_at_ms: 10,
        deadline_ms: 100,
        cancel_requested: false,
        attempts: 1,
        reaped: false,
        end_reason: None,
        summary: "PROJECT-A-PRIVATE-SUMMARY".into(),
        error: None,
        recoverable_action: None,
        evidence: JobEvidence {
            backend_id: "container".into(),
            root_execution_id: format!("root-{suffix}"),
            execution_id: format!("root-{suffix}"),
            evidence_session_id: evidence.id.clone(),
            parent_execution_id: None,
            session_id: original.id.clone(),
            project_id: Some("original-project".into()),
            project_root: original.workspace.clone(),
            artifacts: vec![],
            logs: vec![],
        },
    }
}

fn admit(core: &crate::Core, original: &Session, evidence: &Session, suffix: &str) -> JobSnapshot {
    let initial = starting(original, evidence, suffix);
    core.execution_backend_ledger
        .admit_bound(
            &initial,
            &"a".repeat(64),
            &binding(core, original, evidence),
        )
        .unwrap();
    let mut complete = initial.clone();
    complete.state = JobState::Succeeded;
    complete.reaped = true;
    complete.end_reason = Some(JobEndReason::Completed);
    complete.evidence.logs = vec!["PROJECT-A-PRIVATE-LOG\nsecond line".into()];
    complete.evidence.artifacts = vec![format!(
        "{}/removed/old-result.txt",
        original.workspace.as_deref().unwrap()
    )];
    let mut view = core
        .execution_backend_ledger
        .publication_view(&initial.job_id)
        .unwrap();
    core.execution_backend_ledger.publish(&complete).unwrap();
    view.confirm(&complete).unwrap();
    complete
}

fn assert_source_error(result: anyhow::Result<Vec<JobSnapshot>>) {
    assert!(matches!(
        result.unwrap_err().downcast_ref::<BackendJobsReadError>(),
        Some(BackendJobsReadError::SourceUnavailable)
    ));
}

#[test]
fn 同来源metadata变化仍可列历史_不暴露私有proof也不获取文件执行或重放权限() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let project = temp.project("project-a");
    let (original, evidence) = sources(&core, &project);
    let expected = admit(&core, &original, &evidence, "same-source");
    let before = std::fs::read(temp.ledger()).unwrap();
    let frozen = binding(&core, &original, &evidence);
    for source in [&original, &evidence] {
        let mut metadata = source.clone();
        metadata.title = "same-source renamed".into();
        metadata.ledger.task.goal = "same-source metadata goal".into();
        metadata.updated_at = "2026-03-01T00:00:00Z".into();
        metadata.rolling_summary = Some("same-source summary".into());
        metadata.summary_upto = Some(2);
        metadata.pinned = true;
        core.store.insert_session(&metadata).unwrap();
    }
    let current = core.store.get_session(&original.id).unwrap().unwrap();
    let current_evidence = core.store.get_session(&evidence.id).unwrap().unwrap();
    assert_eq!(
        binding(&core, &current, &current_evidence),
        frozen,
        "同域metadata不轮换来源代际"
    );
    assert!(
        !Path::new(&expected.evidence.artifacts[0]).exists(),
        "历史引用不要求文件仍存在"
    );
    assert_eq!(
        core.execution_backend_jobs_in(&original, &project).unwrap(),
        vec![expected.clone()]
    );
    assert_eq!(
        core.execution_backend_jobs_in(&current, &project).unwrap(),
        vec![expected.clone()]
    );
    assert_eq!(
        core.execution_backend_jobs(&original.id).unwrap(),
        vec![expected]
    );
    let public = serde_json::to_value(core.execution_backend_jobs(&original.id).unwrap()).unwrap();
    assert!(!public.to_string().contains("sourceBinding"));
    assert!(!public.to_string().contains("sourceGeneration"));
    assert!(!crate::round_trace::is_running(&original.id));
    assert!(crate::round_trace::execution_id(&original.id).is_none());
    assert!(core.store.list_events(&original.id).unwrap().is_empty());
    assert_eq!(core.store.usage_total(&original.id), (0, 0, 0));
    assert_eq!(
        std::fs::read(temp.ledger()).unwrap(),
        before,
        "查询不能写账本或修复来源"
    );
}

#[test]
fn 原项目_a的同_id会话改绑_b_新快照和兼容裸_id入口均不泄旧日志() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let a = temp.project("project-a");
    let b = temp.project("project-b");
    let (original, evidence) = sources(&core, &a);
    admit(&core, &original, &evidence, "project-rebind");
    let before = std::fs::read(temp.ledger()).unwrap();
    let mut current = original.clone();
    current.workspace = Some(b.clone());
    core.store.insert_session(&current).unwrap();
    assert_source_error(core.execution_backend_jobs_in(&original, &a));
    assert_source_error(core.execution_backend_jobs_in(&current, &b));
    assert_source_error(core.execution_backend_jobs(&current.id));
    assert_source_error(core.execution_backend_jobs_in(&current, &a));
    assert_eq!(std::fs::read(temp.ledger()).unwrap(), before);
}

fn change(session: &mut Session, field: &str, project_b: &str) {
    match field {
        "created" => session.created_at = "2001-01-01T00:00:00Z".into(),
        "snapshot" => {
            session.group_snapshot.as_mut().unwrap().description =
                "new frozen group generation".into()
        }
        "partition" => session.memory_partition = Some("different-private-partition".into()),
        "project" => session.workspace = Some(project_b.into()),
        "archived" => session.archived_at = Some("2026-02-01T00:00:00Z".into()),
        "collaboration" => session.collaboration_id = Some("different-room".into()),
        "parent" => session.parent_session = Some("different-root-session".into()),
        "fork" => session.parent_upto = Some(1),
        "group" => session.group_id = "different-group".into(),
        _ => panic!("unknown isolated fault"),
    }
}

#[test]
fn 完整原来源及证据来源重绑_拿到新版会话也不能沿用旧摘要() {
    for target in ["origin", "evidence"] {
        for field in [
            "created",
            "snapshot",
            "partition",
            "project",
            "archived",
            "collaboration",
            "parent",
            "fork",
            "group",
        ] {
            let temp = Temp::new();
            let core = open_core(&temp);
            let project = temp.project("project-a");
            let (original, evidence) = sources(&core, &project);
            admit(&core, &original, &evidence, "full-binding");
            let before = std::fs::read(temp.ledger()).unwrap();
            let mut changed = if target == "origin" {
                original.clone()
            } else {
                evidence.clone()
            };
            // 原会话parent_upto单独存在也必须被完整冻结摘要识别，不能因ID/项目相同放行。
            change(&mut changed, field, &temp.project("project-b"));
            core.store.insert_session(&changed).unwrap();
            assert_source_error(core.execution_backend_jobs_in(&original, &project));
            let current = core.store.get_session(&original.id).unwrap().unwrap();
            assert_source_error(core.execution_backend_jobs_in(&current, &project));
            assert_source_error(core.execution_backend_jobs(&original.id));
            assert_eq!(
                std::fs::read(temp.ledger()).unwrap(),
                before,
                "{target}/{field}"
            );
        }
    }
}

#[test]
fn 创建身份组快照分区_a到_b到_a未查询_原对象与新版同值快照均不能复活旧任务() {
    for target in ["origin", "evidence"] {
        for field in ["created", "snapshot", "partition"] {
            let temp = Temp::new();
            let core = open_core(&temp);
            let project = temp.project("project-a");
            let (original, evidence) = sources(&core, &project);
            admit(&core, &original, &evidence, "unobserved-aba");
            let before = std::fs::read(temp.ledger()).unwrap();
            let frozen = binding(&core, &original, &evidence);
            let restored = if target == "origin" {
                &original
            } else {
                &evidence
            };
            let mut other = restored.clone();
            change(&mut other, field, &temp.project("project-b"));
            core.store.insert_session(&other).unwrap();
            core.store.insert_session(restored).unwrap();
            // 两次写入之间没有backend查询、freeze或generation读取；只由Store写入口换代。
            let current = core.store.get_session(&original.id).unwrap().unwrap();
            let current_evidence = core.store.get_session(&evidence.id).unwrap().unwrap();
            assert_eq!(
                serde_json::to_value(&current).unwrap(),
                serde_json::to_value(&original).unwrap()
            );
            assert_eq!(
                serde_json::to_value(&current_evidence).unwrap(),
                serde_json::to_value(&evidence).unwrap()
            );
            assert_ne!(
                binding(&core, &current, &current_evidence),
                frozen,
                "{target}/{field}: 同值不是同代际"
            );
            assert_source_error(core.execution_backend_jobs_in(&original, &project));
            assert_source_error(core.execution_backend_jobs_in(&current, &project));
            assert_source_error(core.execution_backend_jobs(&current.id));
            assert_eq!(
                std::fs::read(temp.ledger()).unwrap(),
                before,
                "旧行及冻结证明不能被恢复/查询改写"
            );
        }
    }
}

#[test]
fn 已退役原来源或证据来源不能由恢复同_id会话重新取得管理权() {
    for origin in [true, false] {
        let temp = Temp::new();
        let core = open_core(&temp);
        let project = temp.project("project-a");
        let (original, evidence) = sources(&core, &project);
        admit(&core, &original, &evidence, "retired");
        let before = std::fs::read(temp.ledger()).unwrap();
        let db = crate::fsdb::FsDb::open(core.store.root()).unwrap();
        let (retired, active) = if origin {
            (&original, &evidence)
        } else {
            (&evidence, &original)
        };
        crate::media_delivery::sources::retire(&db, &retired.id).unwrap();
        assert!(core.store.insert_session(retired).is_err());
        db.put("sessions", &retired.id, retired).unwrap();
        core.store.insert_session(active).unwrap();
        assert_source_error(core.execution_backend_jobs(&original.id));
        assert_eq!(std::fs::read(temp.ledger()).unwrap(), before);
    }
}

#[test]
fn 交付前完整复核两类来源_空查询和原项目目录改向也不能漏旧投影() {
    for target in ["origin", "evidence", "empty"] {
        let temp = Temp::new();
        let core = open_core(&temp);
        let project = temp.project("project-a");
        let (original, evidence) = sources(&core, &project);
        if target != "empty" {
            admit(&core, &original, &evidence, "delivery");
        }
        let before = std::fs::read(temp.ledger()).unwrap();
        let result = core
            .execution_backend_ledger
            .snapshots_in_then(&original, &project, || {
                let mut changed = if target == "evidence" {
                    evidence.clone()
                } else {
                    original.clone()
                };
                changed.group_snapshot.as_mut().unwrap().model = Some("new-default".into());
                core.store.insert_session(&changed).unwrap();
            });
        assert!(
            matches!(result, Err(BackendJobsReadError::SourceUnavailable)),
            "{target}"
        );
        assert_eq!(std::fs::read(temp.ledger()).unwrap(), before);
    }
    let temp = Temp::new();
    let core = open_core(&temp);
    let project = temp.project("project-a");
    let (original, evidence) = sources(&core, &project);
    admit(&core, &original, &evidence, "project-delivery");
    let result = core
        .execution_backend_ledger
        .snapshots_in_then(&original, &project, || {
            std::fs::rename(temp.0.join("project-a"), temp.0.join("original-project-a")).unwrap();
            std::os::unix::fs::symlink(temp.0.join("project-b"), temp.0.join("project-a")).unwrap();
        });
    assert!(matches!(
        result,
        Err(BackendJobsReadError::SourceUnavailable)
    ));
}

#[test]
fn 空清单与原行交付都绑定入口同一次代际_末尾不能重新签同值新身份() {
    for target in ["origin", "evidence", "empty"] {
        let temp = Temp::new();
        let core = open_core(&temp);
        let project = temp.project("project-a");
        let (original, evidence) = sources(&core, &project);
        if target != "empty" {
            admit(&core, &original, &evidence, "delivery-unobserved-aba");
        }
        let before = std::fs::read(temp.ledger()).unwrap();
        let result = core
            .execution_backend_ledger
            .snapshots_in_then(&original, &project, || {
                let source = if target == "evidence" {
                    &evidence
                } else {
                    &original
                };
                let mut changed = source.clone();
                changed.memory_partition = Some("intermediate-private-domain".into());
                core.store.insert_session(&changed).unwrap();
                core.store.insert_session(source).unwrap();
            });
        assert!(
            matches!(result, Err(BackendJobsReadError::SourceUnavailable)),
            "{target}: 未观察ABA也不能交付旧结果"
        );
        assert_eq!(std::fs::read(temp.ledger()).unwrap(), before);
        if target == "empty" {
            assert!(
                core.execution_backend_jobs_in(
                    &core.store.get_session(&original.id).unwrap().unwrap(),
                    &project
                )
                .unwrap()
                .is_empty(),
                "合法新查询可以重新冻结空清单；只拒绝旧交付，不永久关闭正常来源"
            );
        } else {
            assert_source_error(core.execution_backend_jobs(&original.id));
        }
    }
}

#[tokio::test]
async fn 请求本地项目与显式项目冲突不能被裸会话兼容入口绕过() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let a = temp.project("project-a");
    let b = temp.project("project-b");
    let (original, evidence) = sources(&core, &a);
    admit(&core, &original, &evidence, "request-project");
    crate::workspace::scope(Some(PathBuf::from(b)), async {
        assert_source_error(core.execution_backend_jobs_in(&original, &a));
        assert_source_error(core.execution_backend_jobs(&original.id));
    })
    .await;
}

#[test]
fn 旧行无完整冻结来源不补签_坏根父执行关系不成为只读证明() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let project = temp.project("project-a");
    let (original, evidence) = sources(&core, &project);
    let initial = starting(&original, &evidence, "legacy");
    core.execution_backend_ledger
        .admit(&initial, &"a".repeat(64))
        .unwrap();
    let before = std::fs::read(temp.ledger()).unwrap();
    assert!(matches!(
        core.execution_backend_jobs(&original.id)
            .unwrap_err()
            .downcast_ref::<BackendJobsReadError>(),
        Some(BackendJobsReadError::SourceUnverified)
    ));
    assert!(core
        .execution_backend_ledger
        .admit_bound(
            &initial,
            &"a".repeat(64),
            &binding(&core, &original, &evidence)
        )
        .unwrap_err()
        .starts_with("backend_source_unverified:"));
    assert_eq!(std::fs::read(temp.ledger()).unwrap(), before);
    for parent in [None, Some("wrong-parent".into())] {
        let mut invalid = starting(&original, &evidence, "invalid-root");
        invalid.evidence.execution_id = "different-child".into();
        invalid.evidence.parent_execution_id = parent;
        assert!(core
            .execution_backend_ledger
            .admit_bound(
                &invalid,
                &"b".repeat(64),
                &binding(&core, &original, &evidence)
            )
            .is_err());
    }
}

#[test]
fn 重开保留合法旧证据_项目_a到_b到_a未查询恢复仍拒绝原任务() {
    let temp = Temp::new();
    let core = open_core(&temp);
    let a = temp.project("project-a");
    let b = temp.project("project-b");
    let (original, evidence) = sources(&core, &a);
    let expected = admit(&core, &original, &evidence, "reopen");
    drop(core);
    let reopened = open_core(&temp);
    assert_eq!(
        reopened.execution_backend_jobs(&original.id).unwrap(),
        vec![expected.clone()]
    );
    let before = std::fs::read(temp.ledger()).unwrap();
    let mut changed = original.clone();
    changed.workspace = Some(b);
    reopened.store.insert_session(&changed).unwrap();
    reopened.store.insert_session(&original).unwrap();
    // B期间没有查询；恢复A的同值新快照也必须拒绝，不能等读面观察B才失效。
    let current = reopened.store.get_session(&original.id).unwrap().unwrap();
    assert_source_error(reopened.execution_backend_jobs_in(&original, &a));
    assert_source_error(reopened.execution_backend_jobs_in(&current, &a));
    assert_source_error(reopened.execution_backend_jobs(&original.id));
    assert_eq!(std::fs::read(temp.ledger()).unwrap(), before);
    drop(reopened);
    let reopened = open_core(&temp);
    assert_source_error(reopened.execution_backend_jobs(&original.id));
    assert_eq!(std::fs::read(temp.ledger()).unwrap(), before);
    let raw: Value = serde_json::from_slice(&before).unwrap();
    assert_eq!(raw["jobs"].as_object().unwrap().len(), 1);
    assert_eq!(
        raw["jobs"][expected.job_id.as_str()]["snapshot"],
        serde_json::to_value(&expected).unwrap()
    );
}

#[test]
fn 独立新来源pending重开保留unknown_只读不恢复执行重放或清除原行() {
    // 与旧任务ABA夹具分根；失效旧行不能被删除或改成空成功来让pending查询通过。
    let temp = Temp::new();
    let core = open_core(&temp);
    let project = temp.project("project-a");
    let (original, evidence) = sources(&core, &project);
    let pending = starting(&original, &evidence, "pending");
    core.execution_backend_ledger
        .admit_bound(
            &pending,
            &"b".repeat(64),
            &binding(&core, &original, &evidence),
        )
        .unwrap();
    let before = std::fs::read(temp.ledger()).unwrap();
    drop(core);
    let reopened = open_core(&temp);
    let jobs = reopened.execution_backend_jobs(&original.id).unwrap();
    assert_eq!(jobs.len(), 1);
    let shown = &jobs[0];
    assert_eq!(shown.job_id, pending.job_id);
    assert_eq!(shown.state, JobState::Unknown);
    assert_eq!(shown.attempts, 1);
    assert_eq!(shown.end_reason, Some(JobEndReason::PersistenceUnconfirmed));
    assert_eq!(shown.evidence, pending.evidence);
    assert!(!shown.reaped);
    assert_eq!(
        reopened
            .execution_backend_jobs_in(&original, &project)
            .unwrap(),
        jobs
    );
    let next = starting(&original, &evidence, "not-replayed");
    assert!(reopened
        .execution_backend_ledger
        .admit_bound(
            &next,
            &"c".repeat(64),
            &binding(&reopened, &original, &evidence)
        )
        .unwrap_err()
        .starts_with("backend_commit_unconfirmed:"));
    assert!(!crate::round_trace::is_running(&original.id));
    assert!(crate::round_trace::execution_id(&original.id).is_none());
    assert_eq!(
        std::fs::read(temp.ledger()).unwrap(),
        before,
        "不回写、删行或把未知证据伪装成空目录"
    );
    let raw: Value = serde_json::from_slice(&std::fs::read(temp.ledger()).unwrap()).unwrap();
    assert_eq!(raw["jobs"].as_object().unwrap().len(), 1);
    assert_eq!(
        raw["jobs"][pending.job_id.as_str()]["snapshot"],
        serde_json::to_value(&pending).unwrap()
    );
}
