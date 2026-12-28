//! B1 真实 ToolGateway -> 受管 runner -> Store -> 学习候选的隔离组合夹具。
//! 仅编写，尚未运行。未来执行会启动项目内 Python 标准库 unittest；本轮不启动任何进程。
//! exit=0 只证明这次夹具命令完整结束，不代表产品测试质量、外部效果或硬件验收。
#![cfg(unix)]

use super::*;
use crate::execution_actions::{
    ActionEffect, ActionGuard, ActionState, NodeActionBinding, ToolActionRecord, CURRENT_NODE,
};
use crate::learning_candidates::{
    revalidate_test_evidence, validate_candidate, verify_evidence, CandidateBook, CandidateDraft,
    CandidateEvidenceKind, LearningCandidate,
};
use crate::round_trace::{RoundGuard, ToolCallRecord};
use crate::store::TerminalJobRecord;
use crate::types::{MessageRole, Session, ToolScope};
use serde_json::{json, Value};
use std::time::Duration;

struct Directory(PathBuf);
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    gateway: Arc<ToolGateway>,
    store: Arc<Store>,
    session: Session,
    workspace: PathBuf,
    round: Option<RoundGuard>,
    // RoundGuard 的调用契约：同一原会话的本轮由一个 owner 持有。
    _run_owner: tokio::sync::OwnedMutexGuard<()>,
    directory: Directory,
}

impl Fixture {
    fn new() -> Self {
        let root = PathBuf::from("/tmp/opencode").join(format!(
            "terminal-execution-integration-{}",
            crate::types::new_id()
        ));
        let workspace = root.join("project");
        std::fs::create_dir_all(&workspace).unwrap();
        let workspace = workspace.canonicalize().unwrap();
        let store = Arc::new(Store::open(root.join("data")).unwrap());
        let session = store
            .create_session_in(
                "terminal receipt fixture",
                "exmachina",
                Some(workspace.to_string_lossy().into_owned()),
            )
            .unwrap();
        let frozen = crate::skill_selection::freeze_source(&store, &session).unwrap();
        assert!(
            frozen
                .source_generation
                .as_deref()
                .is_some_and(|generation| generation.len() == 64
                    && generation.bytes().all(|byte| byte.is_ascii_hexdigit())),
            "来源代际必须由真实Store签发，夹具不造nonce"
        );
        let registry = Arc::new(LocalRegistry::new(root.join("entities")).unwrap());
        let (events, _) = tokio::sync::broadcast::channel(64);
        let security = SecurityConfig {
            terminal_timeout_secs: 5,
            ..Default::default()
        };
        let gateway = Arc::new(
            ToolGateway::new(&workspace, store.clone(), registry, events, security).with_sandbox(
                SandboxConfig {
                    mode: "workspace".into(),
                    use_bwrap: false,
                    allow_network: false,
                    memory_mb: 0,
                    max_processes: 0,
                },
            ),
        );
        let run_owner = Arc::new(tokio::sync::Mutex::new(()))
            .try_lock_owned()
            .unwrap();
        let round = Some(RoundGuard::begin(&session.id));
        Self {
            gateway,
            store,
            session,
            workspace,
            round,
            _run_owner: run_owner,
            directory: Directory(root),
        }
    }

