// 隔离耐久文档夹具；仅编写，未运行。绝不启动命令/测试进程，不把此纯状态夹具当真实runner验收。
use super::*;
use crate::execution_actions::{ActionEffect, ActionState, ToolActionRecord};
use crate::round_trace::TerminalExecutionBinding;
use crate::store::TerminalJobRecord;

struct TerminalFixture {
    cleanup: PathBuf,
    store: Store,
    session: String,
    workspace: PathBuf,
    action: ToolActionRecord,
    binding: TerminalExecutionBinding,
    job: TerminalJobRecord,
}
impl TerminalFixture {
    fn new() -> Self {
        Self::with_background(true)
    }
    fn with_background(background: bool) -> Self {
        Self::with_owner(background, true)
    }
    fn with_owner(background: bool, observe_empty_root: bool) -> Self {
        let cleanup = PathBuf::from("/tmp/opencode").join(format!("learning-terminal-proof-{}", crate::types::new_id()));
        let workspace = cleanup.join("project"); std::fs::create_dir_all(&workspace).unwrap();
        let store = Store::open(cleanup.join("data")).unwrap();
        let session = store.create_session_in("terminal proof", "exmachina", Some(workspace.display().to_string())).unwrap().id;
        crate::round_trace::begin(&session);
        let execution = crate::round_trace::execution_id(&session).unwrap();
        let mut action = ToolActionRecord { id: format!("action-{}", crate::types::new_id()), session_id: session.clone(),
            evidence_session_id: session.clone(), execution_id: execution.clone(), node: None, call_id: "launch-call".into(),
            tool: "terminal".into(), effect: ActionEffect::MayWrite, state: ActionState::Started, started_at: crate::types::now_iso(),
            finished_at: None, receipt_recorded_at: None, result_ok: None, requires_verification: false, verification_action: None };
        store.insert_tool_action(&action).unwrap();
        let binding = TerminalExecutionBinding::capture(&store, &session, &action.call_id, "cargo test -p isolated", &session, &execution).unwrap();
        action.state = ActionState::Returned; action.finished_at = Some(crate::types::now_iso());
        action.receipt_recorded_at = action.finished_at.clone(); action.result_ok = Some(true);
        store.update_tool_action(&action).unwrap();
        let job = TerminalJobRecord { id: format!("{}-{}", if background { "bg" } else { "fg" }, crate::types::new_id()), session_id: session.clone(),
            workspace: workspace.display().to_string(), command: "cargo test -p isolated".into(), started_at_ms: 1000, deadline_at_ms: 2000,
            finished_at_ms: Some(1100), status: "exited".into(), exit_code: Some(0), output_bytes: 0, log_bytes: 0, output_chunks: 0,
            output_truncated: false, output_end_byte: Some(0), output_preview: "not a verification oracle".into(), error: None,
            action_phase: "completed".into(), action_started_at_ms: Some(1000), action_finished_at_ms: Some(1100), effect_state: "possible".into(),
            receipt_recorded_at_ms: Some(1101), verification_action: None };
        let receipt = ToolCallRecord { args: serde_json::json!({"command":job.command,"background":background}),
            ..receipt("launch-call", "terminal", "cargo test -p isolated", true) };
        store.add_message_full(&session, crate::types::MessageRole::Orchestrator, None, vec![], None, vec![receipt], vec![]).unwrap();
        let fixture = Self { cleanup, store, session, workspace, action, binding, job };
        if observe_empty_root { assert!(!fixture.verified(&fixture.store, "launch-call")); }
        fixture
    }
    fn document(&self) -> serde_json::Value {
        let mut value = serde_json::to_value(&self.job).unwrap();
        let execution = serde_json::json!({ "jobId": self.job.id, "startedAtMs": self.job.started_at_ms,
            "deadlineAtMs": self.job.deadline_at_ms, "invocation": self.binding });
        let args = serde_json::json!({ "command": self.job.command, "background": self.job.id.starts_with("bg-") });
        let request_tag = crate::context_pruning::digest(&crate::tools::redact_json(&args)).unwrap();
        let digest = crate::context_pruning::digest(&serde_json::json!([1, execution, self.job, serde_json::Value::Null, request_tag])).unwrap();
        // 人工合成私有schema的纯状态夹具，不是runner/进程执行成功证据。
        value["learningExecution"] = execution.clone();
        value["learningCompletion"] = serde_json::json!({ "version": 1, "execution": execution, "terminal": self.job,
            "node": serde_json::Value::Null, "requestTag": request_tag, "digest": digest });
        value
    }
    fn save(&self, value: serde_json::Value) {
        crate::fsdb::FsDb::open(self.store.root()).unwrap().put_durable("terminal_jobs", &self.job.id, &value).unwrap();
    }
    fn verified(&self, store: &Store, call_id: &str) -> bool {
        verify_evidence(store, &self.session, Some(&self.workspace), &[(CandidateEvidenceKind::TestResult, call_id.into())])[0].verification == "verified"
    }
}
impl Drop for TerminalFixture {
    fn drop(&mut self) { crate::round_trace::end(&self.session); let _ = std::fs::remove_dir_all(&self.cleanup); }
}

