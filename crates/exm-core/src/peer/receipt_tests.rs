//! 原peer治理票据/耐久owner夹具；仅编写未运行，不证明生产或真实provider验收。
use super::*;
use crate::peer::model::{PeerModelClaim, PeerModelPurpose};
use crate::{
    config::ContextPruningLimits,
    context_pruning::{digest, ProjectionStore},
    fsdb::FsDb,
    peer::{
        PeerControlCommand, PeerControlRequest, PeerInstance, PeerInstanceStatus, PeerLiveLease,
        PeerMemberCommand, PeerMemberRequest, PeerRun, PeerStore,
    },
    provider::{ChatMessage, StreamDelta},
    types::{new_id, AgentDefinition, CompletionReason, Session, ToolScope},
};
use serde_json::json;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

struct Capture {
    calls: AtomicUsize,
}
#[async_trait::async_trait]
impl LlmProvider for Capture {
    fn name(&self) -> &'static str {
        "offline-peer-receipt-store"
    }
    async fn chat(&self, _: ChatRequest) -> Result<ChatResponse> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ChatResponse {
            content: "[]".into(),
            prompt_tokens: 5,
            completion_tokens: 3,
            ..Default::default()
        })
    }
    async fn stream(
        &self,
        _: ChatRequest,
        _: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> Result<ChatResponse> {
        anyhow::bail!("离线治理夹具禁止流回退")
    }
}
struct Rig {
    root: PathBuf,
    store: Arc<Store>,
    registry: Arc<LocalRegistry>,
    service: Arc<PeerStore>,
    session: Session,
    run: PeerRun,
    context: PeerContext,
    rounds: Vec<crate::round_trace::RoundGuard>,
    lease: Option<PeerLiveLease>,
}
impl Rig {
    fn new() -> Self {
        let root =
            PathBuf::from("/tmp/opencode").join(format!("exm-peer-exact-receipt-{}", new_id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        let store = Arc::new(Store::open(root.join("store")).unwrap());
        let registry = Arc::new(LocalRegistry::new(root.join("registry")).unwrap());
        let definitions: Vec<AgentDefinition> = ["fixture-a", "fixture-b"].into_iter().map(|id|
            serde_json::from_value(json!({"identifier":id,"name":id,"description":"offline receipt fixture","tier":"unit",
                "domain":"review","tools":["read"]})).unwrap()).collect();
        let meta = registry
            .create_peer_group(
                Some("peer-receipt".into()),
                "peer receipt",
                "offline only",
                definitions,
                &Default::default(),
            )
            .unwrap();
        let workspace = root
            .join("project")
            .canonicalize()
            .unwrap()
            .display()
            .to_string();
        let session = store
            .create_typed_session(
                "offline receipt",
                &meta.id,
                Some(workspace),
                None,
                Some(meta.clone()),
            )
            .unwrap();
        let definition = registry
            .agents_in_group(&meta.id)
            .into_iter()
            .find(|member| member.identifier == "fixture-a")
            .unwrap();
        let mut rounds = vec![crate::round_trace::RoundGuard::begin(&session.id)];
        let mut instances = Vec::new();
        for index in 0..2 {
            let evidence = store
                .create_child_session(&session.id, "independent same-profile evidence")
                .unwrap();
            rounds.push(crate::round_trace::RoundGuard::begin(&evidence.id));
            instances.push(PeerInstance {
                id: format!("instance-{index}"),
                definition_id: definition.identifier.clone(),
                execution_id: new_id(),
                evidence_session: evidence.id,
                definition: definition.clone(),
                prompt: "offline".into(),
                tool_names: vec!["read".into()],
                status: PeerInstanceStatus::Idle,
                wake_sequence: 1,
                delivered_sequence: 0,
                model_calls: 0,
            });
        }
        let service = PeerStore::open(store.clone()).unwrap();
        let (run, lease) = service
            .create(
                &session,
                "Preserve exact original receipts",
                ToolScope::Computer,
                instances,
                Some("instance-0"),
            )
            .unwrap();
        let started = service.start_turn(&run.id, "instance-0").unwrap();
        let member = &started.instances["instance-0"];
        let evidence = store
            .get_session(&member.evidence_session)
            .unwrap()
            .unwrap();
        crate::skill_selection::freeze_agent(&registry, &evidence, &member.definition_id).unwrap();
        let context =
            PeerContext::new(service.clone(), &started, member, registry.clone()).unwrap();
        Self {
            root,
            store,
            registry,
            service,
            session,
            run,
            context,
            rounds,
            lease: Some(lease),
        }
    }
    fn db(&self) -> FsDb {
        FsDb::open(self.store.root()).unwrap()
    }
    fn read(&self) -> PeerRun {
        self.service.read(&self.session.id, &self.run.id).unwrap()
    }
    fn caller(&self) -> PeerPruningCaller {
        PeerPruningCaller {
            run_id: self.run.id.clone(),
            root_session: self.session.id.clone(),
            instance_id: self.context.instance_id.clone(),
            agent_id: self.context.agent_id.clone(),
            evidence_session: self.context.session_id.clone(),
            root_round: crate::round_trace::execution_id(&self.session.id).unwrap(),
            member_round: crate::round_trace::execution_id(&self.context.session_id).unwrap(),
        }
    }
    fn host(&self) -> PeerPruningHost {
        PeerPruningHost::capture(
            &self.context,
            self.store.clone(),
            self.registry.clone(),
            &self.context.agent_id,
            &self.context.session_id,
        )
        .unwrap()
        .unwrap()
    }
    fn claim(
        &self,
        host: &PeerPruningHost,
        provider: &dyn LlmProvider,
    ) -> (PeerPruningClaim, ChatRequest) {
        let projection = ProjectionStore::open(&self.store).unwrap();
        let candidate = digest(&"offline exact candidate").unwrap();
        let original = projection
            .claim(
                &self.context.session_id,
                projection.read(&self.context.session_id).unwrap().revision,
                &self.run.id,
                &candidate,
                "fixture/pruning",
                4096,
                &ContextPruningLimits::default(),
                &self.session.id,
                1_000_000,
                0,
                crate::context_pruning::now_ms(),
            )
            .unwrap()
            .unwrap();
        let mut request =
            ChatRequest::new("pruning", vec![ChatMessage::user("only this candidate")]);
        request.max_tokens = Some(128);
        let claim = host
            .prepare_claim(
                provider,
                &request,
                &original.id,
                original.revision,
                &candidate,
                4096,
                "fixture/pruning",
            )
            .unwrap();
        (claim, request)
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
    fn wake(&self) {
        self.service
            .member(
                &self.run.id,
                &self.context.session_id,
                &self.context.agent_id,
                &PeerMemberRequest {
                    request_id: new_id(),
                    expected_revision: self.read().revision,
                    command: PeerMemberCommand::Propose {
                        objective: "bounded next turn".into(),
                        acceptance: vec!["independent host evidence".into()],
                        dependencies: Vec::new(),
                        suggested_owner: None,
                    },
                },
            )
            .unwrap();
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        self.lease.take();
        self.rounds.clear();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn owner_epoch_is_durable_only_for_real_changes_and_new_original_reporter_turns() {
    let rig = Rig::new();
    let caller = rig.caller();
    let first = rig.service.capture_pruning_owner(&caller).unwrap().unwrap();
    let started = rig.read();
    let before = started.reporter_epoch.unwrap();
    let turn = &started.member_turns[&caller.instance_id];
    assert_eq!(first.reporter_epoch, before);
    assert_eq!(first.turn_id, turn.id);
    assert_eq!(turn.root_round.as_deref(), Some(caller.root_round.as_str()));
    assert_eq!(
        turn.member_round.as_deref(),
        Some(caller.member_round.as_str())
    );
    assert_eq!(
        first.execution_id,
        started.instances[&caller.instance_id].execution_id
    );
    assert_ne!(first.execution_id, started.id);
    rig.control(PeerControlCommand::SetReporter {
        instance_id: "instance-0".into(),
    });
    assert_eq!(rig.read().reporter_epoch, Some(before));
    rig.service.check_pruning_owner(&first).unwrap();
    rig.control(PeerControlCommand::SetReporter {
        instance_id: "instance-1".into(),
    });
    rig.control(PeerControlCommand::SetReporter {
        instance_id: "instance-0".into(),
    });
    assert_eq!(rig.read().reporter_epoch, Some(before + 2));
    assert!(rig.service.check_pruning_owner(&first).is_err());
    let second = rig.service.capture_pruning_owner(&caller).unwrap().unwrap();
    let reopened = PeerStore::open(Arc::new(Store::open(rig.store.root()).unwrap())).unwrap();
    let persisted = reopened.read(&rig.session.id, &rig.run.id).unwrap();
    assert_eq!(persisted.reporter_epoch, Some(second.reporter_epoch));
    assert_eq!(
        persisted.member_turns[&caller.instance_id].root_round,
        turn.root_round
    );
    assert_eq!(
        persisted.member_turns[&caller.instance_id].member_round,
        turn.member_round
    );
    assert_eq!(
        reopened.capture_pruning_owner(&caller).unwrap().unwrap(),
        second
    );
    rig.wake();
    let started = rig.read();
    rig.service
        .finish_turn_bound(&started, "instance-0", CompletionReason::Completed)
        .unwrap();
    rig.service.start_turn(&rig.run.id, "instance-0").unwrap();
    let next = rig.service.capture_pruning_owner(&caller).unwrap().unwrap();
    assert!(next.reporter_epoch > second.reporter_epoch);
    assert_ne!(next.turn_id, second.turn_id);
    assert_eq!(
        next.execution_id, second.execution_id,
        "member动作execution不被换成预算runId"
    );
    assert!(rig.service.check_pruning_owner(&second).is_err());
}

#[tokio::test]
async fn legacy_missing_epoch_or_round_stays_readable_but_never_gets_a_pruning_owner() {
    for missing in ["reporterEpoch", "rounds"] {
        let rig = Rig::new();
        let mut raw = serde_json::to_value(rig.read()).unwrap();
        if missing == "reporterEpoch" {
            raw.as_object_mut().unwrap().remove(missing);
        } else {
            let turn = raw["memberTurns"]["instance-0"].as_object_mut().unwrap();
            turn.remove("rootRound");
            turn.remove("memberRound");
        }
        rig.db().put("peer_runs", &rig.run.id, &raw).unwrap();
        assert!(rig
            .service
            .capture_pruning_owner(&rig.caller())
            .unwrap()
            .is_none());
        let before = rig.read();
        rig.control(PeerControlCommand::SetReporter {
            instance_id: "instance-1".into(),
        });
        rig.control(PeerControlCommand::SetReporter {
            instance_id: "instance-0".into(),
        });
        if missing == "reporterEpoch" {
            assert!(rig.read().reporter_epoch.is_none());
        }
        assert!(rig
            .service
            .capture_pruning_owner(&rig.caller())
            .unwrap()
            .is_none());
        assert_eq!(rig.read().model_calls, before.model_calls);
    }
}

#[tokio::test]
async fn persisted_half_round_owner_is_corrupt_not_a_legacy_or_recoverable_owner() {
    for missing in ["rootRound", "memberRound"] {
        let rig = Rig::new();
        let mut raw = serde_json::to_value(rig.read()).unwrap();
        raw["memberTurns"]["instance-0"]
            .as_object_mut()
            .unwrap()
            .remove(missing);
        rig.db().put("peer_runs", &rig.run.id, &raw).unwrap();
        let reopened = PeerStore::open(Arc::new(Store::open(rig.store.root()).unwrap())).unwrap();
        assert!(reopened.read(&rig.session.id, &rig.run.id).is_err());
        assert!(reopened.capture_pruning_owner(&rig.caller()).is_err());
    }
}

#[tokio::test]
async fn original_common_claim_mismatch_and_final_peer_rename_rejection_never_consume_a_second_claim(
) {
    let rig = Rig::new();
    let provider = Capture {
        calls: AtomicUsize::new(0),
    };
    crate::peer::CURRENT
        .scope(rig.context.clone(), async {
            let host = rig.host();
            let (claim, _) = rig.claim(&host, &provider);
            assert!(
                rig.service
                    .reserve_instruction_model(
                        &rig.run.id,
                        "instance-0",
                        claim.id(),
                        claim.reserved_tokens(),
                        claim.model(),
                        claim.request_fingerprint()
                    )
                    .is_err(),
                "同ID的pruning共同预留不能改签静态指令用途"
            );
            for field in [
                "id",
                "candidateDigest",
                "model",
                "reservedTokens",
                "projectionRevision",
            ] {
                let mut changed = serde_json::to_value(&claim).unwrap();
                changed[field] = match field {
                    "reservedTokens" => json!(4095),
                    "projectionRevision" => json!(claim.projection_revision() + 1),
                    "model" => json!("fixture/other"),
                    "candidateDigest" => json!("b".repeat(64)),
                    _ => json!(new_id()),
                };
                let changed: PeerPruningClaim = serde_json::from_value(changed).unwrap();
                assert!(
                    rig.service
                        .reserve_pruning_model_checked(&changed, &|| Ok(()))
                        .is_err(),
                    "{field}"
                );
                assert_eq!((rig.read().model_calls, rig.read().reserved_tokens), (0, 0));
            }
            let checks = AtomicUsize::new(0);
            let final_tmp = std::sync::atomic::AtomicBool::new(false);
            let before = serde_json::to_value(rig.read()).unwrap();
            assert!(rig
                .service
                .reserve_pruning_model_checked(&claim, &|| {
                    if checks.fetch_add(1, Ordering::SeqCst) > 0 {
                        let tmp =
                            std::fs::read_dir(PathBuf::from(rig.store.root()).join("peer_runs"))?
                                .filter_map(|entry| entry.ok())
                                .any(|entry| {
                                    entry
                                        .path()
                                        .extension()
                                        .is_some_and(|extension| extension == "tmp")
                                });
                        final_tmp.store(tmp, Ordering::Release);
                        anyhow::bail!("真正peer临时文件sync之后撤权");
                    }
                    Ok(())
                })
                .is_err());
            assert!(final_tmp.load(Ordering::Acquire));
            assert_eq!(serde_json::to_value(rig.read()).unwrap(), before);
            let common: serde_json::Value = rig
                .db()
                .get("context_governance_roots", &digest(&rig.run.id).unwrap())
                .unwrap()
                .unwrap();
            assert!(common["reservations"][0]["actual_tokens"].is_null());
            assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
        })
        .await;
}

#[tokio::test]
async fn true_provider_receipt_cannot_use_numeric_ordinary_settlement_or_be_relabelled_after_reopen(
) {
    let rig = Rig::new();
    let provider = Capture {
        calls: AtomicUsize::new(0),
    };
    crate::peer::CURRENT
        .scope(rig.context.clone(), async {
            let host = rig.host();
            let (claim, request) = rig.claim(&host, &provider);
            let receipt = host
                .chat_checked(
                    &provider,
                    request,
                    claim.id(),
                    claim.projection_revision(),
                    claim.candidate_digest(),
                    claim.reserved_tokens(),
                    claim.model(),
                    tokio::time::Instant::now() + std::time::Duration::from_secs(5),
                    || Ok(()),
                )
                .await
                .unwrap();
            assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
            assert_eq!(receipt.tokens(), (5, 3));
            let run = rig.read();
            let attempt = &run.model_attempts[claim.id()];
            assert_eq!(attempt.purpose, PeerModelPurpose::ContextPruning);
            assert_eq!(attempt.pruning_claim.as_ref(), Some(&claim));
            let ordinary = PeerModelClaim {
                id: claim.id().into(),
                run_id: rig.run.id.clone(),
                instance_id: "instance-0".into(),
                reserved_tokens: claim.reserved_tokens(),
                model: claim.model().into(),
                request_fingerprint: claim.request_fingerprint().into(),
            };
            assert!(rig.service.settle_model(&ordinary, 5, 3).is_err());
            let reopened =
                PeerStore::open(Arc::new(Store::open(rig.store.root()).unwrap())).unwrap();
            reopened
                .settle_pruning_model(receipt.claim(), receipt.usage())
                .unwrap();
            assert_eq!(rig.store.usage_recent(&rig.session.id, 64).len(), 1);
            for fault in ["purpose", "pruningClaim", "usedWithoutLogs"] {
                let mut raw = serde_json::to_value(&run).unwrap();
                match fault {
                    "purpose" => {
                        raw["modelAttempts"][claim.id()]["purpose"] = json!("instruction_memory")
                    }
                    "pruningClaim" => {
                        raw["modelAttempts"][claim.id()]
                            .as_object_mut()
                            .unwrap()
                            .remove("pruningClaim");
                    }
                    _ => {
                        let changed = PathBuf::from(rig.store.root())
                            .join("usage")
                            .join(format!("{}.jsonl", rig.context.session_id));
                        std::fs::write(changed, b"").unwrap();
                    }
                }
                rig.db().put("peer_runs", &rig.run.id, &raw).unwrap();
                assert!(
                    reopened.read(&rig.session.id, &rig.run.id).is_err(),
                    "{fault}不能由序列化旧记录推成可恢复"
                );
            }
        })
        .await;
}

#[tokio::test]
async fn raw_same_amount_text_or_duplicate_logs_never_replace_a_real_usage_proof() {
    for fault in ["wrongRoot", "duplicate"] {
        let rig = Rig::new();
        let provider = Capture {
            calls: AtomicUsize::new(0),
        };
        crate::peer::CURRENT.scope(rig.context.clone(), async {
            let host = rig.host(); let (claim, _) = rig.claim(&host, &provider);
            rig.service.reserve_pruning_model_checked(&claim, &|| Ok(())).unwrap();
            let entry = json!({"id":claim.id(),"runId":if fault == "wrongRoot" { "different-root" } else { &rig.run.id },
                "instanceId":"instance-0","kind":"context_pruning","model":"fixture/pruning","promptTokens":5,"completionTokens":3});
            for session in [&rig.session.id, &rig.context.session_id] {
                rig.db().append_line_durable("usage", session, &entry).unwrap();
                if fault == "duplicate" { rig.db().append_line_durable("usage", session, &entry).unwrap(); }
            }
            let mut forged = serde_json::to_value(rig.read()).unwrap();
            forged["modelAttempts"][claim.id()]["usage"] = json!({"input":5,"output":3,"usageDurable":true});
            forged["knownTokens"] = json!(8); forged["reservedTokens"] = json!(0);
            rig.db().put("peer_runs", &rig.run.id, &forged).unwrap();
            assert!(rig.service.read(&rig.session.id, &rig.run.id).is_err());
            assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
        }).await;
    }
}

#[tokio::test]
async fn full_peer_capacity_version_exhaustion_and_reporter_epoch_exhaustion_do_not_partially_reserve(
) {
    for fault in [
        "version",
        "memberCalls",
        "rootTokens",
        "snapshotBytes",
        "reporterEpoch",
    ] {
        let rig = Rig::new();
        let provider = Capture {
            calls: AtomicUsize::new(0),
        };
        crate::peer::CURRENT
            .scope(rig.context.clone(), async {
                let host = rig.host();
                let (claim, _) = rig.claim(&host, &provider);
                let mut state = rig.read();
                match fault {
                    "version" => state.revision = u64::MAX,
                    "memberCalls" => {
                        state.instances.get_mut("instance-0").unwrap().model_calls =
                            crate::peer::MAX_MEMBER_CALLS;
                        state.model_calls = crate::peer::MAX_MEMBER_CALLS;
                    }
                    "rootTokens" => state.reserved_tokens = 262_144,
                    "snapshotBytes" => {
                        // 各字段仍合法，只有增加完整pruningClaim后才超过既有快照上限；不清旧证据继续。
                        state.instances.get_mut("instance-0").unwrap().prompt =
                            "x".repeat(128 * 1024);
                        state.instances.get_mut("instance-1").unwrap().prompt =
                            "y".repeat(128 * 1024);
                        for index in 0..200 {
                            state
                                .blockers
                                .push(format!("{index:03}{}", "z".repeat(2045)));
                        }
                        // 大而合法的旧任务描述是保留证据，不得因新claim静默裁掉。
                        for index in 0..100 {
                            let mut task = state.tasks.values().next().unwrap().clone();
                            task.id = new_id();
                            task.proposed_by = Some("instance-0".into());
                            task.objective = format!("{index:03}{}", "q".repeat(4000));
                            task.acceptance = vec!["a".repeat(1024); 8];
                            state.tasks.insert(task.id.clone(), task);
                        }
                        let target = crate::peer::MAX_RUN_BYTES - 128;
                        let tasks: Vec<_> = state.tasks.keys().cloned().collect();
                        for task in tasks {
                            while state.tasks[&task].acceptance.len() < 16 {
                                let remaining = target
                                    .saturating_sub(serde_json::to_vec(&state).unwrap().len());
                                if remaining <= 3 {
                                    break;
                                }
                                state
                                    .tasks
                                    .get_mut(&task)
                                    .unwrap()
                                    .acceptance
                                    .push("p".repeat((remaining - 3).min(1024)));
                            }
                        }
                        let bytes = serde_json::to_vec(&state).unwrap().len();
                        assert!(
                            bytes <= target && bytes >= target - 3,
                            "夹具应恰好接近旧快照硬上限"
                        );
                    }
                    _ => state.reporter_epoch = Some(u64::MAX),
                }
                state.validate().unwrap();
                rig.db()
                    .put_durable("peer_runs", &state.id, &state)
                    .unwrap();
                let before = std::fs::read(
                    PathBuf::from(rig.store.root())
                        .join("peer_runs")
                        .join(format!("{}.json", state.id)),
                )
                .unwrap();
                if fault == "reporterEpoch" {
                    let error = rig
                        .service
                        .control(
                            &rig.session.id,
                            &rig.run.id,
                            &PeerControlRequest {
                                expected_revision: state.revision,
                                command: PeerControlCommand::SetReporter {
                                    instance_id: "instance-1".into(),
                                },
                            },
                        )
                        .unwrap_err();
                    assert!(!error.is::<crate::tools::ModelUsageCommitUnconfirmed>());
                } else {
                    assert!(
                        rig.service
                            .reserve_pruning_model_checked(&claim, &|| Ok(()))
                            .is_err(),
                        "{fault}"
                    );
                }
                assert_eq!(
                    std::fs::read(
                        PathBuf::from(rig.store.root())
                            .join("peer_runs")
                            .join(format!("{}.json", state.id))
                    )
                    .unwrap(),
                    before
                );
                let common: serde_json::Value = rig
                    .db()
                    .get("context_governance_roots", &digest(&rig.run.id).unwrap())
                    .unwrap()
                    .unwrap();
                assert_eq!(common["reservations"].as_array().unwrap().len(), 1);
                assert!(common["reservations"][0]["actual_tokens"].is_null());
                assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
            })
            .await;
    }
}

#[tokio::test]
async fn unknown_original_governance_blocks_ordinary_model_and_new_root_without_refund() {
    for fees_known in [false, true] {
        let mut rig = Rig::new();
        let provider = Capture {
            calls: AtomicUsize::new(0),
        };
        crate::peer::CURRENT
            .scope(rig.context.clone(), async {
                let host = rig.host();
                let (claim, request) = rig.claim(&host, &provider);
                if fees_known {
                    host.chat_checked(
                        &provider,
                        request,
                        claim.id(),
                        claim.projection_revision(),
                        claim.candidate_digest(),
                        claim.reserved_tokens(),
                        claim.model(),
                        tokio::time::Instant::now() + std::time::Duration::from_secs(5),
                        || Ok(()),
                    )
                    .await
                    .unwrap();
                } else {
                    rig.service
                        .reserve_pruning_model_checked(&claim, &|| Ok(()))
                        .unwrap();
                }
                assert!(rig
                    .service
                    .reserve_model(&rig.run.id, "instance-0", 2048, "business", &"a".repeat(64))
                    .is_err());
                assert!(
                    rig.service
                        .reserve_instruction_model(
                            &rig.run.id,
                            "instance-0",
                            &new_id(),
                            2048,
                            "fixture/instruction",
                            &"c".repeat(64)
                        )
                        .is_err(),
                    "不能改用静态指令用途越过原pruning未知"
                );
                let before = rig.read();
                assert_eq!(before.model_calls, 1);
                assert_eq!(
                    (before.reserved_tokens, before.known_tokens),
                    if fees_known { (0, 8) } else { (4096, 0) }
                );
                rig.control(PeerControlCommand::StopRun);
                rig.lease.take(); // 回收真实宿主后仍不能靠cancel重开或转交给新根。
                let instances = rig.run.instances.values().cloned().collect();
                assert!(rig
                    .service
                    .create(
                        &rig.session,
                        "不得用新根补证",
                        ToolScope::Computer,
                        instances,
                        None
                    )
                    .is_err());
                assert_eq!(
                    (rig.read().model_calls, rig.read().reserved_tokens),
                    (before.model_calls, before.reserved_tokens)
                );
                assert_eq!(
                    provider.calls.load(Ordering::SeqCst),
                    usize::from(fees_known)
                );
            })
            .await;
    }
}

#[tokio::test]
async fn known_receipt_accounting_unwind_or_drop_closes_original_root_without_refunding() {
    let rig = Rig::new();
    let provider = Capture {
        calls: AtomicUsize::new(0),
    };
    crate::peer::CURRENT
        .scope(rig.context.clone(), async {
            let host = rig.host();
            let (claim, _) = rig.claim(&host, &provider);
            rig.service
                .reserve_pruning_model_checked(&claim, &|| Ok(()))
                .unwrap();
            let before = rig.read();
            // 表示同次真实返回已进入记账段、随后宿主unwind；不构造可用receipt、不伪造usage。
            let pending = KnownReceiptAccounting::new(&rig.context);
            drop(pending);
            assert!(rig.service.model_usage_unconfirmed(&rig.run.id));
            assert!(rig.service.session_model_usage_unconfirmed(&rig.session.id));
            assert_eq!(
                (
                    rig.read().model_calls,
                    rig.read().known_tokens,
                    rig.read().reserved_tokens
                ),
                (
                    before.model_calls,
                    before.known_tokens,
                    before.reserved_tokens
                )
            );
            assert!(rig
                .service
                .reserve_model(&rig.run.id, "instance-0", 2048, "business", &"a".repeat(64))
                .is_err());
            assert!(rig.store.usage_recent(&rig.session.id, 64).is_empty());
        })
        .await;
}

#[tokio::test]
async fn reporter_aba_after_known_response_and_finish_cannot_publish_old_summary_at_conclude() {
    let rig = Rig::new();
    let started = rig.read();
    rig.service
        .finish_turn_bound(&started, "instance-0", CompletionReason::Completed)
        .unwrap();
    rig.control(PeerControlCommand::SetReporter {
        instance_id: "instance-0".into(),
    });
    let original = rig.service.prepare_reporter(&rig.run.id).unwrap();
    rig.service.check_reporter_bound(&original).unwrap();
    let basis = crate::peer::report_digest(&original).unwrap();
    rig.service.finish_reporter_bound(&original).unwrap();
    rig.control(PeerControlCommand::SetReporter {
        instance_id: "instance-1".into(),
    });
    rig.control(PeerControlCommand::SetReporter {
        instance_id: "instance-0".into(),
    });
    let current = rig.read();
    assert_eq!(
        crate::peer::report_digest(&current).unwrap(),
        basis,
        "公开任务和reporter文案可以完全相同；代际仍须单独核验"
    );
    let concluded = rig
        .service
        .conclude_reporter_bound(
            &rig.run.id,
            Some(crate::peer::PeerReportDraft {
                basis_digest: basis,
                text: "STALE-REPORTER-ABA-SUMMARY".into(),
            }),
            Some(&original),
        )
        .unwrap();
    assert!(!concluded
        .report
        .as_deref()
        .unwrap()
        .contains("STALE-REPORTER-ABA-SUMMARY"));
    assert_eq!(concluded.reporter, original.reporter);
    assert!(concluded.reporter_epoch > original.reporter_epoch);
}

#[tokio::test]
async fn missing_bound_reporter_snapshot_never_promotes_model_wording_to_a_report() {
    let rig = Rig::new();
    let basis = crate::peer::report_digest(&rig.read()).unwrap();
    let concluded = rig
        .service
        .conclude_reporter_bound(
            &rig.run.id,
            Some(crate::peer::PeerReportDraft {
                basis_digest: basis,
                text: "MISSING-OWNER-MODEL-WORDING".into(),
            }),
            None,
        )
        .unwrap();
    assert!(!concluded
        .report
        .as_deref()
        .unwrap()
        .contains("MISSING-OWNER-MODEL-WORDING"));
    assert!(concluded
        .report
        .as_deref()
        .unwrap()
        .contains("平级任务宿主状态"));
}

#[tokio::test]
async fn raw_settled_common_marker_and_same_amount_logs_cannot_unlock_calls_without_original_peer_receipt(
) {
    let mut rig = Rig::new();
    let provider = Capture {
        calls: AtomicUsize::new(0),
    };
    crate::peer::CURRENT.scope(rig.context.clone(), async {
        let host = rig.host(); let (claim, _) = rig.claim(&host, &provider);
        let key = digest(&rig.run.id).unwrap(); let mut common: serde_json::Value = rig.db().get("context_governance_roots", &key).unwrap().unwrap();
        common["reservations"][0]["actual_tokens"] = json!(8);
        rig.db().put_durable("context_governance_roots", &key, &common).unwrap();
        let entry = json!({"id":claim.id(),"runId":rig.run.id,"instanceId":"instance-0","kind":"context_pruning",
            "model":"fixture/pruning","promptTokens":5,"completionTokens":3});
        for session in [&rig.session.id, &rig.context.session_id] { rig.db().append_line_durable("usage", session, &entry).unwrap(); }
        assert!(rig.service.reserve_model(&rig.run.id, "instance-0", 2048, "business", &"a".repeat(64)).is_err());
        rig.control(PeerControlCommand::StopRun); rig.lease.take();
        assert!(rig.service.create(&rig.session, "不可补造已知治理", ToolScope::Computer,
            rig.run.instances.values().cloned().collect(), None).is_err());
        assert_eq!((rig.read().model_calls, rig.read().known_tokens, rig.read().reserved_tokens), (0, 0, 0));
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    }).await;
}

#[tokio::test]
async fn fully_finalized_same_attempt_receipt_allows_next_ordinary_admission_without_double_charging(
) {
    let rig = Rig::new();
    let provider = Capture {
        calls: AtomicUsize::new(0),
    };
    crate::peer::CURRENT
        .scope(rig.context.clone(), async {
            let host = rig.host();
            let projection = ProjectionStore::open(&rig.store).unwrap();
            let catalog = crate::context_pruning::Catalog {
                session: rig.context.session_id.clone(),
                fragments: Vec::new(),
            };
            let candidate = digest(&"exact finalized receipt").unwrap();
            let reserved = 4096;
            let original = projection
                .claim(
                    &catalog.session,
                    projection.read(&catalog.session).unwrap().revision,
                    &rig.run.id,
                    &candidate,
                    "fixture/pruning",
                    reserved,
                    &ContextPruningLimits::default(),
                    &rig.session.id,
                    1_000_000,
                    0,
                    crate::context_pruning::now_ms(),
                )
                .unwrap()
                .unwrap();
            let mut request =
                ChatRequest::new("pruning", vec![ChatMessage::user("only this candidate")]);
            request.max_tokens = Some(128);
            let receipt = host
                .chat_checked(
                    &provider,
                    request,
                    &original.id,
                    original.revision,
                    &candidate,
                    reserved,
                    "fixture/pruning",
                    tokio::time::Instant::now() + std::time::Duration::from_secs(5),
                    || Ok(()),
                )
                .await
                .unwrap();
            projection
                .finish_peer_checked(&catalog, &original, None, Some(&receipt), &|| host.check())
                .unwrap();
            let admitted = rig
                .service
                .reserve_model(&rig.run.id, "instance-0", 2048, "business", &"a".repeat(64))
                .unwrap();
            assert_ne!(admitted.id, receipt.claim().id());
            assert_eq!(
                (
                    rig.read().model_calls,
                    rig.read().known_tokens,
                    rig.read().reserved_tokens
                ),
                (2, 8, 2048)
            );
            assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
            for session in [&rig.session.id, &rig.context.session_id] {
                let entries = rig.store.usage_recent(session, 64);
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0]["id"], receipt.claim().id());
                assert_eq!(entries[0]["kind"], "context_pruning");
            }
        })
        .await;
}

#[tokio::test]
async fn visible_root_marker_with_unconfirmed_commit_closes_peer_new_run_without_erasing_known_costs(
) {
    let mut rig = Rig::new();
    let provider = Capture {
        calls: AtomicUsize::new(0),
    };
    crate::peer::CURRENT
        .scope(rig.context.clone(), async {
            let host = rig.host();
            let (claim, request) = rig.claim(&host, &provider);
            host.chat_checked(
                &provider,
                request,
                claim.id(),
                claim.projection_revision(),
                claim.candidate_digest(),
                claim.reserved_tokens(),
                claim.model(),
                tokio::time::Instant::now() + std::time::Duration::from_secs(5),
                || Ok(()),
            )
            .await
            .unwrap();
            let key = digest(&rig.run.id).unwrap();
            let mut common: serde_json::Value = rig
                .db()
                .get("context_governance_roots", &key)
                .unwrap()
                .unwrap();
            common["reservations"][0]["actual_tokens"] = json!(8);
            rig.db()
                .put_durable("context_governance_roots", &key, &common)
                .unwrap();
            // 宿主故障注入：模拟共同根rename可见而sync回执未知；不补provider或伪造usage。
            rig.service
                .halt_pruning_commit_unconfirmed_bound(&rig.run.id, &rig.session.id)
                .unwrap();
            assert!(!rig.service.model_usage_unconfirmed(&rig.run.id));
            assert!(!rig.service.session_model_usage_unconfirmed(&rig.session.id));
            assert!(rig
                .service
                .reserve_model(&rig.run.id, "instance-0", 2048, "business", &"a".repeat(64))
                .is_err());
            rig.lease.take();
            assert!(rig
                .service
                .create(
                    &rig.session,
                    "不以可见但未确认根结算重开",
                    ToolScope::Computer,
                    rig.run.instances.values().cloned().collect(),
                    None
                )
                .is_err());
            assert_eq!(
                (
                    rig.read().model_calls,
                    rig.read().known_tokens,
                    rig.read().reserved_tokens
                ),
                (1, 8, 0)
            );
            assert_eq!(rig.store.usage_recent(&rig.session.id, 64).len(), 1);
            assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        })
        .await;
}

#[tokio::test]
async fn corrupted_current_root_cannot_redirect_bound_settlement_or_cancel_an_unrelated_round() {
    let rig = Rig::new();
    let unrelated = new_id();
    let _unrelated = crate::round_trace::RoundGuard::begin(&unrelated);
    let claim = rig
        .service
        .reserve_model(&rig.run.id, "instance-0", 2048, "business", &"a".repeat(64))
        .unwrap();
    let mut corrupted = rig.read();
    corrupted.session_id = unrelated.clone();
    rig.db()
        .put_durable("peer_runs", &rig.run.id, &corrupted)
        .unwrap();
    // 仅测试拒绝错误绑定，不签发pruning proof或伪造可用receipt。
    let error = rig
        .service
        .settle_model_response(&claim, &rig.session.id, 5, 3)
        .unwrap_err();
    assert!(error.is::<crate::tools::ModelUsageCommitUnconfirmed>());
    assert!(rig.service.session_model_usage_unconfirmed(&rig.session.id));
    assert!(!rig.service.session_model_usage_unconfirmed(&unrelated));
    assert!(crate::round_trace::is_cancelled(&rig.session.id));
    assert!(crate::round_trace::is_running(&unrelated));
    assert!(!crate::round_trace::is_cancelled(&unrelated));
    let stored: PeerRun = rig.db().get("peer_runs", &rig.run.id).unwrap().unwrap();
    assert_eq!(
        (
            stored.model_calls,
            stored.known_tokens,
            stored.reserved_tokens
        ),
        (1, 0, 2048)
    );
    assert!(rig.store.usage_recent(&rig.session.id, 64).is_empty());
    assert!(rig.store.usage_recent(&unrelated, 64).is_empty());
}
