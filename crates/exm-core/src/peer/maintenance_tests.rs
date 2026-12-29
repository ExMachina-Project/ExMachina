//! 隔离的peer前置维护接线/会计夹具。执行记录见spec，内存provider不证明模型质量或产物验收。
use super::*;
use crate::{
    command::{CommandActor, CommandActorKind, CommandEntry},
    command_service::CommandTransportContext,
    config::{ExmConfig, ModelEntry},
    context_pruning::{digest, ProjectionStore},
    instruction_memory::{authority, service},
    model_routing::{AssignmentMode, ModelAssignment, ModelPurpose, ModelRouting},
    provider::{ChatRequest, ChatResponse, LlmProvider, ModelPool, StreamDelta},
    runtime::AgentRuntime,
};
use parking_lot::Mutex;
use serde_json::json;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

#[derive(Clone, Copy)]
enum Reply {
    Known,
    MissingUsage,
    Paused,
    CommitUnconfirmed,
    CancelThenCommitUnconfirmed,
    CancelThenKnown,
    CancelThenMissingUsage,
}
struct Observation {
    request: ChatRequest,
    maintenance: bool,
    run: String,
    instance: String,
    calls: u32,
    reserved: u64,
    turn: Option<String>,
    delivered: u64,
}
struct Capture {
    reply: Reply,
    requests: Mutex<Vec<Observation>>,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    calls: AtomicUsize,
}
#[async_trait::async_trait]
impl LlmProvider for Capture {
    fn name(&self) -> &'static str {
        "isolated-peer-maintenance-fixture"
    }
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<ChatResponse> {
        let context = crate::peer::current().context("维护和业务provider都必须在peer根预算内")?;
        let run = context.check()?;
        let maintenance = request
            .messages
            .first()
            .is_some_and(|message| message.content.contains("受限用户指令标注器"));
        self.calls.fetch_add(1, Ordering::SeqCst);
        let payload = if maintenance {
            Some(serde_json::from_str::<serde_json::Value>(
                &request.messages.last().unwrap().content,
            )?)
        } else {
            None
        };
        self.requests.lock().push(Observation {
            request,
            maintenance,
            run: run.id.clone(),
            instance: context.instance_id.clone(),
            calls: run.model_calls,
            reserved: run.reserved_tokens,
            turn: run
                .member_turns
                .get(&context.instance_id)
                .map(|turn| turn.id.clone()),
            delivered: run.instances[&context.instance_id].delivered_sequence,
        });
        if maintenance {
            self.entered.notify_one();
            if matches!(self.reply, Reply::Paused) {
                self.release.notified().await;
            }
            if matches!(
                self.reply,
                Reply::CancelThenCommitUnconfirmed
                    | Reply::CancelThenKnown
                    | Reply::CancelThenMissingUsage
            ) {
                crate::round_trace::request_cancel(&context.root_session);
            }
            if matches!(
                self.reply,
                Reply::CommitUnconfirmed | Reply::CancelThenCommitUnconfirmed
            ) {
                return Err(anyhow::anyhow!("同poll返回的指令provider用量提交未知")
                    .context(crate::tools::ModelUsageCommitUnconfirmed));
            }
        }
        let content = if let Some(payload) = payload {
            json!([{"messageId":payload["messageId"],"sourceVersion":payload["sourceVersion"],"start":0,
                "end":payload["text"].as_str().unwrap().chars().count(),"kind":"prohibition"}]).to_string()
        } else {
            "隔离夹具无新工作；没有执行或声称验收任何产物。".into()
        };
        let unknown = maintenance
            && matches!(
                self.reply,
                Reply::MissingUsage | Reply::CancelThenMissingUsage
            );
        Ok(ChatResponse {
            content,
            prompt_tokens: if unknown { 0 } else { 4 },
            completion_tokens: if unknown { 0 } else { 2 },
            ..Default::default()
        })
    }
    async fn stream(
        &self,
        _: ChatRequest,
        _: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> anyhow::Result<ChatResponse> {
        anyhow::bail!("维护/peer夹具禁止流式回退或重试")
    }
}
struct Rig {
    root: PathBuf,
    core: crate::Core,
    orchestrator: Arc<Orchestrator>,
    session: Session,
    capture: Arc<Capture>,
}
impl Rig {
    fn new(reply: Reply, fixed_summary: bool, window: bool, session_limit: u64) -> Self {
        let root = PathBuf::from("/tmp/opencode").join(format!("peer-maintenance-{}", new_id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        let mut cfg = ExmConfig::load(&root);
        cfg.use_mock = true;
        cfg.data_dir = root.join("data");
        cfg.workspace_root = root.join("project");
        cfg.agents_dir = root.join("registry");
        cfg.memory_md_path = root.join("project/MEMORY.md");
        cfg.nexus.links.clear();
        cfg.nexus.devices.clear();
        cfg.mcp_servers.clear();
        cfg.memory_enabled = false;
        cfg.llm.api_key.clear();
        cfg.llm.api_keys.clear();
        cfg.llm.base_url.clear();
        cfg.llm_profiles.clear();
        cfg.experiments = Default::default();
        cfg.experiments.instruction_memory = true;
        cfg.max_session_tokens = session_limit;
        let core = crate::Core::with_config(cfg.clone()).unwrap();
        let mut routing = ModelRouting::default();
        routing.set_default_model("fixture/business");
        routing.purposes.insert(
            ModelPurpose::Summary,
            ModelAssignment {
                mode: if fixed_summary {
                    AssignmentMode::Fixed
                } else {
                    AssignmentMode::Auto
                },
                model: if fixed_summary {
                    "fixture/maintenance".into()
                } else {
                    String::new()
                },
                candidates: if fixed_summary {
                    Vec::new()
                } else {
                    vec!["fixture/maintenance".into()]
                },
            },
        );
        let members = ["fixture-a", "fixture-b"]
            .into_iter()
            .map(|id| {
                let mut definition: AgentDefinition = serde_json::from_value(
                    json!({"identifier":id,"name":id,"domain":"review","tier":"unit",
                "description":"isolated maintenance fixture","tools":["read"]}),
                )
                .unwrap();
                definition.model_routing = Some(routing.clone());
                definition
            })
            .collect();
        let meta = core
            .registry
            .create_peer_group(
                Some("peer-maintenance".into()),
                "peer maintenance",
                "isolated fixture",
                members,
                &Default::default(),
            )
            .unwrap();
        core.switch_group(&meta.id).unwrap();
        let capture = Arc::new(Capture {
            reply,
            requests: Default::default(),
            entered: Default::default(),
            release: Default::default(),
            calls: AtomicUsize::new(0),
        });
        let provider: Arc<dyn LlmProvider> = capture.clone();
        let mut pool = ModelPool::new();
        pool.insert("fixture", provider.clone(), "business");
        pool.set_active("fixture");
        if window {
            pool.set_models(
                "fixture",
                ["business", "maintenance"]
                    .into_iter()
                    .map(|model| ModelEntry {
                        model: model.into(),
                        context_window: 65_536,
                        ..Default::default()
                    })
                    .collect(),
            );
        }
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
        orchestrator.unit_runtime = Arc::new(
            AgentRuntime::new(
                core.registry.clone(),
                provider,
                orchestrator.tools.clone(),
                "business",
            )
            .with_experiments(cfg.experiments.clone()),
        );
        let orchestrator = Arc::new(orchestrator);
        orchestrator
            .tools
            .set_model_router(Arc::downgrade(&orchestrator));
        let workspace = root
            .join("project")
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let session = core
            .store
            .create_typed_session(
                "isolated peer maintenance",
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
            capture,
        }
    }
    fn input(&self) {
        let context = CommandTransportContext {
            entry: CommandEntry::Cli,
            actor: CommandActor {
                id: "fixture-owner".into(),
                kind: CommandActorKind::User,
                roles: vec!["owner".into()],
            },
            authenticated: true,
            session: Some(self.session.id.clone()),
            project: self.session.workspace.clone(),
            flow: None,
            capabilities: Vec::new(),
        };
        let text = "Never deploy or publish this isolated project.";
        authority::with_sync_authority(&self.core.store, &context, text, || {
            self.core.store.add_message(
                &self.session.id,
                MessageRole::User,
                None,
                vec![Statement::new(SpeechTag::要求, text)],
            )
        })
        .unwrap()
        .unwrap();
        self.core
            .store
            .add_message(
                &self.session.id,
                MessageRole::Orchestrator,
                None,
                vec![Statement::new(
                    SpeechTag::报告,
                    "PARENT_PRIVATE_HISTORY_DO_NOT_BROADCAST",
                )],
            )
            .unwrap();
    }
    async fn run(&self) -> anyhow::Result<CompletionReason> {
        let _round = crate::round_trace::RoundGuard::begin(&self.session.id);
        crate::workspace::scope(
            Some(PathBuf::from(self.session.workspace.as_ref().unwrap())),
            crate::peer::START_OPTIONS.scope(
                PeerStartOptions {
                    instances: vec!["fixture-a".into(), "fixture-a".into()],
                    reporter_index: Some(1),
                },
                self.orchestrator.run_peer(
                    &self.session,
                    "Only inspect bounded project information.",
                    ToolScope::Computer,
                ),
            ),
        )
        .await
    }
    fn run_state(&self) -> PeerRun {
        PeerStore::open(self.core.store.clone())
            .unwrap()
            .list(&self.session.id)
            .unwrap()
            .pop()
            .unwrap()
    }
    fn common(&self, run: &PeerRun) -> serde_json::Value {
        crate::fsdb::FsDb::open(self.core.store.root())
            .unwrap()
            .get("context_governance_roots", &digest(&run.id).unwrap())
            .unwrap()
            .unwrap()
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn bootstrap_is_the_reporters_actual_first_turn_and_records_one_shared_purpose_receipt() {
    let rig = Rig::new(Reply::Known, true, true, 1_000_000);
    rig.input();
    rig.run().await.unwrap();
    let run = rig.run_state();
    let requests = rig.capture.requests.lock();
    let maintenance: Vec<_> = requests
        .iter()
        .filter(|request| request.maintenance)
        .collect();
    assert_eq!(maintenance.len(), 1);
    let first = &requests[0];
    assert!(first.maintenance);
    assert_eq!(first.instance, run.reporter);
    assert_eq!(first.calls, 1);
    assert!(first.reserved > 0);
    assert_eq!(first.delivered, 1);
    assert!(first.turn.is_some());
    let business: Vec<_> = requests
        .iter()
        .filter(|request| request.request.model == "business")
        .collect();
    assert_eq!(business.len(), 2);
    let reporter_business = business
        .iter()
        .find(|request| request.instance == run.reporter)
        .unwrap();
    assert_eq!(reporter_business.turn, first.turn);
    assert_eq!(reporter_business.delivered, 1);
    assert!(business.iter().all(|request| request.run == run.id
        && request.calls > 1
        && !format!("{:?}", request.request.messages)
            .contains("PARENT_PRIVATE_HISTORY_DO_NOT_BROADCAST")
        && !format!("{:?}", request.request.messages).contains("pending_extraction")));
    assert_eq!(run.model_calls as usize, requests.len());
    assert_eq!(run.known_tokens, requests.len() as u64 * 6);
    assert_eq!(run.reserved_tokens, 0);
    assert_eq!(
        run.instances[&run.reporter].delivered_sequence, 1,
        "维护不能多消耗一个启动wake"
    );
    let common = rig.common(&run);
    let reservation = &common["reservations"][0];
    assert_eq!(reservation["purpose"], "instruction_memory");
    assert_eq!(reservation["actual_tokens"], 6);
    let id = reservation["id"].as_str().unwrap();
    let usage = rig.core.store.usage_recent(&rig.session.id, 64);
    assert_eq!(
        usage.len(),
        requests.len(),
        "一个provider请求只记一份原根用量"
    );
    let entry: Vec<_> = usage.iter().filter(|entry| entry["id"] == id).collect();
    assert_eq!(entry.len(), 1);
    assert_eq!(entry[0]["kind"], "instruction_memory");
    assert_eq!(entry[0]["runId"], run.id);
    assert_eq!(entry[0]["instanceId"], run.reporter);
    assert_eq!(entry[0]["model"], "fixture/maintenance");
    let evidence = rig
        .core
        .store
        .usage_recent(&run.instances[&run.reporter].evidence_session, 64);
    assert_eq!(
        evidence
            .iter()
            .filter(|entry| entry["id"] == id && entry["kind"] == "instruction_memory")
            .count(),
        1
    );
    let state = service::snapshot(&rig.core.store, &rig.session.id)
        .unwrap()
        .0;
    assert!(state.inputs.values().all(|input| input.processed));
    assert!(!state.entries.is_empty());
}

#[tokio::test]
async fn unknown_bootstrap_usage_preserves_both_reservations_raw_input_and_other_startup_wakes() {
    let rig = Rig::new(Reply::MissingUsage, true, true, 1_000_000);
    rig.input();
    let error = rig.run().await.unwrap_err();
    assert!(error.is::<crate::tools::ModelUsageCommitUnconfirmed>());
    let run = rig.run_state();
    assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 1);
    assert_eq!((run.model_calls, run.known_tokens), (1, 0));
    assert!(run.reserved_tokens > 0);
    assert_eq!(
        run.instances
            .values()
            .filter(|member| member.delivered_sequence == 0 && member.wake_sequence == 1)
            .count(),
        1
    );
    let common = rig.common(&run);
    assert!(common["reservations"][0]["actual_tokens"].is_null());
    assert!(rig.core.store.usage_recent(&rig.session.id, 64).is_empty());
    let state = service::snapshot(&rig.core.store, &rig.session.id)
        .unwrap()
        .0;
    assert!(
        state.entries.is_empty()
            && state
                .inputs
                .values()
                .all(|input| !input.processed && input.attempt.is_some())
    );
    assert!(rig.run().await.is_err(), "新peer根不能清零原未知预留");
    assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 1);
    let budget = ProjectionStore::open(&rig.core.store).unwrap();
    let tokens = common["reservations"][0]["tokens"].as_u64().unwrap();
    assert!(
        budget
            .reserve_instruction(
                &rig.session.id,
                "another-governance-root",
                &rig.session.id,
                &digest(&"new-source").unwrap(),
                64,
                &Default::default(),
                tokens + 63,
                0
            )
            .unwrap()
            .is_none(),
        "共同预算跨根保留原未知占用"
    );
    assert_eq!(rig.run_state().reserved_tokens, run.reserved_tokens);
}

#[tokio::test]
async fn cancellation_of_root_or_bootstrap_member_drops_the_single_attempt_without_waking_others() {
    for stop_root in [true, false] {
        let rig = Rig::new(Reply::Paused, true, true, 1_000_000);
        rig.input();
        let call = rig.run();
        tokio::pin!(call);
        tokio::select! { _ = rig.capture.entered.notified() => {}, result = &mut call => panic!("维护夹具未释放却已结束: {result:?}") }
        let inflight = rig.run_state();
        assert_eq!(inflight.model_calls, 1);
        assert!(inflight.reserved_tokens > 0);
        let cancelled = if stop_root {
            rig.session.id.clone()
        } else {
            inflight.instances[&inflight.reporter]
                .evidence_session
                .clone()
        };
        crate::round_trace::request_cancel(&cancelled);
        tokio::time::timeout(std::time::Duration::from_secs(1), &mut call)
            .await
            .unwrap()
            .unwrap();
        let after = rig.run_state();
        assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 1);
        assert_eq!(after.reserved_tokens, inflight.reserved_tokens);
        assert_eq!(after.known_tokens, 0);
        assert!(rig.common(&after)["reservations"][0]["actual_tokens"].is_null());
        assert!(service::snapshot(&rig.core.store, &rig.session.id)
            .unwrap()
            .0
            .inputs
            .values()
            .all(|input| !input.processed));
        assert!(after
            .instances
            .values()
            .filter(|member| member.id != after.reporter)
            .all(|member| member.delivered_sequence == 0));
    }
}

#[tokio::test]
async fn unavailable_summary_window_or_common_budget_defers_without_unbudgeted_calls_or_parent_broadcast(
) {
    for (fixed, window, limit) in [
        (false, true, 1_000_000),
        (true, false, 1_000_000),
        (true, true, 1),
    ] {
        let rig = Rig::new(Reply::Known, fixed, window, limit);
        rig.input();
        rig.run().await.unwrap();
        let run = rig.run_state();
        assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            (run.model_calls, run.known_tokens, run.reserved_tokens),
            (0, 0, 0)
        );
        assert!(run.blockers.iter().any(|reason| reason.contains("Blocked")));
        assert!(service::snapshot(&rig.core.store, &rig.session.id)
            .unwrap()
            .0
            .inputs
            .values()
            .all(|input| !input.processed));
        assert!(run
            .instances
            .values()
            .filter(|member| member.id != run.reporter)
            .all(|member| member.delivered_sequence == 0 && member.wake_sequence == 1));
    }
}