#[test]
fn 后台启动running失败中断与未知即使ok也不是测试通过() {
    let fixture = TerminalFixture::new();
    for status in ["running", "failed", "interrupted", "cancelled", "timedOut", "unknown"] {
        let mut value = fixture.document(); value["status"] = serde_json::json!(status);
        if status == "running" { value["exit_code"] = serde_json::Value::Null; value["receipt_recorded_at_ms"] = serde_json::Value::Null; }
        fixture.save(value);
        assert!(!fixture.verified(&fixture.store, "launch-call"), "{status}");
    }
    let bound = verify_evidence(&fixture.store, &fixture.session, Some(&fixture.workspace),
        &[(CandidateEvidenceKind::ToolReceipt, "launch-call".into()), (CandidateEvidenceKind::TestResult, "launch-call".into())]);
    assert_eq!(bound[0].verification, "verified", "真实受理仍可如实是普通工具回执");
    assert_eq!(bound[1].verification, "unverified");
}

#[test]
fn 只有原job确认exit零并有完整动作回执才可验证且重开不重跑() {
    let fixture = TerminalFixture::new(); fixture.save(fixture.document());
    assert!(fixture.verified(&fixture.store, "launch-call"));
    crate::round_trace::end(&fixture.session);
    let reopened = Store::open(fixture.store.root()).unwrap();
    assert!(fixture.verified(&reopened, "launch-call"));
    assert!(reopened.list_messages(&fixture.session, 0).unwrap().len() == 1);
    assert!(!fixture.verified(&reopened, &fixture.job.id), "模型自报jobId不是启动callId");
}

#[test]
fn 缺退出码失败退出回执未知与成功清理都不伪装测试通过() {
    let fixture = TerminalFixture::new();
    for fault in ["exit-none", "exit-failure", "no-receipt", "unknown-effect", "not-completed", "no-start", "no-finish", "bad-time", "cleanup-error", "cancelled-zero"] {
        let mut value = fixture.document();
        match fault {
            "exit-none" => value["exit_code"] = serde_json::Value::Null,
            "exit-failure" => value["exit_code"] = serde_json::json!(2),
            "no-receipt" => value["receipt_recorded_at_ms"] = serde_json::Value::Null,
            "unknown-effect" => value["effect_state"] = serde_json::json!("unknown"),
            "not-completed" => value["action_phase"] = serde_json::json!("started"),
            "no-start" => value["action_started_at_ms"] = serde_json::Value::Null,
            "no-finish" => value["finished_at_ms"] = serde_json::Value::Null,
            "bad-time" => value["receipt_recorded_at_ms"] = serde_json::json!(999),
            "cleanup-error" => value["error"] = serde_json::json!("process tree not reaped"),
            _ => value["status"] = serde_json::json!("cancelled"),
        }
        fixture.save(value); assert!(!fixture.verified(&fixture.store, "launch-call"), "{fault}");
    }
}

#[test]
fn 旧前台ok与旧后台无绑定不能由测试关键词或public摘要补证() {
    let fixture = TerminalFixture::new();
    let mut old = fixture.document(); old.as_object_mut().unwrap().remove("learningExecution");
    old["output_preview"] = serde_json::json!("all tests passed exit=0 receipt confirmed launch-call"); fixture.save(old);
    assert!(!fixture.verified(&fixture.store, "launch-call"));
    let original = receipt("foreground-legacy", "terminal", "cargo test", true);
    fixture.store.add_message_full(&fixture.session, crate::types::MessageRole::Orchestrator, None, vec![], None, vec![original], vec![]).unwrap();
    assert!(!fixture.verified(&fixture.store, "foreground-legacy"));
}

