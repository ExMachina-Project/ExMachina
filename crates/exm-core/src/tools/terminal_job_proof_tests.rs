//! 未运行的隔离回归：只合成outcome/注册表，不创建任何真实runner、进程或网络连接。
use super::*;
use crate::execution_actions::{ActionEffect, ActionState, ToolActionRecord};
use crate::round_trace::ToolCallRecord;
use std::os::unix::process::ExitStatusExt;

struct Fixture {
    directory: PathBuf,
    store: Arc<Store>,
    session: String,
    workspace: PathBuf,
    action: ToolActionRecord,
    invocation: crate::round_trace::TerminalExecutionBinding,
    call: ToolCallRecord,
}

impl Fixture {
    fn new(mode: &str) -> Self {
        let directory = PathBuf::from("/tmp/opencode")
            .join(format!("terminal-private-proof-{}", crate::types::new_id()));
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
            call_id: "original-call".into(),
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
        let invocation = crate::round_trace::TerminalExecutionBinding::capture(
            &store,
            &session,
            &action.call_id,
            "cargo test -p fixture",
            &session,
            &action.execution_id,
        )
        .unwrap();
        let call = ToolCallRecord {
            call_id: action.call_id.clone(),
            agent_id: "orchestrator".into(),
            tool: "terminal".into(),
            args: serde_json::json!({"command":"cargo test -p fixture", "background":mode != "fg", "interactive":mode == "pty", "timeout":10}),
            ok: true,
            duration_ms: 1,
            summary: "受理不等于完成".into(),
        };
        // 建立本进程的空根owner，不从磁盘恢复既存完成证明。
        assert!(!*evidence_coordination(&root(&store).unwrap()).lock());
        Self {
            directory,
            store,
            session,
            workspace,
            action,
            invocation,
            call,
        }
    }

    async fn admitted(&self, mode: &str) -> (TerminalJobRecord, TerminalRunnerProof) {
        let now = now_ms();
        let mut record = TerminalJobRecord {
            id: format!("{mode}-{}", crate::types::new_id()),
            session_id: self.session.clone(),
            workspace: self.workspace.display().to_string(),
            command: "cargo test -p fixture".into(),
            started_at_ms: now,
            deadline_at_ms: now + 10_000,
            finished_at_ms: None,
            status: "running".into(),
            exit_code: None,
            output_bytes: 0,
            log_bytes: 0,
            output_chunks: 0,
            output_truncated: false,
            output_end_byte: Some(0),
            output_preview: String::new(),
            error: None,
            action_phase: "prepared".into(),
            action_started_at_ms: None,
            action_finished_at_ms: None,
            effect_state: "none".into(),
            receipt_recorded_at_ms: None,
            verification_action: None,
        };
        let tag =
            crate::context_pruning::digest(&super::super::redact_json(&self.call.args)).unwrap();
        let runner = TERMINAL_REQUEST_TAG
            .scope(
                Some(tag),
                crate::round_trace::with_terminal_execution(Some(self.invocation.clone()), async {
                    put_terminal_job(&self.store, &record).unwrap();
                    mark_action_started(&mut record);
                    put_terminal_job(&self.store, &record).unwrap();
                    let coordination = evidence_coordination(&root(&self.store).unwrap());
                    let closed = coordination.lock();
                    TerminalRunnerProof::capture_locked(&self.store, &record, &closed).unwrap()
                }),
            )
            .await;
        (record, runner)
    }

    async fn foreground(&self) -> ForegroundTerminalEvidence {
        let (record, runner) = self.admitted("fg").await;
        let key = (root(&self.store).unwrap(), record.id.clone());
        foreground_jobs().lock().insert(key.clone());
        ForegroundTerminalEvidence {
            store: self.store.clone(),
            record,
            runner: Some(runner),
            finished: false,
            _registration: ForegroundRegistration(key),
        }
    }

    fn capture(&self, record: TerminalJobRecord, runner: TerminalRunnerProof) -> Capture {
        let (events, _) = tokio::sync::broadcast::channel(8);
        Capture {
            record: Arc::new(Mutex::new(record)),
            output: Arc::new(Mutex::default()),
            progress: watch::channel(()).0,
            store: self.store.clone(),
            stop: watch::channel(false).0,
            limit: 8192,
            persist: Arc::new(Mutex::new(true)),
            events,
            published_at: Mutex::new(None),
            runner: Mutex::new(Some(runner)),
        }
    }