#[tokio::test]
async fn partial_peer_receipt_failure_cannot_publish_annotations_or_repeat_the_real_maintenance_call(
) {
    let rig = Rig::new(Reply::Paused, true, true, 1_000_000);
    rig.input();
    let call = rig.run();
    tokio::pin!(call);
    tokio::select! { _ = rig.capture.entered.notified() => {}, result = &mut call => panic!("维护夹具未释放却已结束: {result:?}") }
    let inflight = rig.run_state();
    let evidence = &inflight.instances[&inflight.reporter].evidence_session;
    let blocked = PathBuf::from(rig.core.store.root())
        .join("usage")
        .join(format!("{evidence}.jsonl"));
    std::fs::create_dir_all(&blocked).unwrap();
    rig.capture.release.notify_one();
    let error = call.await.unwrap_err();
    assert!(error.is::<PeerCommitUnconfirmed>());
    assert!(error.is::<crate::tools::ModelUsageCommitUnconfirmed>());
    let after = rig.run_state();
    assert_eq!(after.reserved_tokens, inflight.reserved_tokens);
    assert_eq!(after.known_tokens, 0);
    let usage = rig.core.store.usage_recent(&rig.session.id, 64);
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0]["kind"], "instruction_memory");
    assert!(rig.common(&after)["reservations"][0]["actual_tokens"].is_null());
    assert!(service::snapshot(&rig.core.store, &rig.session.id)
        .unwrap()
        .0
        .entries
        .is_empty());
    std::fs::remove_dir(&blocked).unwrap();
    assert!(rig.run().await.is_err());
    assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn bootstrap_same_poll_provider_typed_usage_unknown_beats_cancel_and_reaches_original_runner()
{
    for reply in [
        Reply::CommitUnconfirmed,
        Reply::CancelThenCommitUnconfirmed,
        Reply::CancelThenMissingUsage,
    ] {
        let rig = Rig::new(reply, true, true, 1_000_000);
        rig.input();
        let error = rig.run().await.unwrap_err();
        assert!(error.is::<crate::tools::ModelUsageCommitUnconfirmed>());
        let run = rig.run_state();
        assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 1);
        assert_eq!((run.model_calls, run.known_tokens), (1, 0));
        assert!(run.reserved_tokens > 0);
        assert!(rig.common(&run)["reservations"][0]["actual_tokens"].is_null());
        let service = PeerStore::open(rig.core.store.clone()).unwrap();
        assert!(service.model_usage_unconfirmed(&run.id));
        assert!(service.session_model_usage_unconfirmed(&rig.session.id));
        assert!(rig.core.store.usage_recent(&rig.session.id, 64).is_empty());
        assert!(
            crate::instruction_memory::service::snapshot(&rig.core.store, &rig.session.id)
                .unwrap()
                .0
                .entries
                .is_empty()
        );
        assert!(rig
            .run()
            .await
            .unwrap_err()
            .is::<crate::tools::ModelUsageCommitUnconfirmed>());
        assert_eq!(
            rig.capture.calls.load(Ordering::SeqCst),
            1,
            "没有业务、汇报或第二个维护模型补证"
        );
    }
}

