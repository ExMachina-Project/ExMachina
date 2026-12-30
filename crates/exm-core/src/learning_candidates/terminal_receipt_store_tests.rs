// 仅编写，未运行。真实持久化API + 合成JobOutcome；不调用任何runner或启动进程。
use super::*;
use crate::execution_actions::{ActionEffect, ActionState, ToolActionRecord};
use std::os::unix::process::ExitStatusExt;

struct Fixture {
    directory: PathBuf,
    gateway: ToolGateway,
    workspace: PathBuf,
    session: String,
    action: ToolActionRecord,
    call: crate::round_trace::ToolCallRecord,
}

impl Fixture {
    fn new() -> Self {
        let directory = PathBuf::from("/tmp/opencode")
            .join(format!("terminal-receipt-store-{}", crate::types::new_id()));
        let workspace = directory.join("project");
        std::fs::create_dir_all(&workspace).unwrap();
        let store = Arc::new(Store::open(directory.join("data")).unwrap());
        let session = store
            .create_session_in("proof", "exmachina", Some(workspace.display().to_string()))
            .unwrap()
            .id;
        crate::round_trace::begin(&session);
        let action = ToolActionRecord {
            id: format!("action-{}", crate::types::new_id()),
            session_id: session.clone(),
            evidence_session_id: session.clone(),
            execution_id: crate::round_trace::execution_id(&session).unwrap(),
            node: None,
            call_id: "exact-launch-call".into(),
            tool: "terminal".into(),
            effect: ActionEffect::MayWrite,
            state: ActionState::Started,
            started_at: crate::types::now_iso(),
            finished_at: None,
            receipt_recorded_at: None,
            result_ok: None,
            requires_verification: false,
            verification_action: None,
        };
        store.insert_tool_action(&action).unwrap();
        let registry =
            Arc::new(crate::registry::LocalRegistry::new(directory.join("entities")).unwrap());
        let (events, _) = tokio::sync::broadcast::channel(8);
        let gateway = ToolGateway::new(
            &workspace,
            store,
            registry,
            events,
            crate::config::SecurityConfig::default(),
        );
        let call = crate::round_trace::ToolCallRecord {
            call_id: action.call_id.clone(),
            agent_id: "orchestrator".into(),
            tool: "terminal".into(),
            args: serde_json::json!({"command":"cargo test -p fixture", "background":false}),
            ok: true,
            duration_ms: 1,
            summary: "not an outcome".into(),
        };
        Self {
            directory,
            gateway,
            workspace,
            session,
            action,
            call,
        }
    }
    async fn begin(&self) -> ForegroundTerminalEvidence {
        self.gateway
            .with_terminal_request_evidence(
                &self.session,
                &self.call.call_id,
                &self.call.args,
                async {
                    self.gateway.begin_foreground_terminal_evidence(
                        &self.session,
                        &self.workspace,
                        "cargo test -p fixture",
                        10,
                    )
                },
            )
            .await
            .unwrap()
            .expect("原宿主调用可签发前台凭据")
    }
    fn record(&self, id: &str) -> BoundTerminalJob {
        crate::fsdb::FsDb::open(self.gateway.store.root())
            .unwrap()
            .get_bounded("terminal_jobs", id, 128 * 1024)
            .unwrap()
            .unwrap()
    }
    fn return_action(&self) {
        let mut action = self.action.clone();
        action.state = ActionState::Returned;
        action.finished_at = Some(crate::types::now_iso());
        action.receipt_recorded_at = action.finished_at.clone();
        action.result_ok = Some(true);
        self.gateway.store.update_tool_action(&action).unwrap();
    }
    fn confirmed(&self, store: &Store) -> bool {
        ToolGateway::confirmed_terminal_test_receipt(
            store,
            &self.session,
            &self.workspace,
            &self.call,
        )
        .unwrap_or(false)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        crate::round_trace::end(&self.session);
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn outcome(code: i32, cleanup_error: Option<&str>) -> super::super::managed_process::JobOutcome {
    super::super::managed_process::JobOutcome {
        end: JobEnd::Exited(std::process::ExitStatus::from_raw(code << 8)),
        cleanup_error: cleanup_error.map(str::to_string),
    }
}

#[tokio::test]
async fn 原前台凭据耐久保留精确job_活动凭据不误恢复_退出与原动作回执均须确认() {
    let fixture = Fixture::new();
    let proof = fixture.begin().await;
    let id = proof.record.id.clone();
    let original = fixture.record(&id).binding.unwrap();
    assert_eq!(original.job_id, id);
    assert_eq!(original.invocation.call_id, fixture.call.call_id);
    recover_records(&fixture.gateway.store).unwrap();
    assert_eq!(fixture.record(&id).record.status, "running");
    assert!(!fixture.confirmed(&fixture.gateway.store));
    proof.finish(&outcome(0, None)).unwrap();
    assert!(
        !fixture.confirmed(&fixture.gateway.store),
        "命令完成仍不能代替原动作回执"
    );
    fixture.return_action();
    assert!(fixture.confirmed(&fixture.gateway.store));
    let committed = fixture.record(&id);
    assert_eq!(committed.binding.unwrap().job_id, original.job_id);
    assert!(
        !may_evict_terminal_job(&fixture.gateway.store, &id),
        "原证据不能因新任务自动清理"
    );
    let reopened = Store::open(fixture.gateway.store.root()).unwrap();
    assert!(fixture.confirmed(&reopened));
}

#[tokio::test]
async fn 原前台凭据丢弃只留中断未知而不补发完成或重跑() {
    let fixture = Fixture::new();
    let proof = fixture.begin().await;
    let id = proof.record.id.clone();
    drop(proof);
    fixture.return_action();
    let interrupted = fixture.record(&id).record;
    assert_eq!(interrupted.status, "interrupted");
    assert_eq!(interrupted.effect_state, "unknown");
    assert_eq!(interrupted.receipt_recorded_at_ms, None);
    let reopened = Store::open(fixture.gateway.store.root()).unwrap();
    assert!(!fixture.confirmed(&reopened));
    assert_eq!(reopened.list_terminal_jobs().unwrap().len(), 1);
}

#[tokio::test]
async fn 成功清理不抹掉原非零退出_清理未知也不能凭退出零通过() {
    for (code, cleanup) in [(2, None), (0, Some("cleanup unconfirmed"))] {
        let fixture = Fixture::new();
        let proof = fixture.begin().await;
        let id = proof.record.id.clone();
        proof.finish(&outcome(code, cleanup)).unwrap();
        fixture.return_action();
        assert!(!fixture.confirmed(&fixture.gateway.store));
        let mut forged = fixture.record(&id).record;
        forged.exit_code = Some(0);
        forged.error = None;
        mark_action_completed(&mut forged, "possible");
        assert!(
            put_terminal_job(&fixture.gateway.store, &forged).is_err(),
            "未知结果不能被迟到成功清除"
        );
        let reopened = Store::open(fixture.gateway.store.root()).unwrap();
        assert!(!fixture.confirmed(&reopened));
    }
}

#[tokio::test]
async fn 旧job没有启动绑定时当前恰有scope也不能补签() {
    let fixture = Fixture::new();
    let proof = fixture.begin().await;
    let mut legacy = proof.record.clone();
    legacy.id = format!("fg-{}", crate::types::new_id());
    fixture.gateway.store.put_terminal_job(&legacy).unwrap();
    fixture
        .gateway
        .with_terminal_request_evidence(
            &fixture.session,
            &fixture.call.call_id,
            &fixture.call.args,
            async { put_terminal_job(&fixture.gateway.store, &legacy) },
        )
        .await
        .unwrap();
    assert!(fixture.record(&legacy.id).binding.is_none());
    drop(proof);
    assert!(fixture.record(&legacy.id).binding.is_none());
}

#[tokio::test]
async fn 无原启动耐久行的终态即使当前scope有效也不能补签() {
    let fixture = Fixture::new();
    let proof = fixture.begin().await;
    let mut unattested = proof.record.clone();
    unattested.id = format!("fg-{}", crate::types::new_id());
    unattested.status = "exited".into();
    unattested.exit_code = Some(0);
    unattested.finished_at_ms = Some(now_ms());
    mark_action_completed(&mut unattested, "possible");
    fixture
        .gateway
        .with_terminal_request_evidence(
            &fixture.session,
            &fixture.call.call_id,
            &fixture.call.args,
            async { put_terminal_job(&fixture.gateway.store, &unattested) },
        )
        .await
        .unwrap();
    assert!(fixture.record(&unattested.id).binding.is_none());
    drop(proof);
}

#[tokio::test]
async fn 旧command_only包装不继承外层完整request也不补签默认参数() {
    let fixture = Fixture::new();
    let proof = fixture
        .gateway
        .with_terminal_request_evidence(
            &fixture.session,
            &fixture.call.call_id,
            &fixture.call.args,
            fixture.gateway.with_terminal_execution_evidence(
                &fixture.session,
                &fixture.call.call_id,
                "cargo test -p fixture",
                async {
                    fixture.gateway.begin_foreground_terminal_evidence(
                        &fixture.session,
                        &fixture.workspace,
                        "cargo test -p fixture",
                        10,
                    )
                },
            ),
        )
        .await
        .unwrap()
        .unwrap();
    let id = proof.record.id.clone();
    proof.finish(&outcome(0, None)).unwrap();
    fixture.return_action();
    let completed = fixture.record(&id);
    assert!(completed.binding.is_some());
    assert!(completed.completion.is_some());
    assert!(
        !fixture.confirmed(&fixture.gateway.store),
        "旧包装不能借外层request摘要把无参数证明升级"
    );
}
