//! 未运行的真实run_peer接线夹具；不访问网络、不运行真实模型，不作为生产验收。
use super::*;
use crate::{
    config::{ExmConfig, ModelEntry},
    model_routing::{AssignmentMode, ModelAssignment, ModelPurpose, ModelRouting},
    provider::{ChatResponse, StreamDelta},
    runtime::AgentRuntime,
};
use parking_lot::Mutex as LocalMutex;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Copy)]
enum Fault {
    None,
    MemberUnknown,
    MemberCancelUnknown,
    MemberCancelKnown,
    SummaryUnknown,
    SummaryCancelUnknown,
    MemberPartialUsage,
}
struct Script {
    fault: Fault,
    calls: AtomicUsize,
    summaries: AtomicUsize,
    observed: LocalMutex<Vec<(String, String, String, String)>>,
    requests: LocalMutex<Vec<(String, ChatRequest)>>,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
#[async_trait::async_trait]
impl LlmProvider for Script {
    fn name(&self) -> &'static str {
        "offline-peer-runner-receipts"
    }
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<ChatResponse> {
        let context = crate::peer::current().context("真实runner provider缺原peer上下文")?;
        let run = context.check()?;
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        let summary = request
            .messages
            .first()
            .is_some_and(|message| message.content.contains("你是本次临时汇报者"));
        if summary {
            self.summaries.fetch_add(1, Ordering::SeqCst);
        }
        let member = &run.instances[&context.instance_id];
        self.requests
            .lock()
            .push((member.definition_id.clone(), request.clone()));
        self.observed.lock().push((
            run.id.clone(),
            context.instance_id.clone(),
            member.evidence_session.clone(),
            member.execution_id.clone(),
        ));
        ensure!(
            member.execution_id != run.id && run.member_turns.contains_key(&context.instance_id),
            "预算runId不能替代成员动作execution/实际turn"
        );
        if matches!(self.fault, Fault::MemberPartialUsage) && !summary && index == 0 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        let fail = (matches!(
            self.fault,
            Fault::MemberUnknown | Fault::MemberCancelUnknown
        ) && !summary
            && index == 0)
            || (matches!(
                self.fault,
                Fault::SummaryUnknown | Fault::SummaryCancelUnknown
            ) && summary);
        if fail {
            if matches!(
                self.fault,
                Fault::MemberCancelUnknown | Fault::SummaryCancelUnknown
            ) {
                crate::round_trace::request_cancel(&context.root_session);
            }
            return Err(anyhow::anyhow!("同次真实provider已返回但用量提交未知")
                .context(crate::tools::ModelUsageCommitUnconfirmed));
        }
        if matches!(self.fault, Fault::MemberCancelKnown) && !summary && index == 0 {
            crate::round_trace::request_cancel(&context.root_session);
        }
        Ok(ChatResponse {
            content: "仅报告没有新增有界工作；未执行或宣称验收任何产物。".into(),
            prompt_tokens: 9,
            completion_tokens: 4,
            ..Default::default()
        })
    }
    async fn stream(
        &self,
        _: ChatRequest,
        _: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> anyhow::Result<ChatResponse> {
        anyhow::bail!("peer runner不允许流式回退或重发模型")
    }
}
struct Rig {
    root: PathBuf,
    core: crate::Core,
    orchestrator: Arc<Orchestrator>,
    session: Session,
    script: Arc<Script>,
}
impl Rig {
    fn new(fault: Fault) -> Self {
        Self::new_with_pruning(fault, true)
    }
    fn new_with_pruning(fault: Fault, pruning: bool) -> Self {
        let root =
            PathBuf::from("/tmp/opencode").join(format!("exm-peer-receipt-runner-{}", new_id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        let mut cfg = ExmConfig::load(&root);
        cfg.use_mock = true;
        cfg.data_dir = root.join("data");
        cfg.workspace_root = root.join("project");
        cfg.agents_dir = root.join("registry");
        cfg.memory_md_path = root.join("project/MEMORY.md");
        cfg.memory_enabled = false;
        cfg.nexus.links.clear();
        cfg.nexus.devices.clear();
        cfg.mcp_servers.clear();
        cfg.llm.api_key.clear();
        cfg.llm.api_keys.clear();
        cfg.llm.base_url.clear();
        cfg.llm_profiles.clear();
        cfg.experiments = Default::default();
        cfg.experiments.context_pruning = pruning;
        cfg.max_session_tokens = 1_000_000;
        let core = crate::Core::with_config(cfg.clone()).unwrap();
        let mut routing = ModelRouting::default();
        routing.set_default_model("fixture/business");
        routing.purposes.insert(
            ModelPurpose::Summary,
            ModelAssignment {
                mode: AssignmentMode::Fixed,
                model: "fixture/summary".into(),
                candidates: Vec::new(),
            },
        );
        let definitions = ["fixture-a", "fixture-b"]
            .into_iter()
            .map(|id| {
                let mut definition: AgentDefinition = serde_json::from_value(
                    json!({"identifier":id,"name":id,"description":"offline actual runner",
                "tier":"unit","domain":"review","tools":["read"]}),
                )
                .unwrap();
                definition.model_routing = Some(routing.clone());
                definition
            })
            .collect();
        let meta = core
            .registry
            .create_peer_group(
                Some("peer-receipt-runner".into()),
                "peer receipt runner",
                "offline only",
                definitions,
                &Default::default(),
            )
            .unwrap();
        core.switch_group(&meta.id).unwrap();
        let script = Arc::new(Script {
            fault,
            calls: AtomicUsize::new(0),
            summaries: AtomicUsize::new(0),
            observed: Default::default(),
            requests: Default::default(),
            entered: Default::default(),
            release: Default::default(),
        });
        let provider: Arc<dyn LlmProvider> = script.clone();
        let mut pool = ModelPool::new();
        pool.insert("fixture", provider.clone(), "business");
        pool.set_active("fixture");
        pool.set_models(
            "fixture",
            ["business", "summary"]
                .into_iter()
                .map(|model| ModelEntry {
                    model: model.into(),
                    context_window: 65_536,
                    ..Default::default()
                })
                .collect(),
        );
        let mut orchestrator = crate::build_orchestrator(
            &cfg,
            &core.store,
            &core.registry,
            &core.events,
            &core.memory,
            &core.knowledge,
            None,
            None,
            None,
        )
        .unwrap();
        orchestrator.model_pool = Arc::new(pool);
        orchestrator.orch_provider = provider.clone();
        orchestrator.max_concurrency = 1;
        orchestrator.unit_runtime = Arc::new(
            AgentRuntime::new(
                core.registry.clone(),
                provider,
                orchestrator.tools.clone(),
                "business",
            )
            .with_experiments(cfg.experiments),
        );
        let orchestrator = Arc::new(orchestrator);
        orchestrator
            .tools
            .set_model_router(Arc::downgrade(&orchestrator));
        let workspace = root
            .join("project")
            .canonicalize()
            .unwrap()
            .display()
            .to_string();
        let session = core
            .store
            .create_typed_session(
                "offline actual receipt runner",
                &meta.id,
                Some(workspace),
                None,
                Some(meta.clone()),
            )
            .unwrap();
        Self {
            root,
            core,
            orchestrator,
            session,
            script,
        }
    }
    async fn run(&self) -> anyhow::Result<CompletionReason> {
        let _round = crate::round_trace::RoundGuard::begin(&self.session.id);
        crate::workspace::scope(
            Some(PathBuf::from(self.session.workspace.as_ref().unwrap())),
            self.orchestrator.run_peer(
                &self.session,
                "Only inspect bounded information; never publish or deploy.",
                ToolScope::Computer,
            ),
        )
        .await
    }
    fn state(&self) -> PeerRun {
        PeerStore::open(self.core.store.clone())
            .unwrap()
            .list(&self.session.id)
            .unwrap()
            .pop()
            .unwrap()
    }
    fn assert_cleaned(&self, state: &PeerRun) {
        for member in state.instances.values() {
            assert!(!crate::round_trace::is_running(&member.evidence_session));
            assert!(self
                .orchestrator
                .tools
                .session_tool_specs(&member.evidence_session)
                .is_empty());
        }
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn actual_member_typed_usage_unknown_survives_cancel_and_never_reaches_second_member_or_summary(
) {
    for fault in [Fault::MemberUnknown, Fault::MemberCancelUnknown] {
        let rig = Rig::new(fault);
        let unrelated = new_id();
        let _unrelated = crate::round_trace::RoundGuard::begin(&unrelated);
        let error = rig.run().await.unwrap_err();
        assert!(
            error.is::<crate::tools::ModelUsageCommitUnconfirmed>(),
            "{error:#}"
        );
        assert_eq!(rig.script.calls.load(Ordering::SeqCst), 1);
        assert_eq!(rig.script.summaries.load(Ordering::SeqCst), 0);
        let state = rig.state();
        assert_eq!((state.model_calls, state.known_tokens), (1, 0));
        assert!(state.reserved_tokens > 0);
        assert!(state
            .model_attempts
            .values()
            .all(|attempt| attempt.usage.is_none()));
        rig.assert_cleaned(&state);
        assert!(crate::round_trace::is_running(&unrelated));
        assert!(!crate::round_trace::is_cancelled(&unrelated));
        assert!(rig
            .run()
            .await
            .unwrap_err()
            .is::<crate::tools::ModelUsageCommitUnconfirmed>());
        assert_eq!(
            rig.script.calls.load(Ordering::SeqCst),
            1,
            "新run不能补回执或退款重发"
        );
    }
}

#[tokio::test]
async fn actual_summary_typed_unknown_is_not_summary_ok_or_ordinary_reporter_finish_failure() {
    for fault in [Fault::SummaryUnknown, Fault::SummaryCancelUnknown] {
        let rig = Rig::new(fault);
        let error = rig.run().await.unwrap_err();
        assert!(
            error.is::<crate::tools::ModelUsageCommitUnconfirmed>(),
            "{error:#}"
        );
        assert_eq!(rig.script.summaries.load(Ordering::SeqCst), 1);
        assert_eq!(rig.script.calls.load(Ordering::SeqCst), 3);
        let state = rig.state();
        assert!(state.report.is_none());
        assert_eq!((state.model_calls, state.known_tokens), (3, 26));
        assert!(state.reserved_tokens > 0);
        assert_eq!(rig.core.store.usage_recent(&rig.session.id, 64).len(), 2);
        let events = rig.core.store.list_events(&rig.session.id).unwrap();
        assert!(events.iter().any(|event| event["payload"]["type"] == "peer.started"), "The oracle must positively observe the actual nested CoreEvent, not the envelope's kind");
        assert!(!events
            .iter()
            .any(|event| event["payload"]["type"] == "peer.finished"));
        rig.assert_cleaned(&state);
    }
}

#[tokio::test]
async fn actual_ready_known_member_usage_is_durable_even_when_same_poll_cancels_root() {
    let rig = Rig::new(Fault::MemberCancelKnown);
    assert!(rig.run().await.is_ok());
    let state = rig.state();
    assert_eq!(
        (state.model_calls, state.known_tokens, state.reserved_tokens),
        (1, 13, 0)
    );
    assert_eq!(rig.script.calls.load(Ordering::SeqCst), 1);
    assert_eq!(rig.script.summaries.load(Ordering::SeqCst), 0);
    let original = rig.script.observed.lock()[0].clone();
    for session in [&rig.session.id, &original.2] {
        let usage = rig.core.store.usage_recent(session, 64);
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0]["runId"], state.id);
        assert_eq!(usage[0]["instanceId"], original.1);
        assert_eq!(usage[0]["kind"], "peer_model");
        assert_eq!(usage[0]["promptTokens"], 9);
        assert_eq!(usage[0]["completionTokens"], 4);
    }
    assert!(state.member_turns.is_empty());
    rig.assert_cleaned(&state);
}

#[tokio::test]
async fn actual_member_partial_usage_commit_preserves_unknown_and_cleans_original_child_resources()
{
    let rig = Rig::new(Fault::MemberPartialUsage);
    let call = rig.run();
    tokio::pin!(call);
    tokio::select! { _ = rig.script.entered.notified() => {}, result = &mut call => panic!("离线provider尚未释放: {result:?}") }
    let state = rig.state();
    let observed = rig.script.observed.lock()[0].clone();
    let blocked = PathBuf::from(rig.core.store.root())
        .join("usage")
        .join(format!("{}.jsonl", observed.2));
    std::fs::create_dir_all(&blocked).unwrap();
    rig.script.release.notify_one();
    let error = call.await.unwrap_err();
    assert!(error.is::<crate::tools::ModelUsageCommitUnconfirmed>());
    let after = rig.state();
    assert_eq!(
        (after.model_calls, after.known_tokens, after.reserved_tokens),
        (1, 0, state.reserved_tokens)
    );
    assert_eq!(rig.core.store.usage_recent(&rig.session.id, 64).len(), 1);
    assert_eq!(rig.script.summaries.load(Ordering::SeqCst), 0);
    rig.assert_cleaned(&after);
    std::fs::remove_dir(&blocked).unwrap();
    let _ = rig.run().await;
    assert_eq!(rig.script.calls.load(Ordering::SeqCst), 1);
    assert_eq!(rig.core.store.usage_recent(&rig.session.id, 64).len(), 1);
}

#[tokio::test]
async fn actual_new_runner_admits_registration_and_real_reporter_turn_without_resurrecting_old_owner(
) {
    let rig = Rig::new(Fault::None);
    rig.run().await.unwrap();
    let state = rig.state();
    assert!(state.reporter_epoch.is_some_and(|epoch| epoch >= 3));
    assert_eq!(
        state.model_calls as usize,
        rig.script.calls.load(Ordering::SeqCst)
    );
    assert_eq!(state.reserved_tokens, 0);
    for member in state.instances.values() {
        let evidence = rig
            .core
            .store
            .get_session(&member.evidence_session)
            .unwrap()
            .unwrap();
        rig.core
            .registry
            .learning_agent_snapshot(&evidence, &member.definition_id, false)
            .unwrap();
    }
    assert!(state.member_turns.is_empty());
    rig.assert_cleaned(&state);
}

#[test]
fn typed_usage_unknown_final_reason_beats_its_cleanup_cancel_without_relabelling_an_ordinary_stop()
{
    let session = new_id();
    let _round = crate::round_trace::RoundGuard::begin(&session);
    crate::round_trace::request_cancel(&session);
    let unknown: anyhow::Result<CompletionReason> =
        Err(anyhow::anyhow!(crate::tools::ModelUsageCommitUnconfirmed));
    assert_eq!(
        super::super::completion_reason_for_round(&session, &unknown),
        CompletionReason::Failed
    );
    assert_eq!(
        super::super::completion_reason_for_round(
            &session,
            &Err(anyhow::anyhow!("ordinary explicit stop"))
        ),
        CompletionReason::Cancelled
    );
}

#[tokio::test]
async fn actual_peer_message_finalization_emits_unconfirmed_usage_not_a_normal_cancelled_outcome() {
    for fault in [Fault::MemberCancelUnknown, Fault::SummaryCancelUnknown] {
        let rig = Rig::new(fault);
        let _round = crate::round_trace::RoundGuard::begin(&rig.session.id);
        let error = crate::workspace::scope(
            Some(PathBuf::from(rig.session.workspace.as_ref().unwrap())),
            rig.orchestrator.handle_peer_message(
                &rig.session,
                "Only inspect; never publish or deploy.",
                ToolScope::Computer,
                None,
            ),
        )
        .await
        .unwrap_err();
        assert!(error.is::<crate::tools::ModelUsageCommitUnconfirmed>());
        assert!(crate::round_trace::is_cancelled(&rig.session.id));
        let stored = rig.core.store.list_events(&rig.session.id).unwrap();
        let errors: Vec<_> = stored
            .iter()
            .filter(|event| event["payload"]["type"] == "run.error")
            .map(|event| &event["payload"]["payload"])
            .collect();
        assert_eq!(
            errors.len(),
            1,
            "The real finalize entry must publish one positive failure receipt"
        );
        assert_eq!(errors[0]["completionReason"], "failed");
        assert_eq!(errors[0]["code"], "model_usage_commit_unconfirmed");
        assert_eq!(errors[0]["usageCommitUnconfirmed"], true);
        assert_eq!(errors[0]["actionMayHaveCompleted"], true);
        assert_eq!(errors[0]["replayAllowed"], false);
        assert!(!stored
            .iter()
            .any(|event| event["payload"]["type"] == "peer.finished"));
        let state = rig.state();
        rig.assert_cleaned(&state);
        assert!(state.report.is_none() && state.reserved_tokens > 0);
        assert_eq!(
            rig.script.calls.load(Ordering::SeqCst),
            if matches!(fault, Fault::MemberCancelUnknown) {
                1
            } else {
                3
            }
        );
    }
}

#[tokio::test]
async fn actual_member_requests_keep_only_their_prompt_and_current_constraints_without_parent_broadcast(
) {
    for pruning in [false, true] {
        let rig = Rig::new_with_pruning(Fault::None, pruning);
        for definition in rig.core.registry.agents_in_group(&rig.session.group_id) {
            let prompt = format!("PRIVATE_PROMPT_{}", definition.identifier);
            std::fs::write(
                rig.root
                    .join("registry/groups")
                    .join(&rig.session.group_id)
                    .join(&definition.prompt_file),
                prompt,
            )
            .unwrap();
        }
        rig.core
            .store
            .add_message(
                &rig.session.id,
                MessageRole::Unit,
                Some("unrelated-parent-member"),
                vec![Statement::report("PARENT_PRIVATE_HISTORY_CANARY")],
            )
            .unwrap();
        rig.run().await.unwrap();
        let state = rig.state();
        let requests = rig.script.requests.lock();
        assert_eq!(
            requests.len(),
            3,
            "two actual member turns and one reporter, no hidden planner"
        );
        assert_eq!(rig.script.summaries.load(Ordering::SeqCst), 1);
        for (agent, request) in requests.iter() {
            let text = serde_json::to_string(&request.messages).unwrap();
            assert!(!text.contains("PARENT_PRIVATE_HISTORY_CANARY"));
            if request.model == "business" {
                assert!(text.contains(&format!("PRIVATE_PROMPT_{agent}")));
                let other = if agent == "fixture-a" {
                    "fixture-b"
                } else {
                    "fixture-a"
                };
                assert!(!text.contains(&format!("PRIVATE_PROMPT_{other}")));
                assert!(text.contains("Only inspect bounded information; never publish or deploy."));
                assert!(text.contains("trustedUserConstraints"));
                assert!(request.tools.iter().any(|tool| tool.name == "peer"));
                assert!(request.tools.iter().all(|tool| !matches!(
                    tool.name.as_str(),
                    "spawn" | "agent_manage" | "sessions"
                )));
            } else {
                assert_eq!(request.model, "summary");
                assert!(!text.contains("PRIVATE_PROMPT_"));
                assert!(request.tools.is_empty());
            }
        }
        assert_eq!(state.model_calls, 3);
        assert_eq!(state.known_tokens, 39);
        assert_eq!(state.reserved_tokens, 0);
        rig.assert_cleaned(&state);
    }
}