#[test]
fn learning缺原runnercompletion仍未验证_不靠普通store成功字段补证() {
    let fixture = TerminalFixture::new(); let mut document = fixture.document();
    document.as_object_mut().unwrap().remove("learningCompletion"); fixture.save(document);
    fixture.store.put_terminal_job(&fixture.job).unwrap();
    assert!(!fixture.verified(&fixture.store, "launch-call"));
    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(PathBuf::from(fixture.store.root()).join("terminal_jobs")
        .join(format!("{}.json", fixture.job.id))).unwrap()).unwrap();
    assert!(raw.get("learningExecution").is_some()); assert!(raw.get("learningCompletion").is_none());
}

#[test]
fn learning完整私有状态夹具completion摘要损坏或摘要字段不符即未验证_原文档保留() {
    let fixture = TerminalFixture::new();
    for fault in ["digest", "preview", "request"] {
        let mut document = fixture.document();
        match fault {
            "digest" => document["learningCompletion"]["digest"] = serde_json::json!("not-a-completion-proof"),
            "preview" => document["output_preview"] = serde_json::json!("rewritten summary"),
            _ => document["learningCompletion"]["requestTag"] = serde_json::json!("other-request"),
        }
        fixture.save(document.clone()); assert!(!fixture.verified(&fixture.store, "launch-call"), "{fault}");
        let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(PathBuf::from(fixture.store.root()).join("terminal_jobs")
            .join(format!("{}.json", fixture.job.id))).unwrap()).unwrap();
        assert_eq!(raw, document, "只读核验不得删除或改写原回执");
    }
}

#[test]
fn 前台只有原执行完成的原call_id可验证而非另一个成功调用() {
    let fixture = TerminalFixture::with_background(false); fixture.save(fixture.document());
    assert!(fixture.verified(&fixture.store, "launch-call"));
    fixture.store.add_message_full(&fixture.session, crate::types::MessageRole::Orchestrator, None, vec![], None,
        vec![receipt("different-foreground-call", "terminal", "cargo test -p isolated", true)], vec![]).unwrap();
    assert!(!fixture.verified(&fixture.store, "different-foreground-call"));
    let mut unconfirmed = fixture.document(); unconfirmed["receipt_recorded_at_ms"] = serde_json::Value::Null;
    fixture.save(unconfirmed); assert!(!fixture.verified(&fixture.store, "launch-call"));
}

#[test]
fn 跨项目会话call_id与根执行错绑定拒绝而不挑选同名成功() {
    let fixture = TerminalFixture::new();
    for field in ["storeRoot", "sessionId", "sessionCreatedAt", "sessionDomain", "sourceGeneration", "workspace", "rootSessionId", "rootSessionCreatedAt",
        "rootSessionDomain", "rootSourceGeneration", "rootExecutionId", "executionId", "callId", "actionId"] {
        let mut value = fixture.document(); value["learningExecution"]["invocation"][field] = serde_json::json!("other-scope");
        fixture.save(value); assert!(!fixture.verified(&fixture.store, "launch-call"), "{field}");
    }
    fixture.save(fixture.document());
    let other = fixture.store.create_session_in("other", "exmachina", Some(fixture.workspace.display().to_string())).unwrap();
    fixture.store.add_message_full(&other.id, crate::types::MessageRole::Orchestrator, None, vec![], None,
        vec![receipt("launch-call", "terminal", "cargo test -p isolated", true)], vec![]).unwrap();
    assert_eq!(verify_evidence(&fixture.store, &other.id, Some(&fixture.workspace),
        &[(CandidateEvidenceKind::TestResult, "launch-call".into())])[0].verification, "unverified");
    let foreign_workspace = fixture.cleanup.join("foreign"); std::fs::create_dir_all(&foreign_workspace).unwrap();
    assert_eq!(verify_evidence(&fixture.store, &fixture.session, Some(&foreign_workspace),
        &[(CandidateEvidenceKind::TestResult, "launch-call".into())])[0].verification, "unverified");
}