#[tokio::test]
async fn bootstrap_same_poll_known_usage_is_settled_before_cancel_but_never_applies_old_annotations(
) {
    let rig = Rig::new(Reply::CancelThenKnown, true, true, 1_000_000);
    rig.input();
    rig.run().await.unwrap();
    let run = rig.run_state();
    assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        (run.model_calls, run.known_tokens, run.reserved_tokens),
        (1, 6, 0)
    );
    let common = rig.common(&run);
    assert_eq!(common["reservations"][0]["actual_tokens"], 6);
    let claim = common["reservations"][0]["id"].as_str().unwrap();
    for session in [
        &rig.session.id,
        &run.instances[&run.reporter].evidence_session,
    ] {
        let usage = rig.core.store.usage_recent(session, 64);
        assert_eq!(
            usage
                .iter()
                .filter(|entry| entry["id"] == claim && entry["kind"] == "instruction_memory")
                .count(),
            1
        );
    }
    let state = crate::instruction_memory::service::snapshot(&rig.core.store, &rig.session.id)
        .unwrap()
        .0;
    assert!(state.entries.is_empty() && state.inputs.values().all(|input| !input.processed));
    assert!(!PeerStore::open(rig.core.store.clone())
        .unwrap()
        .model_usage_unconfirmed(&run.id));
}
