//! 仅编写的隔离回归；不启动容器、远端或模型，留待统一验证阶段运行。
use super::*;
use serde_json::{json, Value};

struct Temp(std::path::PathBuf);
impl Temp {
    fn new() -> Self {
        let path =
            std::path::PathBuf::from("/tmp/opencode").join(format!("backend-ledger-{}", new_id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn starting() -> JobSnapshot {
    JobSnapshot {
        schema_version: EXEC_BACKEND_SCHEMA_VERSION,
        job_id: "job-original".into(),
        operation_id: "operation-original".into(),
        state: JobState::Starting,
        operation: JobOperation::Write,
        started_at_ms: 10,
        deadline_ms: 100,
        attempts: 1,
        reaped: false,
        cancel_requested: false,
        end_reason: None,
        summary: String::new(),
        error: None,
        recoverable_action: None,
        evidence: JobEvidence {
            backend_id: "container".into(),
            root_execution_id: "exec-original".into(),
            execution_id: "exec-original".into(),
            evidence_session_id: "evidence-original".into(),
            session_id: "session-original".into(),
            ..Default::default()
        },
    }
}

fn document(snapshot: &JobSnapshot) -> Value {
    let mut raw = json!({"version":1,"admissionClosed":false,"jobs":{}});
    raw["jobs"][snapshot.job_id.as_str()] =
        json!({"snapshot":snapshot,"fingerprint":"a".repeat(64)});
    raw
}

fn seed(root: &Path, document: &Value) -> Arc<crate::store::Store> {
    let store = Arc::new(crate::store::Store::open(root).unwrap());
    let owner = store
        .acquire_service_owner(crate::store::ServiceOwner::ExecutionBackend)
        .unwrap();
    owner
        .replace("jobs.json", document, 8 * 1024 * 1024)
        .unwrap();
    drop(owner);
    store
}

#[test]
fn 损坏快照和候选整批拒绝_不修改原账本或伪造其他会话空目录() {
    for fault in [
        "attempts-zero",
        "attempts-two",
        "terminal",
        "execution",
        "deadline",
        "log-count",
        "log-bytes",
        "artifact-owner",
        "artifact-outside",
        "candidate",
        "unknown-field",
    ] {
        let temp = Temp::new();
        let snapshot = starting();
        let mut raw = document(&snapshot);
        let row = &mut raw["jobs"][&snapshot.job_id];
        match fault {
            "attempts-zero" => row["snapshot"]["attempts"] = json!(0),
            "attempts-two" => row["snapshot"]["attempts"] = json!(2),
            "terminal" => {
                row["snapshot"]["state"] = json!("succeeded");
                row["snapshot"]["reaped"] = json!(true);
            }
            "execution" => {
                row["snapshot"]["evidence"]["evidenceSessionId"] =
                    json!(snapshot.evidence.execution_id)
            }
            "deadline" => row["snapshot"]["deadlineMs"] = json!(9),
            "log-count" => {
                row["snapshot"]["evidence"]["logs"] = json!(vec!["tiny"; MAX_JOB_LOGS + 1])
            }
            "log-bytes" => {
                row["snapshot"]["evidence"]["logs"] = json!(["x".repeat(MAX_JOB_LOG_BYTES + 1)])
            }
            "artifact-owner" => {
                row["snapshot"]["evidence"]["artifacts"] = json!(["/isolated/project/result.txt"])
            }
            "artifact-outside" => {
                row["snapshot"]["evidence"]["projectRoot"] = json!("/isolated/project");
                row["snapshot"]["evidence"]["artifacts"] =
                    json!(["/isolated/project/../other/result.txt"]);
            }
            "candidate" => {
                row["publicationCandidate"] = row["snapshot"].clone();
                row["publicationCandidate"]["state"] = json!("succeeded");
            }
            _ => row["snapshot"]["evidence"]["unexpectedBinding"] = json!("must-not-be-ignored"),
        }
        let store = seed(&temp.0, &raw);
        let path = temp.0.join("execution_backend/jobs.json");
        let before = std::fs::read(&path).unwrap();
        let ledger = BackendJobLedger::open(store);
        assert!(ledger.snapshots("session-original").is_err(), "{fault}");
        assert!(
            ledger.snapshots("another-session").is_err(),
            "{fault}: 不可读不等于空目录"
        );
        assert!(
            ledger.admit(&starting(), &"b".repeat(64)).is_err(),
            "{fault}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "{fault}: 不自动修复或丢弃证据"
        );
    }
}

#[test]
fn 写入与重开共用边界_多行中文日志和长执行身份不误拒且不重放() {
    let temp = Temp::new();
    let store = Arc::new(crate::store::Store::open(&temp.0).unwrap());
    let ledger = Arc::new(BackendJobLedger::open(store.clone()));
    let mut snapshot = starting();
    snapshot.evidence.root_execution_id = "r".repeat(256);
    snapshot.evidence.execution_id = "e".repeat(256);
    snapshot.evidence.evidence_session_id = "v".repeat(256);
    snapshot.summary = "界".repeat(1000);
    assert!(ledger.admit(&snapshot, &"a".repeat(64)).unwrap().is_none());
    let mut complete = snapshot.clone();
    complete.state = JobState::Succeeded;
    complete.reaped = true;
    complete.end_reason = Some(JobEndReason::Completed);
    merge_evidence(
        &mut complete,
        vec![],
        (0..300)
            .map(|index| format!("第{index}行\n第二行"))
            .collect(),
    );
    assert_eq!(complete.evidence.logs.len(), MAX_JOB_LOGS);
    assert!(complete.evidence.logs[0].contains('\n'));
    let mut view = ledger.publication_view(&snapshot.job_id).unwrap();
    ledger.publish(&complete).unwrap();
    view.confirm(&complete).unwrap();
    drop(view);
    drop(ledger);
    let reopened = BackendJobLedger::open(store);
    assert_eq!(
        reopened.snapshot(&snapshot.job_id).unwrap().unwrap(),
        complete
    );
    assert_eq!(
        reopened.admit(&snapshot, &"a".repeat(64)).unwrap().unwrap(),
        complete
    );
}

#[test]
fn 非法准入不覆盖旧作业_坏候选不写成功且发布guard保留未知() {
    let temp = Temp::new();
    let store = Arc::new(crate::store::Store::open(&temp.0).unwrap());
    let ledger = Arc::new(BackendJobLedger::open(store));
    let snapshot = starting();
    ledger.admit(&snapshot, &"a".repeat(64)).unwrap();
    let mut other = snapshot.clone();
    other.operation_id = "another-operation".into();
    assert!(ledger
        .admit(&other, &"b".repeat(64))
        .unwrap_err()
        .starts_with("idempotency_conflict:"));
    let mut invalid = snapshot.clone();
    invalid.job_id = "other-job".into();
    invalid.attempts = 2;
    assert!(ledger
        .admit(&invalid, &"b".repeat(64))
        .unwrap_err()
        .starts_with("invalid_request:"));
    assert_eq!(
        ledger.snapshot(&snapshot.job_id).unwrap().unwrap(),
        snapshot
    );
    let view = ledger.publication_view(&snapshot.job_id).unwrap();
    invalid = snapshot.clone();
    invalid.state = JobState::Succeeded;
    assert!(ledger.publish(&invalid).is_err());
    drop(view);
    let shown = ledger.snapshot(&snapshot.job_id).unwrap().unwrap();
    assert_eq!(shown.state, JobState::Unknown);
    assert_eq!(shown.end_reason, Some(JobEndReason::PersistenceUnconfirmed));
    assert_eq!(shown.evidence, snapshot.evidence);
}

#[test]
fn 日志按真实_utf8字节截断_重复项不消耗预算() {
    let mut snapshot = starting();
    snapshot.evidence.logs.push("原日志".into());
    let remaining = MAX_JOB_LOG_BYTES - snapshot.evidence.logs[0].len();
    merge_evidence(
        &mut snapshot,
        vec![],
        vec!["原日志".into(), "字".repeat(MAX_JOB_LOG_BYTES), "x".into()],
    );
    assert_eq!(
        snapshot.evidence.logs[1].len(),
        remaining / "字".len() * "字".len()
    );
    assert_eq!(
        snapshot
            .evidence
            .logs
            .iter()
            .map(String::len)
            .sum::<usize>(),
        MAX_JOB_LOG_BYTES
    );
    assert!(BackendJobLedger::valid_snapshot(&snapshot));
}