#[test]
fn 原启动绑定不能挪到另一个job或改写启动时间() {
    let fixture = TerminalFixture::new();
    for field in ["jobId", "startedAtMs", "deadlineAtMs"] {
        let mut value = fixture.document();
        value["learningExecution"][field] = if field == "jobId" { serde_json::json!(format!("bg-{}", crate::types::new_id())) }
            else { serde_json::json!(777) };
        fixture.save(value); assert!(!fixture.verified(&fixture.store, "launch-call"), "{field}");
    }
}

#[test]
fn 来源_a到_b再回_a不复活原测试证明_代际只经宿主freeze取得() {
    let fixture = TerminalFixture::new(); fixture.save(fixture.document());
    assert!(fixture.verified(&fixture.store, "launch-call"));
    let original = fixture.store.get_session(&fixture.session).unwrap().unwrap();
    let before = crate::skill_selection::freeze_source(&fixture.store, &original).unwrap();
    assert!(before.source_generation.is_some());
    fixture.store.update_session_group(&fixture.session, "other-domain").unwrap();
    fixture.store.update_session_group(&fixture.session, &original.group_id).unwrap();
    let restored = fixture.store.get_session(&fixture.session).unwrap().unwrap();
    let after = crate::skill_selection::freeze_source(&fixture.store, &restored).unwrap();
    assert_eq!(before.domain, after.domain); assert_ne!(before.source_generation, after.source_generation);
    assert!(!fixture.verified(&fixture.store, "launch-call"));
    let reopened = Store::open(fixture.store.root()).unwrap(); assert!(!fixture.verified(&reopened, "launch-call"));
}

#[test]
fn 启动动作尚未返回或后来未知不能被成功job掩盖() {
    let fixture = TerminalFixture::new(); fixture.save(fixture.document());
    for state in [ActionState::Started, ActionState::Interrupted] {
        let mut action = fixture.action.clone(); action.state = state; action.result_ok = None; action.receipt_recorded_at = None;
        fixture.store.update_tool_action(&action).unwrap();
        assert!(!fixture.verified(&fixture.store, "launch-call"));
    }
    for fault in ["unknown", "no-receipt", "failed"] {
        let mut action = fixture.action.clone();
        match fault {
            "unknown" => { action.requires_verification = true; action.verification_action = Some("先核验，不重放".into()); }
            "no-receipt" => action.receipt_recorded_at = None,
            _ => action.result_ok = Some(false),
        }
        fixture.store.update_tool_action(&action).unwrap();
        assert!(!fixture.verified(&fixture.store, "launch-call"), "{fault}");
    }
}

