//! 离线夹具，仅已编写、未运行；调用真实project_wire/具名receipt入口和耐久Store。
//! 内存provider不证明真实模型质量、生产owner接线、最终产物或完整验收。
use super::*;
use crate::{
    config::{ExmConfig, ModelEntry},
    context_pruning::{digest, Catalog, ProjectionState, ProjectionStore},
    model_routing::{AssignmentMode, ModelAssignment, ModelPurpose, ModelRouting},
    peer::{
        model_gateway::{PeerMaintenancePurpose, PeerPruningClaim, PeerPruningHost},
        PeerContext, PeerControlCommand, PeerControlRequest, PeerInstance, PeerInstanceStatus,
        PeerLiveLease, PeerMemberCommand, PeerMemberRequest, PeerRun, PeerStore,
    },
    provider::{ChatResponse, StreamDelta},
};
use anyhow::{ensure, Context};
use parking_lot::Mutex as LocalMutex;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Clone, Copy)]
enum Reply {
    Known,
    Paused,
    MissingUsage,
    CommitUnconfirmed,
    CancelThenCommitUnconfirmed,
    ReturnAfterReporterAba,
}
struct Observation {
    request: ChatRequest,
    claim: PeerPruningClaim,
    action_execution: String,
}
struct Capture {
    reply: Reply,
    calls: AtomicUsize,
    requests: LocalMutex<Vec<Observation>>,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
#[async_trait::async_trait]
impl LlmProvider for Capture {
    fn name(&self) -> &'static str {
        "isolated-peer-pruning-receipt"
    }
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<ChatResponse> {
        let context = crate::peer::current().context("治理provider必须保留原peer上下文")?;
        let run = context.check()?;
        ensure!(
            request.tools.is_empty() && request.model == "pruning",
            "不得转普通业务模型或新增工具面"
        );
        self.calls.fetch_add(1, Ordering::SeqCst);
        let attempts: Vec<_> = serde_json::to_value(&run)?["modelAttempts"]
            .as_object()
            .context("peer精确预留缺失")?
            .values()
            .filter(|attempt| attempt["purpose"] == "context_pruning")
            .cloned()
            .collect();
        ensure!(
            attempts.len() == 1,
            "同一请求只能存在一个原治理claim，不能另领普通peer claim"
        );
        // 接线约定：PeerModelAttempt.pruningClaim保存完整原票据；usage仍由真实返回结算。
        let claim: PeerPruningClaim = serde_json::from_value(attempts[0]["pruningClaim"].clone())?;
        ensure!(
            attempts[0]["claim"]["id"].as_str() == Some(claim.id())
                && claim.owner().caller.run_id == run.id
                && claim.owner().caller.instance_id == context.instance_id,
            "provider观察到的两层claim不同"
        );
        let payload: Vec<Value> =
            serde_json::from_str(&request.messages.last().context("没有获准候选")?.content)?;
        self.requests.lock().push(Observation {
            request,
            action_execution: run.instances[&context.instance_id].execution_id.clone(),
            claim,
        });
        self.entered.notify_one();
        if matches!(self.reply, Reply::Paused) {
            self.release.notified().await;
        }
        if matches!(
            self.reply,
            Reply::CommitUnconfirmed | Reply::CancelThenCommitUnconfirmed
        ) {
            if matches!(self.reply, Reply::CancelThenCommitUnconfirmed) {
                crate::round_trace::request_cancel(&context.root_session);
            }
            return Err(
                anyhow::anyhow!("provider已完成但usage提交未知的原typed结果")
                    .context(crate::tools::ModelUsageCommitUnconfirmed),
            );
        }
        if matches!(self.reply, Reply::ReturnAfterReporterAba) {
            // 宿主故障注入，不解析provider正文来改变角色；用真实控制API制造同poll的迟到回执。
            for reporter in ["instance-1", "instance-0"] {
                let current = context
                    .service
                    .read(&context.root_session, &context.run_id)?;
                context.service.control(
                    &context.root_session,
                    &context.run_id,
                    &PeerControlRequest {
                        expected_revision: current.revision,
                        command: PeerControlCommand::SetReporter {
                            instance_id: reporter.into(),
                        },
                    },
                )?;
            }
        }
        let content = json!(payload.into_iter().map(|candidate| json!({"fragmentId":candidate["fragment"]["fragmentId"],
            "sourceVersion":candidate["fragment"]["sourceVersion"],"reason":"宿主已核实逐字替代，完整副本保留",
            "action":{"action":"exclude"}})).collect::<Vec<_>>()).to_string();
        let unknown = matches!(self.reply, Reply::MissingUsage);
        Ok(ChatResponse {
            content,
            prompt_tokens: if unknown { 0 } else { 11 },
            completion_tokens: if unknown { 0 } else { 7 },
            ..Default::default()
        })
    }
    async fn stream(
        &self,
        _: ChatRequest,
        _: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> anyhow::Result<ChatResponse> {
        anyhow::bail!("治理夹具禁止新增流式调用/回退/第二模型")
    }
}

struct Rig {
    root: PathBuf,
    core: crate::Core,
    orchestrator: Arc<Orchestrator>,
    service: Arc<PeerStore>,
    session: Session,
    run: PeerRun,
    context: PeerContext,
    capture: Arc<Capture>,
    rounds: Vec<crate::round_trace::RoundGuard>,
    lease: Option<PeerLiveLease>,
}
impl Rig {
    fn new(reply: Reply) -> Self {
        Self::new_with_registration(reply, true)
    }
    fn new_with_registration(reply: Reply, registered: bool) -> Self {
        let root =
            PathBuf::from("/tmp/opencode").join(format!("exm-peer-pruning-receipt-{}", new_id()));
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
        cfg.experiments.context_pruning = true;
        cfg.max_session_tokens = 1_000_000;
        let core = crate::Core::with_config(cfg.clone()).unwrap();
        let mut routing = ModelRouting::default();
        routing.set_default_model("fixture/business");
        routing.purposes.insert(
            ModelPurpose::Summary,
            ModelAssignment {
                mode: AssignmentMode::Fixed,
                model: "fixture/pruning".into(),
                candidates: Vec::new(),
            },
        );
        let members = ["fixture-a", "fixture-b"]
            .into_iter()
            .map(|id| {
                let mut definition: AgentDefinition = serde_json::from_value(
                    json!({"identifier":id,"name":id,"domain":"review","tier":"unit",
                "description":"离线原领取回执夹具","tools":["read"]}),
                )
                .unwrap();
                definition.model_routing = Some(routing.clone());
                definition
            })
            .collect();
        let meta = core
            .registry
            .create_peer_group(
                Some("peer-pruning-receipt".into()),
                "peer pruning receipt",
                "离线夹具",
                members,
                &Default::default(),
            )
            .unwrap();
        core.switch_group(&meta.id).unwrap();
        let workspace = root
            .join("project")
            .canonicalize()
            .unwrap()
            .display()
            .to_string();
        let session = core
            .store
            .create_typed_session(
                "离线片段治理",
                &meta.id,
                Some(workspace),
                None,
                Some(meta.clone()),
            )
            .unwrap();
        let definition = core
            .registry
            .agents_in_group(&session.group_id)
            .into_iter()
            .find(|member| member.identifier == "fixture-a")
            .unwrap();
        let mut instances = Vec::new();
        let mut rounds = vec![crate::round_trace::RoundGuard::begin(&session.id)];
        for index in 0..2 {
            let evidence = core
                .store
                .create_child_session(&session.id, "同档案独立实例")
                .unwrap();
            rounds.push(crate::round_trace::RoundGuard::begin(&evidence.id));
            instances.push(PeerInstance {
                id: format!("instance-{index}"),
                definition_id: definition.identifier.clone(),
                execution_id: new_id(),
                evidence_session: evidence.id,
                definition: definition.clone(),
                prompt: "仅离线读取".into(),
                tool_names: vec!["read".into()],
                status: PeerInstanceStatus::Idle,
                wake_sequence: 1,
                delivered_sequence: 0,
                model_calls: 0,
            });
        }
        let service = PeerStore::open(core.store.clone()).unwrap();
        let (run, lease) = service
            .create(
                &session,
                "保持用户禁令且只治理逐字重复材料",
                ToolScope::Computer,
                instances,
                Some("instance-0"),
            )
            .unwrap();
        let started = service.start_turn(&run.id, "instance-0").unwrap();
        let context = PeerContext::new(
            service.clone(),
            &started,
            &started.instances["instance-0"],
            core.registry.clone(),
        )
        .unwrap();
        // 夹具显式提供既有宿主登记；生产runner缺此owner时不得在capture里补发或假Ready。
        let evidence = core
            .store
            .get_session(&context.session_id)
            .unwrap()
            .unwrap();
        if registered {
            crate::skill_selection::freeze_agent(&core.registry, &evidence, &context.agent_id)
                .unwrap();
        }
        let capture = Arc::new(Capture {
            reply,
            calls: AtomicUsize::new(0),
            requests: Default::default(),
            entered: Default::default(),
            release: Default::default(),
        });
        let provider: Arc<dyn LlmProvider> = capture.clone();
        let mut pool = ModelPool::new();
        pool.insert("fixture", provider.clone(), "business");
        pool.set_active("fixture");
        pool.set_models(
            "fixture",
            ["business", "pruning"]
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
        orchestrator.orch_provider = provider;
        let orchestrator = Arc::new(orchestrator);
        orchestrator
            .tools
            .set_model_router(Arc::downgrade(&orchestrator));
        Self {
            root,
            core,
            orchestrator,
            service,
            session,
            run,
            context,
            capture,
            rounds,
            lease: Some(lease),
        }
    }
    fn read(&self) -> PeerRun {
        self.service.read(&self.session.id, &self.run.id).unwrap()
    }
    fn common(&self) -> Value {
        crate::fsdb::FsDb::open(self.core.store.root())
            .unwrap()
            .get("context_governance_roots", &digest(&self.run.id).unwrap())
            .unwrap()
            .unwrap()
    }
    fn projection(&self) -> ProjectionState {
        ProjectionStore::open(&self.core.store)
            .unwrap()
            .read(&self.context.session_id)
            .unwrap()
    }
    fn control(&self, command: PeerControlCommand) {
        self.service
            .control(
                &self.session.id,
                &self.run.id,
                &PeerControlRequest {
                    expected_revision: self.read().revision,
                    command,
                },
            )
            .unwrap();
    }
    fn messages(&self) -> Vec<ChatMessage> {
        let repeated = "逐字重复的只读背景描述。".repeat(100);
        let mut messages = vec![
            ChatMessage::user("不得部署，不得对外发布；完整要求持续保留。"),
            ChatMessage::assistant(repeated.clone()),
        ];
        messages.extend(
            (0..24).map(|index| ChatMessage::assistant(format!("互不相同的保留资料{index}"))),
        );
        messages.push(ChatMessage::assistant(repeated));
        messages
    }
    async fn project(&self) -> anyhow::Result<crate::context_pruning::request::ProjectedRequest> {
        crate::peer::CURRENT
            .scope(
                self.context.clone(),
                self.orchestrator.project_wire(
                    &self.context.agent_id,
                    &self.context.session_id,
                    &self.messages(),
                    &[],
                    Some(200_000),
                    None,
                ),
            )
            .await
    }
    fn host(&self) -> PeerPruningHost {
        PeerPruningHost::capture(
            &self.context,
            self.core.store.clone(),
            self.core.registry.clone(),
            &self.context.agent_id,
            &self.context.session_id,
        )
        .unwrap()
        .unwrap()
    }
    fn claim_unknown(&self, suffix: &str) -> (String, u64, String, u64) {
        let service = ProjectionStore::open(&self.core.store).unwrap();
        let version = digest(&(suffix, self.run.id.as_str())).unwrap();
        let reserved = 4096;
        let claim = service
            .claim(
                &self.context.session_id,
                self.projection().revision,
                &self.run.id,
                &version,
                "fixture/pruning",
                reserved,
                &Default::default(),
                &self.session.id,
                1_000_000,
                0,
                crate::context_pruning::now_ms(),
            )
            .unwrap()
            .unwrap();
        (claim.id, claim.revision, version, reserved)
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        self.lease.take();
        self.rounds.clear();
        // 只清本夹具唯一ID创建的目录；本批不执行此代码。
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn real_project_wire_applies_after_exactly_one_original_claim_receipt_on_each_axis() {
    let rig = Rig::new(Reply::Known);
    let request = rig.project().await.unwrap();
    let run = rig.read();
    let state = rig.projection();
    {
        let observed = rig.capture.requests.lock();
        assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 1);
        assert_eq!(observed.len(), 1);
        let original = &observed[0];
        let common = rig.common();
        let reservation = &common["reservations"][0];
        assert_eq!(reservation["id"], original.claim.id());
        assert_eq!(reservation["purpose"], "context_pruning");
        assert_eq!(reservation["actual_tokens"], 18);
        assert_eq!(state.attempts[0].id, original.claim.id());
        assert_eq!(state.attempts[0].root_execution, run.id);
        assert_eq!(state.attempts[0].actual_tokens, Some(18));
        assert_eq!(
            (run.model_calls, run.known_tokens, run.reserved_tokens),
            (1, 18, 0)
        );
        assert_eq!(
            original.claim.purpose(),
            PeerMaintenancePurpose::ContextPruning
        );
        assert_eq!(
            original.claim.owner().execution_id,
            original.action_execution
        );
        assert_ne!(original.action_execution, run.id);
        assert_eq!(original.claim.owner().caller.run_id, run.id);
        assert_eq!(original.claim.owner().reporter, "instance-0");
        assert_eq!(original.claim.owner().caller.root_session, rig.session.id);
        assert_eq!(
            run.reporter_epoch,
            Some(original.claim.owner().reporter_epoch)
        );
        let turn = &run.member_turns[&original.claim.owner().caller.instance_id];
        assert_eq!(turn.id, original.claim.owner().turn_id);
        assert_eq!(
            turn.root_round.as_deref(),
            Some(original.claim.owner().caller.root_round.as_str())
        );
        assert_eq!(
            turn.member_round.as_deref(),
            Some(original.claim.owner().caller.member_round.as_str())
        );
        assert_eq!(
            turn.root_round,
            crate::round_trace::execution_id(&rig.session.id)
        );
        assert_eq!(
            turn.member_round,
            crate::round_trace::execution_id(&rig.context.session_id)
        );
        assert_ne!(
            original.claim.owner().caller.root_round,
            original.claim.owner().caller.member_round
        );
        assert!(
            !original
                .request
                .messages
                .iter()
                .any(|message| message.content.contains("fixture-b")),
            "不广播其他实例私有材料"
        );
        let payload: Vec<Value> =
            serde_json::from_str(&original.request.messages.last().unwrap().content).unwrap();
        assert_eq!(payload.len(), 1);
        assert!(
            !payload[0].to_string().contains("不得部署"),
            "只发送获准候选"
        );
        for session in [&rig.session.id, &rig.context.session_id] {
            let usage = rig.core.store.usage_recent(session, 64);
            assert_eq!(usage.len(), 1);
            assert_eq!(usage[0]["id"], original.claim.id());
            assert_eq!(usage[0]["runId"], run.id);
            assert_eq!(usage[0]["instanceId"], "instance-0");
            assert_eq!(usage[0]["kind"], "context_pruning");
            assert_eq!(usage[0]["promptTokens"], 11);
            assert_eq!(usage[0]["completionTokens"], 7);
            assert_eq!(usage[0]["model"], "fixture/pruning");
        }
        let mut expected = rig.messages();
        expected.remove(1);
        assert_eq!(
            serde_json::to_value(&request.messages).unwrap(),
            serde_json::to_value(&expected).unwrap(),
            "实际wire只去掉宿主证明的旧重复段，所有其他原文、顺序和用户禁令逐字段不变"
        );
        assert!(state
            .history
            .iter()
            .any(|batch| batch.origin == "automatic" && !batch.changes.is_empty()));
    }
    rig.project().await.unwrap();
    assert_eq!(
        rig.capture.calls.load(Ordering::SeqCst),
        1,
        "同候选不重放，也不二次记账"
    );
}

#[tokio::test]
async fn original_claim_rejects_wrong_purpose_root_claim_round_reporter_and_duplicate_without_calling_provider(
) {
    let rig = Rig::new(Reply::Known);
    crate::peer::CURRENT
        .scope(rig.context.clone(), async {
            let host = rig.host();
            let (id, revision, candidate, reserved) = rig.claim_unknown("typed-negative-matrix");
            let mut request =
                ChatRequest::new("pruning", vec![ChatMessage::user("仅供领取否定矩阵")]);
            request.max_tokens = Some(128);
            let valid = host
                .prepare_claim_for_test(
                    rig.capture.as_ref(),
                    &request,
                    &id,
                    revision,
                    &candidate,
                    reserved,
                    "fixture/pruning",
                )
                .unwrap();
            for fault in [
                "purpose",
                "claim",
                "root",
                "reporter",
                "root_round",
                "member_execution",
                "candidate",
                "budget",
            ] {
                // 仅伪造存储读回票据；没有公开setter，更没有伪造PeerPruningUsage/Receipt。
                let mut changed = serde_json::to_value(&valid).unwrap();
                match fault {
                    "purpose" => changed["purpose"] = json!("instruction_memory"),
                    "claim" => changed["id"] = json!(new_id()),
                    "root" => changed["owner"]["caller"]["runId"] = json!(new_id()),
                    "reporter" => changed["owner"]["reporter"] = json!("instance-1"),
                    "root_round" => changed["owner"]["caller"]["rootRound"] = json!(new_id()),
                    "member_execution" => changed["owner"]["executionId"] = json!(rig.run.id),
                    "candidate" => changed["candidateDigest"] = json!("b".repeat(64)),
                    _ => changed["reservedTokens"] = json!(reserved + 1),
                }
                let changed: PeerPruningClaim = serde_json::from_value(changed).unwrap();
                assert!(
                    rig.service
                        .reserve_pruning_model_checked(&changed, &|| Ok(()))
                        .is_err(),
                    "{fault}"
                );
                assert_eq!(rig.read().model_calls, 0);
                assert!(rig.common()["reservations"][0]["actual_tokens"].is_null());
            }
            host.check().unwrap();
            rig.service
                .reserve_pruning_model_checked(&valid, &|| Ok(()))
                .unwrap();
            assert!(rig
                .service
                .reserve_pruning_model_checked(&valid, &|| Ok(()))
                .is_err());
            assert_eq!(
                (rig.read().model_calls, rig.read().reserved_tokens),
                (1, reserved)
            );
            assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 0);
            assert!(rig.core.store.usage_recent(&rig.session.id, 64).is_empty());
        })
        .await;
}

#[tokio::test]
async fn authority_loss_during_real_peer_reservation_lock_wait_keeps_the_original_governance_unknown(
) {
    let rig = Rig::new(Reply::Known);
    crate::peer::CURRENT
        .scope(rig.context.clone(), async {
            let host = rig.host();
            let (id, revision, candidate_digest, reserved_tokens) =
                rig.claim_unknown("reserve-after-lock");
            let mut request =
                ChatRequest::new("pruning", vec![ChatMessage::user("仅供锁等待夹具")]);
            request.max_tokens = Some(128);
            let claim = host
                .prepare_claim_for_test(
                    rig.capture.as_ref(),
                    &request,
                    &id,
                    revision,
                    &candidate_digest,
                    reserved_tokens,
                    "fixture/pruning",
                )
                .unwrap();
            host.check().unwrap();
            let allowed = AtomicBool::new(true);
            let (held_tx, held_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
            std::thread::scope(|threads| {
                let peer = &rig.service;
                let allowed = &allowed;
                let claim = &claim;
                let blocker = threads.spawn(move || {
                    peer.with_pruning_lock_for_test(|| {
                        held_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                    })
                });
                held_rx.recv().unwrap();
                let waiter = threads.spawn(move || {
                    waiting_tx.send(()).unwrap();
                    peer.reserve_pruning_model_checked(claim, &|| {
                        ensure!(allowed.load(Ordering::Acquire), "锁等待期间当前授权已撤下");
                        Ok(())
                    })
                });
                waiting_rx.recv().unwrap();
                allowed.store(false, Ordering::Release);
                release_tx.send(()).unwrap();
                assert!(waiter.join().unwrap().is_err());
                blocker.join().unwrap();
            });
            assert_eq!(rig.read().model_calls, 0);
            assert_eq!(rig.projection().attempts[0].status, "usage_unknown");
            assert!(rig.common()["reservations"][0]["actual_tokens"].is_null());
        })
        .await;
    assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn projection_lock_wait_and_final_rename_recheck_original_authority_before_any_publication() {
    for boundary in ["after_lock", "before_rename"] {
        let rig = Rig::new(Reply::Known);
        crate::peer::CURRENT.scope(rig.context.clone(), async {
            let host = rig.host(); let service = ProjectionStore::open(&rig.core.store).unwrap();
            let mut catalog = Catalog::wire(&rig.context.session_id, "frozen-projection-boundary", &rig.messages()).unwrap();
            crate::context_pruning::ProtectionSnapshot::read(&rig.core.store, &rig.context.session_id).apply(&mut catalog).unwrap();
            service.remember_wire(&catalog).unwrap();
            let payload: Vec<_> = catalog.candidates(&service.read(&catalog.session).unwrap(), 32, 32_768).into_iter()
                .map(|fragment| json!({"fragment":fragment.info,"messages":fragment.messages})).collect();
            let candidate_digest = digest(&payload).unwrap(); let reserved = 8192;
            let claim = service.claim(&catalog.session, service.read(&catalog.session).unwrap().revision, &rig.run.id,
                &candidate_digest, "fixture/pruning", reserved, &Default::default(), &rig.session.id, 1_000_000, 0,
                crate::context_pruning::now_ms()).unwrap().unwrap();
            let mut request = ChatRequest::new("pruning", vec![ChatMessage::system("只处理获准候选"), ChatMessage::user(serde_json::to_string(&payload).unwrap())]);
            request.max_tokens = Some(128);
            let receipt = host.chat_checked(rig.capture.as_ref(), request, &claim.id, claim.revision, &candidate_digest,
                reserved, "fixture/pruning", tokio::time::Instant::now() + std::time::Duration::from_secs(5), || Ok(())).await.unwrap();
            for fault in ["purpose", "claim", "root", "reporter", "amount"] {
                let mut changed = serde_json::to_value(receipt.claim()).unwrap();
                match fault {
                    "purpose" => changed["purpose"] = json!("instruction_memory"),
                    "claim" => changed["id"] = json!(new_id()),
                    "root" => changed["owner"]["caller"]["runId"] = json!(new_id()),
                    "reporter" => changed["owner"]["reporter"] = json!("instance-1"),
                    _ => changed["reservedTokens"] = json!(reserved + 1),
                }
                let changed: PeerPruningClaim = serde_json::from_value(changed).unwrap();
                assert!(rig.service.settle_pruning_model(&changed, receipt.usage()).is_err(), "{fault}不能替换原真实回执身份");
            }
            rig.service.settle_pruning_model(receipt.claim(), receipt.usage()).unwrap();
            assert_eq!(rig.core.store.usage_recent(&rig.session.id, 64).len(), 1, "同一次真实receipt的幂等复核不重复记费");
            let proposals: Vec<crate::context_pruning::Proposal> = serde_json::from_str(&receipt.response().content).unwrap();
            let before = serde_json::to_value(service.read(&catalog.session).unwrap()).unwrap();
            if boundary == "after_lock" {
                let allowed = AtomicBool::new(true);
                let (held_tx, held_rx) = std::sync::mpsc::channel(); let (release_tx, release_rx) = std::sync::mpsc::channel();
                let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
                std::thread::scope(|threads| {
                    let service = &service; let catalog = &catalog; let claim = &claim; let proposals = &proposals;
                    let receipt = &receipt; let allowed = &allowed;
                    let blocker = threads.spawn(move || service.with_pruning_lock_for_test(|| {
                        held_tx.send(()).unwrap(); release_rx.recv().unwrap();
                    }));
                    held_rx.recv().unwrap();
                    let waiter = threads.spawn(move || {
                        waiting_tx.send(()).unwrap();
                        service.finish_peer_checked(catalog, claim, Some(proposals), Some(receipt), &|| {
                            ensure!(allowed.load(Ordering::Acquire), "投影锁等待期间当前授权已撤下"); Ok(())
                        })
                    });
                    waiting_rx.recv().unwrap(); allowed.store(false, Ordering::Release); release_tx.send(()).unwrap();
                    assert!(waiter.join().unwrap().is_err()); blocker.join().unwrap();
                });
            } else {
                let checks = AtomicUsize::new(0);
                let final_boundary = AtomicBool::new(false);
                assert!(service.finish_peer_checked(&catalog, &claim, Some(&proposals), Some(&receipt), &|| {
                    if checks.fetch_add(1, Ordering::SeqCst) > 0 {
                        let directory = PathBuf::from(rig.core.store.root()).join("context_projections");
                        let temporary = std::fs::read_dir(directory)?.filter_map(|entry| entry.ok()).any(|entry|
                            entry.path().extension().is_some_and(|extension| extension == "tmp"));
                        final_boundary.store(temporary, Ordering::Release);
                        ensure!(temporary, "第二次复核必须位于真实投影临时文件准备之后，不能以重复准入调用冒充最终publish");
                        anyhow::bail!("临时文件已sync、最终rename前撤权");
                    }
                    Ok(())
                }).is_err());
                assert!(checks.load(Ordering::SeqCst) >= 2, "必须有锁内准入和最终发布两次复核");
                assert!(final_boundary.load(Ordering::Acquire), "最后复核应在真实投影临时文件存在时调用");
            }
            assert_eq!(serde_json::to_value(service.read(&catalog.session).unwrap()).unwrap(), before);
            assert!(rig.common()["reservations"][0]["actual_tokens"].is_null());
            assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 1);
            assert_eq!(rig.core.store.usage_recent(&rig.session.id, 64).len(), 1, "已知费用保留，不为正文失权重放");
        }).await;
    }
}

#[tokio::test]
async fn reporter_round_and_source_aba_never_reauthorize_an_old_host() {
    for fault in ["reporter", "turn", "member_round", "root_round", "source"] {
        let rig = Rig::new(Reply::Known);
        crate::peer::CURRENT
            .scope(rig.context.clone(), async {
                let host = rig.host();
                let (_id, _, _, _) = rig.claim_unknown(fault);
                match fault {
                    "reporter" => {
                        rig.control(PeerControlCommand::SetReporter {
                            instance_id: "instance-1".into(),
                        });
                        rig.control(PeerControlCommand::SetReporter {
                            instance_id: "instance-0".into(),
                        });
                    }
                    "source" => {
                        let original = rig
                            .core
                            .store
                            .get_session(&rig.context.session_id)
                            .unwrap()
                            .unwrap();
                        let mut changed = original.clone();
                        changed.memory_partition = Some("temporary-domain".into());
                        rig.core.store.insert_session(&changed).unwrap();
                        rig.core.store.insert_session(&original).unwrap();
                    }
                    "turn" => {
                        let started = rig.read();
                        rig.service
                            .member(
                                &rig.run.id,
                                &rig.context.session_id,
                                &rig.context.agent_id,
                                &PeerMemberRequest {
                                    request_id: new_id(),
                                    expected_revision: started.revision,
                                    command: PeerMemberCommand::Propose {
                                        objective: "下一真实轮次的独立事项".into(),
                                        acceptance: vec!["独立宿主核验".into()],
                                        dependencies: Vec::new(),
                                        suggested_owner: None,
                                    },
                                },
                            )
                            .unwrap();
                        rig.service
                            .finish_turn_bound(
                                &started,
                                &rig.context.instance_id,
                                CompletionReason::Completed,
                            )
                            .unwrap();
                        rig.service
                            .start_turn(&rig.run.id, &rig.context.instance_id)
                            .unwrap();
                    }
                    _ => {
                        let session = if fault == "member_round" {
                            &rig.context.session_id
                        } else {
                            &rig.session.id
                        };
                        crate::round_trace::end(session);
                        crate::round_trace::begin(session);
                    }
                }
                assert!(
                    host.check().is_err(),
                    "{fault}公开字段回到相同也不是原owner"
                );
                assert_eq!(rig.projection().attempts[0].status, "usage_unknown");
                assert!(rig.common()["reservations"][0]["actual_tokens"].is_null());
            })
            .await;
        assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn late_known_usage_is_recorded_once_but_reporter_aba_cannot_publish_or_settle_governance() {
    let rig = Rig::new(Reply::ReturnAfterReporterAba);
    assert!(rig.project().await.is_err());
    let run = rig.read();
    assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        (run.model_calls, run.known_tokens, run.reserved_tokens),
        (1, 18, 0)
    );
    assert_eq!(
        run.reporter, "instance-0",
        "公开reporter回到相同也不能使用旧owner"
    );
    let original_epoch = rig.capture.requests.lock()[0].claim.owner().reporter_epoch;
    assert_eq!(
        run.reporter_epoch,
        Some(original_epoch + 2),
        "耐久代际不能随同名reporter恢复"
    );
    assert_eq!(rig.projection().attempts[0].status, "usage_unknown");
    assert!(rig.projection().history.is_empty());
    assert!(
        rig.common()["reservations"][0]["actual_tokens"].is_null(),
        "原共同治理预留不能因失权释放"
    );
    for session in [&rig.session.id, &rig.context.session_id] {
        let usage = rig.core.store.usage_recent(session, 64);
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0]["kind"], "context_pruning");
        assert_eq!(usage[0]["promptTokens"], 11);
        assert_eq!(usage[0]["completionTokens"], 7);
    }
    let _ = rig.project().await;
    assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn provider_usage_commit_unknown_is_never_lowered_to_suggestion_failure_cancel_or_second_attempt(
) {
    for reply in [
        Reply::MissingUsage,
        Reply::CommitUnconfirmed,
        Reply::CancelThenCommitUnconfirmed,
    ] {
        let rig = Rig::new(reply);
        let error = rig.project().await.err().unwrap();
        assert!(
            error.is::<crate::tools::ModelUsageCommitUnconfirmed>(),
            "{error:#}"
        );
        assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 1);
        let before = rig.read();
        assert_eq!((before.model_calls, before.known_tokens), (1, 0));
        assert!(before.reserved_tokens > 0);
        assert_eq!(rig.projection().attempts[0].status, "usage_unknown");
        assert!(rig.projection().history.is_empty());
        assert!(rig.common()["reservations"][0]["actual_tokens"].is_null());
        let _ = rig.project().await;
        assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            (rig.read().model_calls, rig.read().reserved_tokens),
            (before.model_calls, before.reserved_tokens)
        );
    }
}

#[tokio::test]
async fn partial_usage_commit_closes_original_attempt_without_refund_or_relabeling() {
    let rig = Rig::new(Reply::Paused);
    let call = rig.project();
    tokio::pin!(call);
    tokio::select! { _ = rig.capture.entered.notified() => {}, _ = &mut call => panic!("provider尚未释放却已结束") }
    let before = rig.read();
    let blocked = PathBuf::from(rig.core.store.root())
        .join("usage")
        .join(format!("{}.jsonl", rig.context.session_id));
    // Inject after both preflight reads, so the root usage append really succeeds first.
    let blocked_at_write = blocked.clone();
    rig.context
        .service
        .before_pruning_usage_write_for_test(move || {
            std::fs::create_dir_all(blocked_at_write).unwrap();
        });
    rig.capture.release.notify_one();
    let error = call.await.err().unwrap();
    assert!(error.is::<crate::tools::ModelUsageCommitUnconfirmed>());
    assert_eq!(
        (
            rig.read().model_calls,
            rig.read().reserved_tokens,
            rig.read().known_tokens
        ),
        (1, before.reserved_tokens, 0)
    );
    let usage = rig.core.store.usage_recent(&rig.session.id, 64);
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0]["kind"], "context_pruning");
    assert!(rig.common()["reservations"][0]["actual_tokens"].is_null());
    assert!(rig.projection().history.is_empty());
    std::fs::remove_dir(&blocked).unwrap();
    assert!(rig.project().await.is_err());
    assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 1);
    assert_eq!(rig.core.store.usage_recent(&rig.session.id, 64).len(), 1);
}