    fn returned(&self) {
        let mut action = self.action.clone();
        action.state = ActionState::Returned;
        action.finished_at = Some(crate::types::now_iso());
        action.receipt_recorded_at = action.finished_at.clone();
        action.result_ok = Some(true);
        self.store.update_tool_action(&action).unwrap();
    }
    fn row(&self, id: &str) -> BoundTerminalJob {
        crate::fsdb::FsDb::open(self.store.root())
            .unwrap()
            .get_bounded("terminal_jobs", id, 128 * 1024)
            .unwrap()
            .unwrap()
    }
    fn raw_save(&self, id: &str, value: &serde_json::Value) {
        crate::fsdb::FsDb::open(self.store.root())
            .unwrap()
            .put_durable("terminal_jobs", id, value)
            .unwrap();
    }
    fn confirmed(&self) -> bool {
        ToolGateway::confirmed_terminal_test_receipt(
            &self.store,
            &self.session,
            &self.workspace,
            &self.call,
        )
        .unwrap_or(false)
    }
    fn assert_shared_scan_keeps(&self, stale: TerminalJobRecord) {
        let id = stale.id.clone();
        let before = serde_json::to_value(self.row(&id)).unwrap();
        let coordination = evidence_coordination(&root(&self.store).unwrap());
        let mut closed = coordination.lock();
        let mut candidates = vec![stale];
        recover_candidates_locked(&self.store, &mut candidates, &mut closed, |_| false).unwrap();
        assert_eq!(candidates[0].status, "exited");
        assert_eq!(serde_json::to_value(self.row(&id)).unwrap(), before);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        crate::round_trace::end(&self.session);
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn exited(code: i32) -> super::super::managed_process::JobOutcome {
    super::super::managed_process::JobOutcome {
        end: JobEnd::Exited(std::process::ExitStatus::from_raw(code << 8)),
        cleanup_error: None,
    }
}

#[tokio::test]
async fn 普通store伪造已受理后台成功不签发completion且不能借真实迟到outcome补签() {
    let fixture = Fixture::new("bg");
    let (running, runner) = fixture.admitted("bg").await;
    let capture = fixture.capture(running.clone(), runner);
    fixture.returned();
    let mut forged = fixture
        .store
        .get_terminal_job(&running.id)
        .unwrap()
        .unwrap();
    forged.status = "exited".into();
    forged.exit_code = Some(0);
    forged.finished_at_ms = Some(now_ms());
    mark_action_completed(&mut forged, "possible");
    fixture.store.put_terminal_job(&forged).unwrap();
    assert!(fixture.row(&running.id).binding.is_some());
    assert!(fixture.row(&running.id).completion.is_none());
    assert!(!fixture.confirmed());
    capture.finish_outcome(CapturedOutcome::Process(&exited(0)));
    assert!(!fixture.confirmed());
    assert_eq!(fixture.row(&running.id).record, forged);
}

#[tokio::test]
async fn 原fg私有凭据完成后ordinary完全一致重存保留原completion() {
    let fixture = Fixture::new("fg");
    let proof = fixture.foreground().await;
    let id = proof.record.id.clone();
    proof.finish(&exited(0)).unwrap();
    fixture.returned();
    assert!(fixture.confirmed());
    let before = serde_json::to_value(fixture.row(&id)).unwrap();
    fixture
        .store
        .put_terminal_job(&fixture.row(&id).record)
        .unwrap();
    assert_eq!(serde_json::to_value(fixture.row(&id)).unwrap(), before);
    assert!(fixture.confirmed());
    assert!(!may_evict_terminal_job(&fixture.store, &id));
    let same_root = Store::open(PathBuf::from(fixture.store.root()).join(".")).unwrap();
    same_root
        .put_terminal_job(&fixture.row(&id).record)
        .unwrap();
    assert!(ToolGateway::confirmed_terminal_test_receipt(
        &same_root,
        &fixture.session,
        &fixture.workspace,
        &fixture.call
    )
    .unwrap());
}

#[tokio::test]
async fn ordinary篡改终态时间退出码摘要即失效且改回也不复活_原completion不删除() {
    for fault in ["timestamp", "exit", "summary"] {
        let fixture = Fixture::new("fg");
        let proof = fixture.foreground().await;
        let id = proof.record.id.clone();
        proof.finish(&exited(0)).unwrap();
        fixture.returned();
        let original = fixture.row(&id);
        let mut changed = original.record.clone();
        match fault {
            "timestamp" => {
                changed.receipt_recorded_at_ms = changed.receipt_recorded_at_ms.map(|at| at + 1)
            }
            "exit" => changed.exit_code = Some(3),
            _ => changed.output_preview = "different summary".into(),
        }
        fixture.store.put_terminal_job(&changed).unwrap();
        assert!(!fixture.confirmed(), "{fault}");
        assert_eq!(
            serde_json::to_value(fixture.row(&id).completion).unwrap(),
            serde_json::to_value(&original.completion).unwrap()
        );
        fixture.store.put_terminal_job(&original.record).unwrap();
        assert!(!fixture.confirmed(), "不能改回后复活:{fault}");
        assert!(fixture.row(&id).completion_invalidated);
    }
}

#[tokio::test]
async fn completion被删除复制或request被换都不通过_原来源回执保持() {
    let fixture = Fixture::new("fg");
    let proof = fixture.foreground().await;
    let id = proof.record.id.clone();
    proof.finish(&exited(0)).unwrap();
    fixture.returned();
    let original = serde_json::to_value(fixture.row(&id)).unwrap();
    let mut missing = original.clone();
    missing
        .as_object_mut()
        .unwrap()
        .remove("learningCompletion");
    fixture.raw_save(&id, &missing);
    assert!(!fixture.confirmed());
    fixture
        .store
        .put_terminal_job(&fixture.row(&id).record)
        .unwrap();
    assert!(
        fixture.row(&id).completion.is_none(),
        "读取/ordinary写者不补签已删除的证明"
    );
    fixture.raw_save(&id, &original);
    for field in ["timeout", "command", "extra"] {
        let mut call = fixture.call.clone();
        call.args[field] = serde_json::json!("changed-request");
        assert!(!ToolGateway::confirmed_terminal_test_receipt(
            &fixture.store,
            &fixture.session,
            &fixture.workspace,
            &call
        )
        .unwrap_or(false));
    }
    let foreign = Fixture::new("fg");
    let (running, _) = foreign.admitted("fg").await;
    foreign.returned();
    let mut copied = serde_json::to_value(foreign.row(&running.id)).unwrap();
    copied["learningCompletion"] = original["learningCompletion"].clone();
    foreign.raw_save(&running.id, &copied);
    assert!(!foreign.confirmed());
    assert_eq!(serde_json::to_value(fixture.row(&id)).unwrap(), original);
}

#[tokio::test]
async fn 无completion的旧成功文档只保留历史不自动升级() {
    let fixture = Fixture::new("fg");
    let proof = fixture.foreground().await;
    let id = proof.record.id.clone();
    proof.finish(&exited(0)).unwrap();
    fixture.returned();
    let mut old = serde_json::to_value(fixture.row(&id)).unwrap();
    old.as_object_mut().unwrap().remove("learningCompletion");
    fixture.raw_save(&id, &old);
    fixture
        .store
        .put_terminal_job(&fixture.row(&id).record)
        .unwrap();
    assert!(!fixture.confirmed());
    assert_eq!(serde_json::to_value(fixture.row(&id)).unwrap(), old);
}

#[tokio::test]
async fn barrier旧running扫描后fg完成并注销注册不得覆写耐久成功() {
    let fixture = Fixture::new("fg");
    let proof = fixture.foreground().await;
    let id = proof.record.id.clone();
    // callback是精确扫描屏障，不用sleep/线程调度或真实进程制造竞态。
    recover_records_after_snapshot(&fixture.store, || {
        proof.finish(&exited(0)).unwrap();
    })
    .unwrap();
    fixture.returned();
    assert_eq!(fixture.row(&id).record.status, "exited");
    assert!(fixture.confirmed());
}

#[tokio::test]
async fn background启动扫描共用重读边界不盲写已注销runner的旧快照() {
    let fixture = Fixture::new("bg");
    let (running, runner) = fixture.admitted("bg").await;
    let stale = running.clone();
    let capture = fixture.capture(running, runner);
    capture.finish_outcome(CapturedOutcome::Process(&exited(0)));
    fixture.returned();
    assert!(fixture.confirmed());
    fixture.assert_shared_scan_keeps(stale);
    assert!(fixture.confirmed());
}

#[tokio::test]
async fn interactive启动扫描同样重读完成proof_正常wait零退出可通过而取消不可通过() {
    let fixture = Fixture::new("pty");
    let (running, runner) = fixture.admitted("pty").await;
    let stale = running.clone();
    let capture = fixture.capture(running, runner);
    capture.finish_outcome(CapturedOutcome::Interactive(InteractiveOutcome {
        end: InteractiveEnd::Exited(portable_pty::ExitStatus::with_exit_code(0)),
        cleanup_error: None,
    }));
    fixture.returned();
    assert!(fixture.confirmed());
    fixture.assert_shared_scan_keeps(stale);
    assert!(fixture.confirmed());
    let cancelled = Fixture::new("pty");
    let (running, runner) = cancelled.admitted("pty").await;
    let capture = cancelled.capture(running, runner);
    capture.finish_outcome(CapturedOutcome::Interactive(InteractiveOutcome {
        end: InteractiveEnd::Cancelled,
        cleanup_error: None,
    }));
    cancelled.returned();
    assert!(!cancelled.confirmed());
}

#[tokio::test]
async fn 迟到running普通save与迟到output均不能覆盖原完成证明() {
    let fixture = Fixture::new("bg");
    let (running, runner) = fixture.admitted("bg").await;
    let capture = fixture.capture(running.clone(), runner);
    capture.finish_outcome(CapturedOutcome::Process(&exited(0)));
    fixture.returned();
    let before = serde_json::to_value(fixture.row(&running.id)).unwrap();
    assert!(fixture.store.put_terminal_job(&running).is_err());
    capture.push(Stream::Stdout, b"late-success-text", false);
    assert_eq!(
        serde_json::to_value(fixture.row(&running.id)).unwrap(),
        before
    );
    assert!(fixture.confirmed());
}

#[tokio::test]
async fn 无注册且仍running的恢复只记中断未知不签发完成证明() {
    let fixture = Fixture::new("bg");
    let (mut running, _) = fixture.admitted("bg").await;
    recover_interrupted(&fixture.store, &mut running).unwrap();
    fixture.returned();
    assert_eq!(running.status, "interrupted");
    assert_eq!(running.effect_state, "unknown");
    assert!(fixture.row(&running.id).completion.is_none());
    assert!(!fixture.confirmed());
}

#[tokio::test]
async fn closed_evidence_allows_interruption_view_without_rewriting_original() {
    let fixture = Fixture::new("bg");
    let (running, runner) = fixture.admitted("bg").await;
    let capture = fixture.capture(running.clone(), runner);
    capture.push(Stream::Stdout, b"retained before restart", false);
    drop(capture);
    let before = serde_json::to_value(fixture.row(&running.id)).unwrap();
    let data_root = root(&fixture.store).unwrap();
    // 使用新进程初始化时的同一判断，保留原账本和已落盘日志。
    assert!(evidence_needs_reconciliation(&data_root));
    let coordination = evidence_coordination(&data_root);
    *coordination.lock() = true;

    assert!(recover_records(&fixture.store).is_err());
    let mut view = running.clone();
    recover_interrupted(&fixture.store, &mut view).unwrap();
    assert_eq!(view.status, "interrupted");
    assert_eq!(view.effect_state, "unknown");
    assert!(view.verification_action.is_some());
    assert!(view.finished_at_ms.is_none());
    assert!(view.action_finished_at_ms.is_none());
    assert!(view.exit_code.is_none() && view.receipt_recorded_at_ms.is_none());
    let log = OutputLog::read(&fixture.store, &running.id).unwrap();
    log.validate(&view).unwrap();
    assert!(log.tail_text(100).contains("retained before restart"));
    assert_eq!(
        serde_json::to_value(fixture.row(&running.id)).unwrap(),
        before
    );
    assert!(*coordination.lock());
    assert!(!fixture.confirmed());
}

#[tokio::test]
async fn 共同费用根与真实member动作执行轴不同仍精确验证_不能把node改签预算run() {
    let mut fixture = Fixture::new("bg");
    let root_execution = fixture.invocation.root_execution_id.clone();
    let node = crate::execution_actions::NodeActionBinding {
        session_id: fixture.session.clone(),
        execution_id: format!("member-{}", crate::types::new_id()),
        graph_id: "original-graph".into(),
        node_id: "original-node".into(),
    };
    let (mut action, record, runner) = crate::execution_actions::CURRENT_NODE
        .scope(node.clone(), async {
            let action = crate::execution_actions::ActionGuard::begin_rooted(
                fixture.store.clone(),
                &fixture.session,
                "member-call",
                "terminal",
                ActionEffect::MayWrite,
                Some((fixture.session.clone(), node.execution_id.clone())),
            )
            .unwrap();
            fixture.invocation = crate::round_trace::TerminalExecutionBinding::capture(
                &fixture.store,
                &fixture.session,
                "member-call",
                "cargo test -p fixture",
                &fixture.session,
                &root_execution,
            )
            .unwrap();
            fixture.call.call_id = "member-call".into();
            let (record, runner) = fixture.admitted("bg").await;
            (action, record, runner)
        })
        .await;
    assert_ne!(
        fixture.invocation.root_execution_id,
        fixture.invocation.execution_id
    );
    let id = record.id.clone();
    let capture = fixture.capture(record, runner);
    capture.finish_outcome(CapturedOutcome::Process(&exited(0)));
    action.finish(true).unwrap();
    assert_eq!(
        fixture.row(&id).completion.as_ref().unwrap().node.as_ref(),
        Some(&node)
    );
    assert!(fixture.confirmed());
    let mut changed = fixture.row(&id);
    let completion = changed.completion.as_mut().unwrap();
    completion.node.as_mut().unwrap().node_id = "other-node".into();
    completion.digest = completion_digest(
        &completion.execution,
        &completion.terminal,
        &completion.node,
        &completion.request_tag,
    )
    .unwrap();
    // 即便纯状态夹具重算了hash，也不能把原action.node换成另一个宿主节点。
    fixture.raw_save(&id, &serde_json::to_value(changed).unwrap());
    assert!(!fixture.confirmed());
}

#[tokio::test]
async fn command_only旧scope不能猜完整request为默认参数_缺request证明保留为unverified() {
    let fixture = Fixture::new("bg");
    let (running, mut runner) = fixture.admitted("bg").await;
    runner.request_tag = None; // 纯私有状态夹具模拟旧command-only wrapper，绝非从模型参数补造证明。
    let capture = fixture.capture(running, runner);
    capture.finish_outcome(CapturedOutcome::Process(&exited(0)));
    fixture.returned();
    assert!(!fixture.confirmed());
}

#[tokio::test]
async fn 原后台私有凭据收到失败取消超时或清理未知outcome也不证明测试通过() {
    for outcome in [
        exited(2),
        super::super::managed_process::JobOutcome {
            end: JobEnd::Cancelled,
            cleanup_error: None,
        },
        super::super::managed_process::JobOutcome {
            end: JobEnd::TimedOut,
            cleanup_error: None,
        },
        super::super::managed_process::JobOutcome {
            end: JobEnd::Failed("runner failed".into()),
            cleanup_error: None,
        },
        super::super::managed_process::JobOutcome {
            end: exited(0).end,
            cleanup_error: Some("cleanup unconfirmed".into()),
        },
    ] {
        let fixture = Fixture::new("bg");
        let (record, runner) = fixture.admitted("bg").await;
        let id = record.id.clone();
        let capture = fixture.capture(record, runner);
        capture.finish_outcome(CapturedOutcome::Process(&outcome));
        fixture.returned();
        assert!(
            fixture.row(&id).completion.is_some(),
            "原失败也保留runner回执，不删除证据"
        );
        assert!(!fixture.confirmed());
    }
}

#[tokio::test]
async fn pty根child零退出但escaped_slave或input_partial或wait未知不生成新completion() {
    for reason in [
        "escaped slave仍被持有，drain到期",
        "input已部分发送后取消",
        "原child回收到期",
    ] {
        let fixture = Fixture::new("pty");
        let (record, runner) = fixture.admitted("pty").await;
        let id = record.id.clone();
        let capture = fixture.capture(record, runner);
        capture.finish_outcome(CapturedOutcome::Interactive(InteractiveOutcome {
            end: InteractiveEnd::Exited(portable_pty::ExitStatus::with_exit_code(0)),
            cleanup_error: Some(reason.into()),
        }));
        fixture.returned();
        let row = fixture.row(&id);
        assert_eq!(row.record.status, "interrupted");
        assert_eq!(row.record.effect_state, "unknown");
        assert!(row.record.receipt_recorded_at_ms.is_none());
        assert!(row.completion.is_none());
        assert!(row.completion_invalidated);
        assert!(!fixture.confirmed());
        let mut forged = row.record.clone();
        forged.status = "exited".into();
        forged.exit_code = Some(0);
        mark_action_completed(&mut forged, "possible");
        assert!(fixture.store.put_terminal_job(&forged).is_err());
        assert_eq!(
            serde_json::to_value(fixture.row(&id)).unwrap(),
            serde_json::to_value(row).unwrap()
        );
    }
}

#[tokio::test]
async fn pty零退出但原输出落盘曾失败也不能签发新completion() {
    let fixture = Fixture::new("pty");
    let (record, runner) = fixture.admitted("pty").await;
    let id = record.id.clone();
    let capture = fixture.capture(record, runner);
    capture.record.lock().error = Some("原PTY输出落盘失败".into());
    capture.finish_outcome(CapturedOutcome::Interactive(InteractiveOutcome {
        end: InteractiveEnd::Exited(portable_pty::ExitStatus::with_exit_code(0)),
        cleanup_error: None,
    }));
    fixture.returned();
    let row = fixture.row(&id);
    assert_eq!(row.record.status, "interrupted");
    assert_eq!(row.record.effect_state, "unknown");
    assert!(row.completion.is_none());
    assert!(!fixture.confirmed());
}