#[test]
fn 重开坏回执缺字段与重复原job都不验证且不清理证据() {
    let fixture = TerminalFixture::new(); fixture.save(fixture.document());
    let path = std::path::PathBuf::from(fixture.store.root()).join("terminal_jobs").join(format!("{}.json", fixture.job.id));
    let original = std::fs::read(&path).unwrap();
    for raw in [b"not-json".as_slice(), br#"{"status":"exited","exit_code":0}"#.as_slice()] {
        std::fs::write(&path, raw).unwrap(); let reopened = Store::open(fixture.store.root()).unwrap();
        assert!(!fixture.verified(&reopened, "launch-call")); assert_eq!(std::fs::read(&path).unwrap(), raw);
    }
    std::fs::write(&path, &original).unwrap();
    let mut duplicate = fixture.document(); duplicate["id"] = serde_json::json!("bg-another-job");
    crate::fsdb::FsDb::open(fixture.store.root()).unwrap().put_durable("terminal_jobs", "bg-another-job", &duplicate).unwrap();
    assert!(!fixture.verified(&fixture.store, "launch-call"));
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[test]
fn 新owner首次只看到既存成功位也不自动恢复证明_须显式核验原提交回执() {
    let fixture = TerminalFixture::with_owner(true, false); fixture.save(fixture.document());
    let before = std::fs::read(std::path::PathBuf::from(fixture.store.root()).join("terminal_jobs")
        .join(format!("{}.json", fixture.job.id))).unwrap();
    assert!(!fixture.verified(&fixture.store, "launch-call"));
    let reopened = Store::open(fixture.store.root()).unwrap(); assert!(!fixture.verified(&reopened, "launch-call"));
    assert_eq!(std::fs::read(std::path::PathBuf::from(fixture.store.root()).join("terminal_jobs")
        .join(format!("{}.json", fixture.job.id))).unwrap(), before);
}

#[test]
fn 测试分类拒绝echo关键词构建与不执行测试选项() {
    for command in ["echo cargo test", "printf pytest", "cargo build", "cargo check", "cargo test --no-run", "cargo test --list",
        "pytest --collect-only", "cargo test --help", "go test --help", "cargo test || true", "cargo test; echo ok", "terminal-poll cargo test"] {
        assert!(!looks_like_test_command(command), "{command}");
    }
    assert!(looks_like_test_command("cargo test -p isolated"));
    assert!(looks_like_test_command("python3 -m unittest discover"));
}

#[test]
fn 宿主启动绑定不能从已结束动作旧根或模型自报call_id重新签发() {
    let fixture = TerminalFixture::new();
    assert!(TerminalExecutionBinding::capture(&fixture.store, &fixture.session, "launch-call", &fixture.job.command,
        &fixture.session, &fixture.binding.root_execution_id).is_err(), "原动作已返回，不能补造启动证明");
    let mut started = fixture.action.clone(); started.state = ActionState::Started;
    started.finished_at = None; started.receipt_recorded_at = None; started.result_ok = None;
    fixture.store.update_tool_action(&started).unwrap();
    assert!(TerminalExecutionBinding::capture(&fixture.store, &fixture.session, "model-supplied-job-id", &fixture.job.command,
        &fixture.session, &fixture.binding.root_execution_id).is_err());
    crate::round_trace::end(&fixture.session); crate::round_trace::begin(&fixture.session);
    assert!(TerminalExecutionBinding::capture(&fixture.store, &fixture.session, "launch-call", &fixture.job.command,
        &fixture.session, &fixture.binding.root_execution_id).is_err(), "同session新轮次不能替旧根签发证据");
}

#[test]
fn 原job成功也不能把poll_kill或伪造后台标记当启动测试回执() {
    let fixture = TerminalFixture::new(); fixture.save(fixture.document());
    for fault in ["poll", "kill", "list", "background", "interactive"] {
        let mut call = receipt("launch-call", "terminal", "cargo test -p isolated", true);
        call.args["background"] = serde_json::json!(true);
        match fault {
            "background" => call.args["background"] = serde_json::json!(false),
            "interactive" => call.args["interactive"] = serde_json::json!(true),
            _ => call.args["op"] = serde_json::json!(fault),
        }
        assert!(!crate::tools::ToolGateway::confirmed_terminal_test_receipt(&fixture.store, &fixture.session,
            &fixture.workspace, &call).unwrap(), "{fault}");
    }
}

#[test]
fn 历史verified测试在批准前重新核验_失效保留原候选而不重跑() {
    let fixture = TerminalFixture::new(); fixture.save(fixture.document());
    let triggers = ["验证测试终态".into()]; let evidence = [(CandidateEvidenceKind::TestResult, "launch-call".into())];
    let draft = CandidateDraft { target: "memory", target_id: None, title: "原命令完成才记录经验", content: "区分后台启动与原命令完成。",
        scope: "group", triggers: &triggers, source_session: &fixture.session, source_goal: "检查终态", evidence: &evidence };
    let candidate = CandidateBook::new(&fixture.store).submit(Some(&fixture.workspace), &draft).unwrap();
    assert_eq!(candidate.confidence, 1.0);
    let mut legacy = candidate.clone();
    legacy.source_binding.as_mut().unwrap().source_generation = None; // 仅模拟缺证明的旧历史，不给新来源硬造gen。
    assert!(revalidate_test_evidence(&fixture.store, &legacy).is_err());
    let mut interrupted = fixture.document(); interrupted["status"] = serde_json::json!("interrupted");
    interrupted["effect_state"] = serde_json::json!("unknown"); interrupted["receipt_recorded_at_ms"] = serde_json::Value::Null;
    fixture.save(interrupted);
    assert!(revalidate_test_evidence(&fixture.store, &candidate).is_err());
    assert!(CandidateBook::new(&fixture.store).decide(&candidate.id, true, "owner", None).is_err());
    let retained = fixture.store.try_list_learning_candidates().unwrap().pop().unwrap();
    assert_eq!(retained.status, "pending"); assert_eq!(retained.evidence[0].verification, "verified", "原登记事实不被悄悄改写");
    assert_eq!(CandidateBook::new(&fixture.store).decide(&candidate.id, false, "owner", Some("证据失效")).unwrap().status, "rejected");
}