    /// 合法分类采用真实的本地 unittest，不用 echo/注释中的 cargo test 冒充测试。
    fn script(&self, name: &str, exit: i32, gated: bool) -> String {
        assert!(name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_'));
        let source = format!(
            r#"import os
from pathlib import Path
import time
import unittest

class ReceiptFixture(unittest.TestCase):
    def test_local_fixture(self):
        marker = Path("started_{name}")
        marker.write_text(str(os.getpid()))
        if {gated}:
            deadline = time.monotonic() + 10
            while not Path("release_{name}").exists():
                if time.monotonic() >= deadline:
                    self.fail("isolated fixture gate expired")
                time.sleep(0.02)
        if {exit}:
            os._exit({exit})
        self.assertEqual(17 + 25, 42)
"#,
            gated = if gated { "True" } else { "False" }
        );
        std::fs::write(self.workspace.join(format!("{name}.py")), source).unwrap();
        format!("python3 -m unittest {name}")
    }

    fn release(&self, name: &str) {
        std::fs::write(self.workspace.join(format!("release_{name}")), b"release").unwrap();
    }

    async fn started(&self, name: &str) {
        tokio::time::timeout(Duration::from_secs(4), async {
            while !std::fs::read_to_string(self.workspace.join(format!("started_{name}")))
                .is_ok_and(|text| text.parse::<u32>().is_ok_and(|pid| pid > 0))
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("隔离命令未进入夹具；不能把未执行当成功");
    }

    async fn run(&self, call: &str, command: &str, background: bool) -> ToolResult {
        self.gateway
            .execute_with_call_id(
                "fixture-agent",
                &self.session.id,
                &[ToolName::Terminal],
                ToolName::Terminal,
                &json!({"op":"run", "command":command, "background":background, "timeoutSecs":5}),
                Some(call),
            )
            .await
    }

    fn receipt(&self, session: &str, call: &str) -> ToolCallRecord {
        let matches = crate::round_trace::snapshot_tool_records_complete_bounded(session, 100)
            .unwrap()
            .into_iter()
            .filter(|receipt| receipt.call_id == call)
            .collect::<Vec<_>>();
        assert_eq!(matches.len(), 1, "必须是ToolGateway实际记录的确切回执");
        matches.into_iter().next().unwrap()
    }

    fn action(&self, owner: &str, call: &str) -> ToolActionRecord {
        let matches = self
            .store
            .bounded_tool_actions(owner)
            .unwrap()
            .into_iter()
            .filter(|action| action.call_id == call)
            .collect::<Vec<_>>();
        assert_eq!(matches.len(), 1);
        matches.into_iter().next().unwrap()
    }

    fn document(&self, id: &str) -> Value {
        crate::fsdb::FsDb::open(self.store.root())
            .unwrap()
            .get_bounded("terminal_jobs", id, 128 * 1024)
            .unwrap()
            .unwrap()
    }

    fn bound_job(&self, call: &str) -> TerminalJobRecord {
        let matches = self
            .store
            .list_terminal_jobs()
            .unwrap()
            .into_iter()
            .filter(|record| {
                self.document(&record.id)["learningExecution"]["invocation"]["callId"].as_str()
                    == Some(call)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            matches.len(),
            1,
            "缺少真实runner签发的原job绑定；不能用ToolResult.ok补证"
        );
        matches.into_iter().next().unwrap()
    }

    async fn terminal(&self, id: &str) -> TerminalJobRecord {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let record = self.store.get_terminal_job(id).unwrap().unwrap();
                if record.status != "running" {
                    return record;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("原runner没有在有界时间内交付终态")
    }

    fn verified(&self, call: &str) -> bool {
        verified(&self.store, &self.session.id, &self.workspace, call)
    }

    fn candidate(&self, call: &str) -> Result<LearningCandidate, Vec<String>> {
        let triggers = ["原终端命令完成回执".into()];
        let evidence = [(CandidateEvidenceKind::TestResult, call.into())];
        CandidateBook::new(&self.store).submit(
            Some(&self.workspace),
            &draft(&self.session.id, &triggers, &evidence),
        )
    }

    fn persist_real_trace(&self) {
        let (thinking, receipts, steps) = crate::round_trace::drain(&self.session.id);
        self.store
            .add_message_full(
                &self.session.id,
                MessageRole::Orchestrator,
                None,
                vec![],
                thinking,
                receipts,
                steps,
            )
            .unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.round.take();
    }
}

fn draft<'a>(
    session: &'a str,
    triggers: &'a [String],
    evidence: &'a [(CandidateEvidenceKind, String)],
) -> CandidateDraft<'a> {
    CandidateDraft {
        target: "memory",
        target_id: None,
        title: "只记录原命令已完成的经验",
        content: "后台启动不等于测试完成；原回执失效时不重跑补证。",
        scope: "group",
        triggers,
        source_session: session,
        source_goal: "核对隔离终端完成回执",
        evidence,
    }
}

fn verified(store: &Store, session: &str, workspace: &Path, call: &str) -> bool {
    let evidence = [(CandidateEvidenceKind::TestResult, call.into())];
    let triggers = ["隔离完成回执".into()];
    let (validation, bound) = validate_candidate(
        store,
        Some(workspace),
        &draft(session, &triggers, &evidence),
    );
    validation.ok && bound.len() == 1 && bound[0].verification == "verified"
}

#[tokio::test]
async fn foreground_exit_zero_has_one_exact_root_action_and_can_admit_a_test_result_candidate() {
    let f = Fixture::new();
    let command = f.script("test_receipt_success", 0, false);
    let result = f.run("foreground-success", &command, false).await;
    assert!(result.ok, "{:?}", result.error);
    let job = f.bound_job("foreground-success");
    let action = f.action(&f.session.id, "foreground-success");
    let invocation = f.document(&job.id)["learningExecution"]["invocation"].clone();
    assert!(job.id.starts_with("fg-"));
    assert_eq!(job.status, "exited");
    assert_eq!(job.exit_code, Some(0));
    assert!(job.error.is_none());
    assert_eq!(job.action_phase, "completed");
    assert_eq!(job.effect_state, "possible");
    assert!(job.receipt_recorded_at_ms.is_some());
    assert_eq!(action.state, ActionState::Returned);
    assert_eq!(action.result_ok, Some(true));
    assert!(!action.requires_verification);
    assert_eq!(action.effect, ActionEffect::MayWrite);
    assert_eq!(invocation["rootSessionId"], f.session.id);
    assert_eq!(invocation["actionId"], action.id);
    assert_eq!(
        invocation["rootExecutionId"],
        crate::round_trace::execution_id(&f.session.id).unwrap()
    );
    assert!(f.verified("foreground-success"));
    assert!(!f.verified(&job.id), "jobId不能替代原callId");
    let candidate = f.candidate("foreground-success").unwrap();
    assert_eq!(candidate.evidence[0].verification, "verified");
    assert!(revalidate_test_evidence(&f.store, &candidate).is_ok());
    assert_eq!(
        CandidateBook::new(&f.store)
            .decide(&candidate.id, true, "isolated-owner", None)
            .unwrap()
            .status,
        "approved"
    );
}

#[tokio::test]
async fn foreground_exit_seven_stays_failed_even_if_a_display_preview_says_passed() {
    let f = Fixture::new();
    let command = f.script("test_receipt_exit_seven", 7, false);
    let result = f.run("foreground-seven", &command, false).await;
    assert!(!result.ok);
    let job = f.bound_job("foreground-seven");
    assert_eq!(job.exit_code, Some(7));
    assert_eq!(job.effect_state, "unknown");
    assert!(
        f.action(&f.session.id, "foreground-seven")
            .requires_verification
    );
    assert!(!f.verified("foreground-seven"));
    let binding = f.document(&job.id)["learningExecution"].clone();
    let mut display_only = job.clone();
    display_only.output_preview = "all tests passed exit=0; this text is not proof".into();
    f.store.put_terminal_job(&display_only).unwrap();
    assert_eq!(f.document(&job.id)["learningExecution"], binding);
    assert!(!f.verified("foreground-seven"));
    assert!(f.candidate("foreground-seven").is_err());
}

#[tokio::test]
async fn a_real_completed_job_proves_only_its_original_complete_request_not_another_timeout_or_mode(
) {
    let f = Fixture::new();
    let command = f.script("test_receipt_exact_request", 0, false);
    assert!(f.run("exact-request-original", &command, false).await.ok);
    assert!(f.verified("exact-request-original"));
    let job = f.bound_job("exact-request-original");
    let original = f.document(&job.id);
    let receipt = f.receipt(&f.session.id, "exact-request-original");
    for field in ["timeoutSecs", "background", "interactive", "extra"] {
        let mut changed = receipt.clone();
        changed.args[field] = match field {
            "timeoutSecs" => json!(60),
            "background" | "interactive" => json!(true),
            _ => json!("another-request"),
        };
        assert!(
            !ToolGateway::confirmed_terminal_test_receipt(
                &f.store,
                &f.session.id,
                &f.workspace,
                &changed
            )
            .unwrap(),
            "{field}"
        );
    }
    assert_eq!(f.document(&job.id), original);
    assert!(f.verified("exact-request-original"));
    assert_eq!(
        f.store.list_terminal_jobs().unwrap().len(),
        1,
        "核验不重跑命令或重新签发完成证明"
    );
}

#[tokio::test]
async fn foreground_cancellation_and_future_drop_never_verify_or_upgrade_an_unknown_job() {
    for drop_future in [false, true] {
        let f = Fixture::new();
        let command = f.script("test_receipt_wait", 0, true);
        let mut running = Box::pin(f.run("foreground-wait", &command, false));
        tokio::select! { result = running.as_mut() => panic!("释放夹具前不能完成：{:?}", result.error), _ = f.started("test_receipt_wait") => {} }
        let running_job = f.bound_job("foreground-wait");
        assert_eq!(running_job.status, "running");
        assert!(!f.verified("foreground-wait"));
        if drop_future {
            drop(running);
        } else {
            assert!(crate::round_trace::request_cancel(&f.session.id));
            let result = tokio::time::timeout(Duration::from_secs(8), running.as_mut())
                .await
                .unwrap();
            assert!(!result.ok);
            drop(running);
        }
        let ended = f.store.get_terminal_job(&running_job.id).unwrap().unwrap();
        let binding = f.document(&ended.id)["learningExecution"].clone();
        assert_eq!(ended.effect_state, "unknown");
        assert_eq!(
            ended.status,
            if drop_future {
                "interrupted"
            } else {
                "cancelled"
            }
        );
        if drop_future {
            assert!(ended.receipt_recorded_at_ms.is_none());
        }
        let action = f.action(&f.session.id, "foreground-wait");
        assert!(action.requires_verification);
        assert_eq!(
            action.state,
            if drop_future {
                ActionState::Interrupted
            } else {
                ActionState::Returned
            }
        );
        let mut forged = ended.clone();
        forged.status = "exited".into();
        forged.exit_code = Some(0);
        forged.error = None;
        forged.action_phase = "completed".into();
        forged.effect_state = "possible".into();
        forged.verification_action = None;
        forged.receipt_recorded_at_ms = Some(crate::types::now_ms());
        assert!(
            f.store.put_terminal_job(&forged).is_err(),
            "普通Store writer不得把未知改成确认"
        );
        assert_eq!(f.document(&ended.id)["learningExecution"], binding);
        f.release("test_receipt_wait");
        tokio::task::yield_now().await;
        assert!(!f.verified("foreground-wait"));
        assert!(f.candidate("foreground-wait").is_err());
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn foreground_exit_zero_with_a_still_open_output_pipe_is_not_a_complete_test_receipt() {
    let f = Fixture::new();
    let command = f.script("test_receipt_pipe", 0, true);
    let mut running = Box::pin(f.run("foreground-pipe", &command, false));
    tokio::select! { result = running.as_mut() => panic!("夹具尚未释放：{:?}", result.error), _ = f.started("test_receipt_pipe") => {} }
    let pid: u32 = std::fs::read_to_string(f.workspace.join("started_test_receipt_pipe"))
        .unwrap()
        .parse()
        .unwrap();
    // 仅复制本夹具子进程的stdout管道；不产生逃逸子孙、网络或人为JobOutcome。
    // 测试owner持有写端，使真实runner观察exit=0后仍遇到输出收尾不完整。
    let writer = std::fs::OpenOptions::new()
        .write(true)
        .open(format!("/proc/{pid}/fd/1"))
        .unwrap();
    f.release("test_receipt_pipe");
    let result = tokio::time::timeout(Duration::from_secs(8), running.as_mut())
        .await
        .unwrap();
    drop(running);
    drop(writer);
    assert!(!result.ok);
    let job = f.bound_job("foreground-pipe");
    assert_eq!(job.exit_code, Some(0));
    assert!(job.error.is_some());
    assert_eq!(job.effect_state, "unknown");
    assert!(!f.verified("foreground-pipe"));
    assert!(f.candidate("foreground-pipe").is_err());
}

#[tokio::test]
async fn background_admission_is_not_verified_until_the_original_runner_finishes_and_poll_is_never_the_proof(
) {
    let f = Fixture::new();
    let command = f.script("test_receipt_background", 0, true);
    assert!(f.run("background-launch", &command, true).await.ok);
    f.started("test_receipt_background").await;
    let job = f.bound_job("background-launch");
    assert!(job.id.starts_with("bg-"));
    assert_eq!(job.status, "running");
    assert!(!f.verified("background-launch"));
    assert!(f.candidate("background-launch").is_err());
    let ordinary = verify_evidence(
        &f.store,
        &f.session.id,
        Some(&f.workspace),
        &[(
            CandidateEvidenceKind::ToolReceipt,
            "background-launch".into(),
        )],
    );
    assert_eq!(
        ordinary[0].verification, "verified",
        "可如实证明已受理，不证明测试完成"
    );
    f.release("test_receipt_background");
    let completed = f.terminal(&job.id).await;
    assert_eq!(completed.exit_code, Some(0));
    let poll = f
        .gateway
        .execute_with_call_id(
            "fixture-agent",
            &f.session.id,
            &[ToolName::Terminal],
            ToolName::Terminal,
            &json!({"op":"poll", "taskId":job.id, "command":command}),
            Some("background-poll"),
        )
        .await;
    assert!(poll.ok, "{:?}", poll.error);
    assert!(f.verified("background-launch"));
    assert!(!f.verified("background-poll"));
    assert!(!f.verified(&job.id));
    assert!(f.candidate("background-poll").is_err());
    assert!(f.candidate("background-launch").is_ok());
    f.gateway.shutdown_background().await.unwrap();
}

#[tokio::test]
async fn background_cancel_receipt_cannot_turn_the_successful_start_call_into_a_passed_test() {
    let f = Fixture::new();
    let command = f.script("test_receipt_kill", 0, true);
    assert!(f.run("background-to-cancel", &command, true).await.ok);
    f.started("test_receipt_kill").await;
    let job = f.bound_job("background-to-cancel");
    let killed = f
        .gateway
        .execute_with_call_id(
            "fixture-agent",
            &f.session.id,
            &[ToolName::Terminal],
            ToolName::Terminal,
            &json!({"op":"kill", "taskId":job.id, "command":command}),
            Some("background-kill"),
        )
        .await;
    assert!(killed.ok, "{:?}", killed.error);
    let ended = f.terminal(&job.id).await;
    assert_eq!(ended.status, "cancelled");
    assert_eq!(ended.effect_state, "unknown");
    assert!(!f.verified("background-to-cancel"));
    assert!(!f.verified("background-kill"));
    assert!(f.candidate("background-to-cancel").is_err());
    f.gateway.shutdown_background().await.unwrap();
}

#[tokio::test]
async fn public_store_writeback_preserves_the_real_binding_and_cannot_restore_a_retired_success_receipt(
) {
    let f = Fixture::new();
    let command = f.script("test_receipt_store", 0, false);
    assert!(f.run("store-original", &command, false).await.ok);
    let original = f.bound_job("store-original");
    let binding = f.document(&original.id)["learningExecution"].clone();
    assert!(binding.is_object());
    let candidate = f.candidate("store-original").unwrap();
    let completion = f.document(&original.id)["learningCompletion"].clone();
    assert!(completion.is_object());
    let exact = f.document(&original.id);
    f.store.put_terminal_job(&original).unwrap();
    assert_eq!(f.document(&original.id), exact);
    assert!(f.verified("store-original"));
    let mut written = original.clone();
    written.output_preview = "ordinary writer changed the captured summary".into();
    f.store.put_terminal_job(&written).unwrap();
    assert!(!f.verified("store-original"));
    assert_eq!(f.document(&original.id)["learningExecution"], binding);
    assert_eq!(f.document(&original.id)["learningCompletion"], completion);
    assert_eq!(
        f.document(&original.id)["learningCompletionInvalidated"],
        true
    );
    f.store.put_terminal_job(&original).unwrap();
    assert!(
        !f.verified("store-original"),
        "字段改回原值不能复活已失效的完成证明"
    );
    written.status = "interrupted".into();
    written.effect_state = "unknown".into();
    written.receipt_recorded_at_ms = None;
    written.verification_action = Some("原停止证据待核验；不重放".into());
    f.store.put_terminal_job(&written).unwrap();
    let unknown = f.document(&original.id);
    assert_eq!(unknown["learningExecution"], binding);
    assert!(f.store.put_terminal_job(&original).is_err());
    assert_eq!(f.document(&original.id), unknown);
    assert!(!f.verified("store-original"));
    assert!(revalidate_test_evidence(&f.store, &candidate).is_err());
    assert!(CandidateBook::new(&f.store)
        .decide(&candidate.id, true, "isolated-owner", None)
        .is_err());
    let retained = f
        .store
        .try_list_learning_candidates()
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(retained.status, "pending");
    assert_eq!(
        retained.evidence[0].verification, "verified",
        "历史事实不被静默改写成可重试"
    );
}

#[tokio::test]
async fn ordinary_store_cannot_forge_a_live_background_test_or_borrow_the_real_late_outcome_to_resign_it(
) {
    let f = Fixture::new();
    let command = f.script("test_receipt_forged_background", 0, true);
    assert!(f.run("forged-background-launch", &command, true).await.ok);
    f.started("test_receipt_forged_background").await;
    let original = f.bound_job("forged-background-launch");
    assert_eq!(original.status, "running");
    assert_eq!(
        f.action(&f.session.id, "forged-background-launch")
            .result_ok,
        Some(true)
    );
    let launch = f.document(&original.id)["learningExecution"].clone();
    let mut forged = original.clone();
    forged.status = "exited".into();
    forged.exit_code = Some(0);
    forged.error = None;
    let at = crate::types::now_ms();
    forged.finished_at_ms = Some(at);
    forged.action_phase = "completed".into();
    forged.action_finished_at_ms = Some(at);
    forged.receipt_recorded_at_ms = Some(at);
    forged.effect_state = "possible".into();
    forged.verification_action = None;
    f.store.put_terminal_job(&forged).unwrap();
    assert_eq!(f.document(&original.id)["learningExecution"], launch);
    assert!(f.document(&original.id).get("learningCompletion").is_none());
    assert!(!f.verified("forged-background-launch"));
    assert!(f.candidate("forged-background-launch").is_err());
    let mut events = f.gateway.events.subscribe();
    f.release("test_receipt_forged_background");
    let finished = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let event = events
                .recv()
                .await
                .expect("原runner终态事件丢失；不能把未观察当作成功");
            if event.kind == "terminal.finished"
                && event.session_id == f.session.id
                && event.payload["taskId"].as_str() == Some(original.id.as_str())
            {
                return event.payload;
            }
        }
    })
    .await
    .expect("原runner未在有界时间交付终态");
    assert_eq!(
        finished["exitCode"], 0,
        "原命令确实退出零，而非用取消或人工outcome代替"
    );
    assert_eq!(finished["status"], "failed");
    assert_eq!(finished["effectState"], "unknown");
    assert_eq!(
        f.store.get_terminal_job(&original.id).unwrap().unwrap(),
        forged
    );
    assert!(f.document(&original.id).get("learningCompletion").is_none());
    assert!(!f.verified("forged-background-launch"));
    f.gateway.shutdown_background().await.unwrap();
}

#[tokio::test]
async fn denied_tool_permission_and_foreign_session_cannot_borrow_the_successful_original_call() {
    let f = Fixture::new();
    let command = f.script("test_receipt_allowed", 0, false);
    assert!(f.run("authorized-original", &command, false).await.ok);
    let denied_command = f.script("test_receipt_forbidden", 0, false);
    let denied = f
        .gateway
        .execute_with_call_id(
            "fixture-agent",
            &f.session.id,
            &[],
            ToolName::Terminal,
            &json!({"command":denied_command}),
            Some("outside-whitelist"),
        )
        .await;
    assert!(!denied.ok);
    f.gateway.set_session_scope(&f.session.id, ToolScope::Chat);
    assert!(!f.run("chat-only-call", &denied_command, false).await.ok);
    f.gateway.set_session_scope(&f.session.id, ToolScope::Tools);
    assert!(!f.workspace.join("started_test_receipt_forbidden").exists());
    assert_eq!(f.store.list_terminal_jobs().unwrap().len(), 1);
    assert!(!f.verified("outside-whitelist"));
    assert!(!f.verified("chat-only-call"));
    let foreign = f
        .store
        .create_session_in(
            "foreign source",
            "exmachina",
            Some(f.workspace.to_string_lossy().into_owned()),
        )
        .unwrap();
    assert!(!verified(
        &f.store,
        &foreign.id,
        &f.workspace,
        "authorized-original"
    ));
    let another = f.directory.0.join("foreign-project");
    std::fs::create_dir_all(&another).unwrap();
    assert!(!verified(
        &f.store,
        &f.session.id,
        &another,
        "authorized-original"
    ));
}

#[tokio::test]
async fn source_rebind_and_a_to_b_to_a_invalidate_old_test_proof_even_for_a_fresh_snapshot() {
    for axis in ["group", "project", "archive"] {
        let f = Fixture::new();
        let command = f.script("test_receipt_source", 0, false);
        assert!(f.run("original-source-call", &command, false).await.ok);
        let candidate = f.candidate("original-source-call").unwrap();
        let before = crate::skill_selection::freeze_source(&f.store, &f.session).unwrap();
        match axis {
            "group" => f
                .store
                .update_session_group(&f.session.id, "private-domain-b")
                .unwrap(),
            "project" => {
                let other = f.directory.0.join("project-b");
                std::fs::create_dir_all(&other).unwrap();
                let mut changed = f.store.get_session(&f.session.id).unwrap().unwrap();
                changed.workspace = Some(other.to_string_lossy().into_owned());
                f.store.insert_session(&changed).unwrap();
            }
            _ => f.store.set_session_archived(&f.session.id, true).unwrap(),
        }
        if axis != "group" {
            assert!(crate::skill_selection::check_source(&f.store, &before).is_err());
            assert!(!f.verified("original-source-call"));
        }
        // group用例在A->B->A两次宿主写之间不freeze/读取证明；同值仍不能复活旧gen。
        f.store.insert_session(&f.session).unwrap();
        let current = f.store.get_session(&f.session.id).unwrap().unwrap();
        let after = crate::skill_selection::freeze_source(&f.store, &current).unwrap();
        assert_eq!(after.domain, before.domain);
        assert_ne!(after.source_generation, before.source_generation);
        assert!(!verified(
            &f.store,
            &current.id,
            Path::new(current.workspace.as_deref().unwrap()),
            "original-source-call"
        ));
        assert!(f.candidate("original-source-call").is_err());
        assert!(revalidate_test_evidence(&f.store, &candidate).is_err());
    }
}

#[tokio::test]
async fn legacy_job_or_legacy_candidate_without_proof_stays_unverified_instead_of_being_resigned() {
    let f = Fixture::new();
    let command = f.script("test_receipt_legacy", 0, false);
    assert!(f.run("legacy-original", &command, false).await.ok);
    let job = f.bound_job("legacy-original");
    let candidate = f.candidate("legacy-original").unwrap();
    let mut legacy_candidate = candidate.clone();
    legacy_candidate
        .source_binding
        .as_mut()
        .unwrap()
        .source_generation = None;
    assert!(revalidate_test_evidence(&f.store, &legacy_candidate).is_err());
    let mut legacy = f.document(&job.id);
    legacy.as_object_mut().unwrap().remove("learningExecution");
    // 只模拟旧schema缺字段，绝不人工构造一条可通过的成功证明。
    crate::fsdb::FsDb::open(f.store.root())
        .unwrap()
        .put_durable("terminal_jobs", &job.id, &legacy)
        .unwrap();
    f.store.put_terminal_job(&job).unwrap();
    assert!(f.document(&job.id).get("learningExecution").is_none());
    assert!(!f.verified("legacy-original"));
    assert!(revalidate_test_evidence(&f.store, &candidate).is_err());
}

#[tokio::test]
async fn a_node_owned_child_can_bind_the_real_action_to_its_exact_root_without_using_model_supplied_ids(
) {
    let f = Fixture::new();
    let command = f.script("test_receipt_node", 0, false);
    let child = f
        .store
        .create_child_session_in(
            &f.session.id,
            "node evidence",
            Some(f.workspace.to_string_lossy().into_owned()),
        )
        .unwrap();
    let _child_round = RoundGuard::begin(&child.id);
    let _budget = f.gateway.bind_child_budget(&f.session.id, &child.id);
    let execution = crate::round_trace::execution_id(&f.session.id).unwrap();
    let node = NodeActionBinding {
        session_id: f.session.id.clone(),
        execution_id: execution.clone(),
        graph_id: "host-fixture-graph".into(),
        node_id: "host-fixture-node".into(),
    };
    let result = CURRENT_NODE
        .scope(
            node,
            f.gateway.execute_with_call_id(
                "fixture-agent",
                &child.id,
                &[ToolName::Terminal],
                ToolName::Terminal,
                &json!({"command":command}),
                Some("node-launch"),
            ),
        )
        .await;
    assert!(result.ok, "{:?}", result.error);
    let job = f.bound_job("node-launch");
    let action = f.action(&f.session.id, "node-launch");
    assert_eq!(action.evidence_session_id, child.id);
    assert_eq!(action.execution_id, execution);
    assert_eq!(
        f.document(&job.id)["learningExecution"]["invocation"]["rootSessionId"],
        f.session.id
    );
    assert!(verified(&f.store, &child.id, &f.workspace, "node-launch"));
    assert!(!f.verified("node-launch"));
}

#[tokio::test]
async fn ordinary_spawn_budget_and_real_action_share_the_frozen_host_root_without_a_fake_node() {
    let mut f = Fixture::new();
    let command = f.script("test_receipt_child_gap", 0, false);
    let child = f
        .store
        .create_child_session_in(
            &f.session.id,
            "ordinary spawn evidence",
            Some(f.workspace.to_string_lossy().into_owned()),
        )
        .unwrap();
    let _child_round = RoundGuard::begin(&child.id);
    let _budget = f.gateway.bind_child_budget(&f.session.id, &child.id);
    let result = f
        .gateway
        .execute_with_call_id(
            "fixture-agent",
            &child.id,
            &[ToolName::Terminal],
            ToolName::Terminal,
            &json!({"command":command}),
            Some("budget-only-launch"),
        )
        .await;
    assert!(result.ok, "{:?}", result.error);
    assert_eq!(
        f.gateway.context_governance_root(&child.id).unwrap().0,
        f.session.id
    );
    assert!(f.store.bounded_tool_actions(&child.id).unwrap().is_empty());
    let action = f.action(&f.session.id, "budget-only-launch");
    assert_eq!(action.evidence_session_id, child.id);
    assert!(
        action.node.is_none(),
        "普通spawn不伪造节点；根由真实预算绑定提供"
    );
    assert!(verified(
        &f.store,
        &child.id,
        &f.workspace,
        "budget-only-launch"
    ));
    let before = f.gateway.context_governance_root(&child.id).unwrap();
    f.round.take();
    let _next_parent_round = RoundGuard::begin(&f.session.id);
    assert_ne!(
        crate::round_trace::execution_id(&f.session.id).unwrap(),
        before.1
    );
    assert_eq!(
        f.gateway.context_governance_root(&child.id).unwrap(),
        before,
        "父新轮次不重签既存子预算根"
    );
    f.store
        .set_session_memory_partition(&f.session.id, Some("transient-root-private-domain"))
        .unwrap();
    f.store.insert_session(&f.session).unwrap();
    assert!(
        f.gateway.context_governance_root(&child.id).is_none(),
        "根来源ABA不重签既存子执行"
    );
    let command = f.script("test_receipt_child_after_rebind", 0, false);
    let denied = f
        .gateway
        .execute_with_call_id(
            "fixture-agent",
            &child.id,
            &[ToolName::Terminal],
            ToolName::Terminal,
            &json!({"command":command}),
            Some("child-after-root-rebind"),
        )
        .await;
    assert!(!denied.ok);
    assert!(!f
        .workspace
        .join("started_test_receipt_child_after_rebind")
        .exists());
}

#[tokio::test]
async fn host_budget_and_node_action_axes_remain_distinct_in_launch_binding_without_claiming_a_completed_job(
) {
    let f = Fixture::new();
    let child = f
        .store
        .create_child_session_in(
            &f.session.id,
            "node evidence",
            Some(f.workspace.to_string_lossy().into_owned()),
        )
        .unwrap();
    let root_execution = crate::round_trace::execution_id(&f.session.id).unwrap();
    let node = NodeActionBinding {
        session_id: f.session.id.clone(),
        execution_id: format!("member-{}", crate::types::new_id()),
        graph_id: "bounded-host-node-fixture".into(),
        node_id: "claimed-task".into(),
    };
    CURRENT_NODE
        .scope(node.clone(), async {
            let mut action = ActionGuard::begin(
                f.store.clone(),
                &child.id,
                "node-launch-binding",
                "terminal",
                ActionEffect::MayWrite,
            )
            .unwrap();
            let binding = crate::round_trace::TerminalExecutionBinding::capture(
                &f.store,
                &child.id,
                "node-launch-binding",
                "python3 test_unexecuted_binding_fixture.py",
                &f.session.id,
                &root_execution,
            )
            .unwrap();
            assert_eq!(binding.root_execution_id, root_execution);
            assert_eq!(binding.execution_id, node.execution_id);
            assert_ne!(binding.root_execution_id, binding.execution_id);
            assert_eq!(binding.root_session_id, f.session.id);
            assert_eq!(binding.session_id, child.id);
            action.finish(false).unwrap();
            assert!(
                f.store.list_terminal_jobs().unwrap().is_empty(),
                "启动绑定不是runner终态，也没有执行任何命令"
            );
        })
        .await;
}

#[tokio::test]
async fn nested_spawn_uses_the_original_root_and_never_resigns_an_unobserved_intermediate_source_a_b_a(
) {
    let f = Fixture::new();
    let command = f.script("test_receipt_nested_spawn", 0, false);
    let child = f
        .store
        .create_child_session_in(
            &f.session.id,
            "middle evidence",
            Some(f.workspace.to_string_lossy().into_owned()),
        )
        .unwrap();
    let grandchild = f
        .store
        .create_child_session_in(
            &child.id,
            "nested evidence",
            Some(f.workspace.to_string_lossy().into_owned()),
        )
        .unwrap();
    let _child_round = RoundGuard::begin(&child.id);
    let _grandchild_round = RoundGuard::begin(&grandchild.id);
    let _child_budget = f.gateway.bind_child_budget(&f.session.id, &child.id);
    let _nested_budget = f.gateway.bind_child_budget(&child.id, &grandchild.id);
    let result = f
        .gateway
        .execute_with_call_id(
            "fixture-agent",
            &grandchild.id,
            &[ToolName::Terminal],
            ToolName::Terminal,
            &json!({"command":command}),
            Some("nested-original-launch"),
        )
        .await;
    assert!(result.ok, "{:?}", result.error);
    let action = f.action(&f.session.id, "nested-original-launch");
    assert_eq!(action.evidence_session_id, grandchild.id);
    assert!(action.node.is_none());
    assert_eq!(
        action.execution_id,
        crate::round_trace::execution_id(&f.session.id).unwrap()
    );
    assert!(f.store.bounded_tool_actions(&child.id).unwrap().is_empty());
    assert!(f
        .store
        .bounded_tool_actions(&grandchild.id)
        .unwrap()
        .is_empty());
    assert!(verified(
        &f.store,
        &grandchild.id,
        &f.workspace,
        "nested-original-launch"
    ));
    let original = f.gateway.context_governance_root(&grandchild.id).unwrap();
    // 中间来源两次宿主写之间不观察；原root和叶子scope均未变，不能借此遗漏中间代际。
    f.store
        .set_session_memory_partition(&child.id, Some("temporary-middle-private-domain"))
        .unwrap();
    f.store.insert_session(&child).unwrap();
    assert!(f.gateway.context_governance_root(&grandchild.id).is_none());
    let command = f.script("test_receipt_nested_after_middle_aba", 0, false);
    let denied = f
        .gateway
        .execute_with_call_id(
            "fixture-agent",
            &grandchild.id,
            &[ToolName::Terminal],
            ToolName::Terminal,
            &json!({"command":command}),
            Some("nested-after-middle-aba"),
        )
        .await;
    assert!(!denied.ok);
    assert!(!f
        .workspace
        .join("started_test_receipt_nested_after_middle_aba")
        .exists());
    assert_eq!(
        f.action(&f.session.id, "nested-original-launch")
            .execution_id,
        original.1
    );
}

#[tokio::test]
async fn parseable_receipts_seen_by_a_cold_owner_do_not_implicitly_reopen_terminal_evidence_admission(
) {
    let f = Fixture::new();
    let command = f.script("test_receipt_cold_owner", 0, false);
    assert!(f.run("cold-owner-original", &command, false).await.ok);
    let job = f.bound_job("cold-owner-original");
    let actual_receipt = f.receipt(&f.session.id, "cold-owner-original");
    f.persist_real_trace();
    let cold_root = f.directory.0.join("cold-owner-data");
    std::fs::create_dir_all(&cold_root).unwrap();
    let mut queue = vec![(PathBuf::from(f.store.root()), cold_root.clone())];
    let mut files = 0;
    while let Some((source, target)) = queue.pop() {
        for entry in std::fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            assert!(!kind.is_symlink());
            let destination = target.join(entry.file_name());
            if kind.is_dir() {
                std::fs::create_dir(&destination).unwrap();
                queue.push((entry.path(), destination));
            } else {
                files += 1;
                assert!(files < 128);
                std::fs::copy(entry.path(), destination).unwrap();
            }
        }
    }
    // 文件原样复制，不改storeRoot、不伪造代际；此处只验证首次观测旧proof的冷owner保守关闩。
    let cold = Store::open(&cold_root).unwrap();
    let path = cold_root
        .join("terminal_jobs")
        .join(format!("{}.json", job.id));
    let before = std::fs::read(&path).unwrap();
    let error = ToolGateway::confirmed_terminal_test_receipt(
        &cold,
        &f.session.id,
        &f.workspace,
        &actual_receipt,
    )
    .unwrap_err();
    assert!(error.to_string().contains("终端证据提交未知"), "{error:#}");
    assert!(!verified(
        &cold,
        &f.session.id,
        &f.workspace,
        "cold-owner-original"
    ));
    drop(cold);
    let reopened = Store::open(&cold_root).unwrap();
    assert!(!verified(
        &reopened,
        &f.session.id,
        &f.workspace,
        "cold-owner-original"
    ));
    assert_eq!(std::fs::read(path).unwrap(), before);
    // 未模拟或宣称已实现跨进程显式核验owner；该集成仍blocked，不重放原命令。
}