#[tokio::test]
async fn root_or_member_cancel_with_late_provider_never_refunds_or_replays() {
    for root in [true, false] {
        let rig = Rig::new(Reply::Paused);
        let call = rig.project();
        tokio::pin!(call);
        tokio::select! { _ = rig.capture.entered.notified() => {}, _ = &mut call => panic!("provider尚未释放却已结束") }
        let before = rig.read();
        crate::round_trace::request_cancel(if root {
            &rig.session.id
        } else {
            &rig.context.session_id
        });
        assert!(call.await.is_err());
        rig.capture.release.notify_one();
        assert!(rig.common()["reservations"][0]["actual_tokens"].is_null());
        assert!(rig.projection().history.is_empty());
        assert_eq!(
            (
                rig.read().model_calls,
                rig.read().known_tokens,
                rig.read().reserved_tokens
            ),
            (1, 0, before.reserved_tokens)
        );
        assert!(rig.core.store.usage_recent(&rig.session.id, 64).is_empty());
        let _ = rig.project().await;
        assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn missing_actual_round_or_nonreporter_owner_defers_without_a_model_or_governance_claim() {
    for missing in ["member_round", "root_round", "reporter"] {
        let rig = Rig::new(Reply::Known);
        match missing {
            "member_round" => crate::round_trace::end(&rig.context.session_id),
            "root_round" => crate::round_trace::end(&rig.session.id),
            _ => rig.control(PeerControlCommand::SetReporter {
                instance_id: "instance-1".into(),
            }),
        }
        let _ = rig.project().await;
        assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 0);
        assert_eq!(rig.read().model_calls, 0);
        assert!(rig.projection().attempts.is_empty());
        assert!(rig.projection().history.is_empty());
    }
}

#[tokio::test]
async fn missing_existing_member_registration_never_mints_a_production_owner_during_capture() {
    let rig = Rig::new_with_registration(Reply::Known, false);
    let evidence = rig
        .core
        .store
        .get_session(&rig.context.session_id)
        .unwrap()
        .unwrap();
    assert!(rig
        .core
        .registry
        .learning_agent_snapshot(&evidence, &rig.context.agent_id, false)
        .is_err());
    let _ = rig.project().await;
    assert!(rig
        .core
        .registry
        .learning_agent_snapshot(&evidence, &rig.context.agent_id, false)
        .is_err());
    assert_eq!(rig.capture.calls.load(Ordering::SeqCst), 0);
    assert!(rig.projection().attempts.is_empty());
}

#[test]
fn maintenance_purpose_deserialization_is_closed_to_exactly_two_variants() {
    for (text, purpose) in [
        (
            "instruction_memory",
            PeerMaintenancePurpose::InstructionMemory,
        ),
        ("context_pruning", PeerMaintenancePurpose::ContextPruning),
    ] {
        assert_eq!(
            serde_json::from_value::<PeerMaintenancePurpose>(json!(text)).unwrap(),
            purpose
        );
        assert_eq!(purpose.as_str(), text);
    }
    for invalid in [
        "peer_model",
        "summary",
        "ContextPruning",
        "context_pruning ",
        "provider_receipt",
        "",
    ] {
        assert!(serde_json::from_value::<PeerMaintenancePurpose>(json!(invalid)).is_err());
    }
}
