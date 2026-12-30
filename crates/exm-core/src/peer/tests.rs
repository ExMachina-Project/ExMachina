//! 未执行的本地安全夹具；脚本provider只检查调用/隐私边界，不替代真实模型验收。
use super::*;
use crate::{
    execution_actions::{ActionEffect, ActionGuard, CURRENT_NODE},
    fsdb::FsDb,
    provider::{ChatMessage, ChatRequest, ChatResponse, LlmProvider, StreamDelta},
    store::Store,
    types::*,
};
use serde_json::json;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Barrier,
    },
};

struct Rig {
    root: PathBuf,
    store: Arc<Store>,
    registry: Arc<crate::registry::LocalRegistry>,
    service: Arc<PeerStore>,
    session: Session,
    run: PeerRun,
    lease: Option<PeerLiveLease>,
}
fn meta(id: &str, kind: GroupType) -> GroupMeta {
    serde_json::from_value(json!({"id":id,"name":id,"groupType":kind,"createdAt":now_iso()}))
        .unwrap()
}
fn definition(id: &str) -> AgentDefinition {
    serde_json::from_value(json!({"identifier":id,"name":id,"domain":"review","tier":"unit","description":"fixture","tools":["read"]})).unwrap()
}
fn instances(store: &Store, session: &Session) -> Vec<PeerInstance> {
    (0..2)
        .map(|index| {
            let evidence = store
                .create_child_session(&session.id, "peer evidence")
                .unwrap();
            PeerInstance {
                id: format!("instance-{index}"),
                definition_id: "same-profile".into(),
                execution_id: new_id(),
                evidence_session: evidence.id,
                definition: definition("same-profile"),
                prompt: format!("PRIVATE-PROMPT-{index}"),
                tool_names: vec!["read".into(), "peer".into()],
                status: PeerInstanceStatus::Idle,
                wake_sequence: 1,
                delivered_sequence: 0,
                model_calls: 0,
            }
        })
        .collect()
}
impl Rig {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("exm-peer-fixture-{}", new_id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        let store = Arc::new(Store::open(root.join("store")).unwrap());
        let registry =
            Arc::new(crate::registry::LocalRegistry::new(root.join("entities")).unwrap());
        registry
            .create_peer_group(
                Some("peer-fixture".into()),
                "peer-fixture",
                "fixture",
                vec![definition("same-profile"), definition("other")],
                &Default::default(),
            )
            .unwrap();
        let workspace = root
            .join("project")
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let session = store
            .create_typed_session(
                "peer root",
                "peer-fixture",
                Some(workspace),
                None,
                Some(meta("peer-fixture", GroupType::Peer)),
            )
            .unwrap();
        let service = PeerStore::open(store.clone()).unwrap();
        let (run, lease) = service
            .create(
                &session,
                "Respect the original user constraint",
                ToolScope::Computer,
                instances(&store, &session),
                None,
            )
            .unwrap();
        Self {
            root,
            store,
            registry,
            service,
            session,
            run,
            lease: Some(lease),
        }
    }
    fn read(&self) -> PeerRun {
        self.service.read(&self.session.id, &self.run.id).unwrap()
    }
    fn start(&self, instance: &str) {
        self.service.start_turn(&self.run.id, instance).unwrap();
    }
    fn member(&self, instance: &str, command: PeerMemberCommand) -> anyhow::Result<PeerReceipt> {
        let run = self.read();
        let actor = &run.instances[instance];
        self.service.member(
            &run.id,
            &actor.evidence_session,
            &actor.definition_id,
            &PeerMemberRequest {
                expected_revision: run.revision,
                request_id: new_id(),
                command,
            },
        )
    }
    fn claim(&self, instance: &str) -> String {
        let run = self.read();
        let task = run
            .tasks
            .values()
            .find(|task| task.status == PeerTaskStatus::Ready)
            .unwrap();
        let id = task.id.clone();
        self.member(
            instance,
            PeerMemberCommand::Claim {
                task_id: id.clone(),
                expected_task_revision: task.revision,
            },
        )
        .unwrap();
        id
    }
    fn control(&self, command: PeerControlCommand) -> anyhow::Result<PeerRun> {
        self.service.control(
            &self.session.id,
            &self.run.id,
            &PeerControlRequest {
                expected_revision: self.read().revision,
                command,
            },
        )
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        self.lease.take();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn legacy_group_and_explicit_peer_validation_matrix() {
    let legacy: GroupMeta = serde_json::from_value(
        json!({"id":"legacy","name":"old","primary":"lead","createdAt":"old"}),
    )
    .unwrap();
    assert_eq!(legacy.group_type, GroupType::Hierarchical);
    assert!(serde_json::from_value::<GroupMeta>(
        json!({"id":"bad","name":"bad","groupType":"future","createdAt":"old"})
    )
    .is_err());
    let members = vec![definition("a"), definition("b")];
    let mut peer = meta("new", GroupType::Peer);
    assert!(peer.validate_members(&members).is_ok());
    assert!(peer.validate_members(&members[..1]).is_err());
    peer.primary = Some("a".into());
    assert!(peer.validate_members(&members).is_err());
    peer.primary = None;
    peer.builtin = true;
    assert!(peer.validate_members(&members).is_err());
    peer.builtin = false;
    peer.self_optimize = Some(true);
    assert!(peer.validate_members(&members).is_err());
}

#[test]
fn corrupt_session_blocks_conversion_before_freezing_any_session() {
    let rig = Rig::new();
    let legacy = rig.store.create_session("legacy", "old-group").unwrap();
    let db = FsDb::open(rig.store.root()).unwrap();
    db.put("sessions", "corrupt-unrelated", &json!({"id":"incomplete"}))
        .unwrap();
    assert!(rig
        .store
        .freeze_group_session_semantics(&meta("old-group", GroupType::Hierarchical))
        .is_err());
    assert!(rig
        .store
        .get_session(&legacy.id)
        .unwrap()
        .unwrap()
        .group_snapshot
        .is_none());
}

#[test]
fn barrier_claim_has_exactly_one_winner_across_store_handles() {
    let rig = Rig::new();
    rig.start("instance-0");
    rig.start("instance-1");
    let run = rig.read();
    let task = run.tasks.values().next().unwrap();
    let barrier = Arc::new(Barrier::new(3));
    let joins: Vec<_> = run
        .instances
        .values()
        .map(|member| {
            let service =
                PeerStore::open(Arc::new(Store::open(rig.store.root()).unwrap())).unwrap();
            let (member, run_id, barrier) = (member.clone(), run.id.clone(), barrier.clone());
            let request = PeerMemberRequest {
                expected_revision: run.revision,
                request_id: new_id(),
                command: PeerMemberCommand::Claim {
                    task_id: task.id.clone(),
                    expected_task_revision: task.revision,
                },
            };
            std::thread::spawn(move || {
                barrier.wait();
                service.member(
                    &run_id,
                    &member.evidence_session,
                    &member.definition_id,
                    &request,
                )
            })
        })
        .collect();
    barrier.wait();
    let results: Vec<_> = joins.into_iter().map(|join| join.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert!(results
        .iter()
        .filter_map(|result| result.as_ref().err())
        .all(|error| error.is::<PeerConflict>()));
    assert_eq!(
        rig.read()
            .tasks
            .values()
            .filter(|task| task.owner.is_some())
            .count(),
        1
    );
}

#[test]
fn member_replay_is_idempotent_but_forged_actor_and_cross_root_are_rejected() {
    let rig = Rig::new();
    rig.start("instance-0");
    let run = rig.read();
    let member = &run.instances["instance-0"];
    let request = PeerMemberRequest {
        expected_revision: run.revision,
        request_id: new_id(),
        command: PeerMemberCommand::Propose {
            objective: "one bounded item".into(),
            acceptance: vec!["real artifact".into()],
            dependencies: vec![],
            suggested_owner: None,
        },
    };
    let first = rig
        .service
        .member(
            &run.id,
            &member.evidence_session,
            &member.definition_id,
            &request,
        )
        .unwrap();
    let second = rig
        .service
        .member(
            &run.id,
            &member.evidence_session,
            &member.definition_id,
            &request,
        )
        .unwrap();
    assert_eq!(first.revision, second.revision);
    assert_eq!(rig.read().tasks.len(), 2);
    assert!(rig
        .service
        .member(
            &run.id,
            &member.evidence_session,
            "forged-definition",
            &request
        )
        .is_err());
    assert!(rig
        .service
        .member(&run.id, &rig.session.id, &member.definition_id, &request)
        .is_err());
    assert!(rig
        .service
        .read("another-session", &run.id)
        .unwrap_err()
        .is::<PeerNotFound>());
    let mut forged = serde_json::to_value(&request).unwrap();
    forged["actor"] = json!("instance-1");
    assert!(serde_json::from_value::<PeerMemberRequest>(forged).is_err());
    let mut wrong_project = run.clone();
    wrong_project.workspace.push_str("-other");
    FsDb::open(rig.store.root())
        .unwrap()
        .put("peer_runs", &run.id, &wrong_project)
        .unwrap();
    assert!(rig.service.read(&rig.session.id, &run.id).is_err());
}

#[test]
fn transfer_requires_receiver_and_prevents_old_owner_tools() {
    let rig = Rig::new();
    rig.start("instance-0");
    rig.start("instance-1");
    let task = rig.claim("instance-0");
    rig.member(
        "instance-0",
        PeerMemberCommand::Transfer {
            task_id: task.clone(),
            expected_task_revision: rig.read().tasks[&task].revision,
            to_instance: "instance-1".into(),
        },
    )
    .unwrap();
    let proposed = rig.read();
    let first = &proposed.instances["instance-0"];
    assert!(rig
        .service
        .begin_tool(
            &proposed.id,
            &first.evidence_session,
            &first.definition_id,
            false
        )
        .is_err());
    let command = PeerMemberCommand::AcceptTransfer {
        task_id: task.clone(),
        expected_task_revision: proposed.tasks[&task].revision,
    };
    assert!(rig.member("instance-0", command.clone()).is_err());
    rig.member("instance-1", command.clone()).unwrap();
    assert_eq!(rig.read().tasks[&task].owner.as_deref(), Some("instance-1"));
    assert!(rig.member("instance-1", command).is_err());
    assert!(rig
        .service
        .begin_tool(
            &proposed.id,
            &first.evidence_session,
            &first.definition_id,
            false
        )
        .is_err());
}

#[test]
fn malformed_dependency_cycle_and_model_done_are_not_valid_snapshots() {
    let rig = Rig::new();
    let mut run = rig.read();
    let initial = run.tasks.keys().next().unwrap().clone();
    run.tasks
        .get_mut(&initial)
        .unwrap()
        .dependencies
        .push(initial.clone());
    assert!(run.validate().is_err());
    let mut run = rig.read();
    run.tasks.get_mut(&initial).unwrap().status = PeerTaskStatus::Done;
    assert!(run.validate().is_err());
    let mut run = rig.read();
    let mut other = run.tasks[&initial].clone();
    other.id = new_id();
    other.dependencies.push(initial.clone());
    run.tasks
        .get_mut(&initial)
        .unwrap()
        .dependencies
        .push(other.id.clone());
    run.tasks.insert(other.id.clone(), other);
    assert!(run.validate().is_err());
}

#[tokio::test]
async fn host_receipt_enters_review_only_explicit_user_accepts_done() {
    let rig = Rig::new();
    rig.start("instance-0");
    let task = rig.claim("instance-0");
    let run = rig.read();
    let member = &run.instances["instance-0"];
    assert!(rig
        .member(
            "instance-0",
            PeerMemberCommand::Submit {
                task_id: task.clone(),
                expected_task_revision: run.tasks[&task].revision,
                evidence: vec!["I said success".into()],
                result: "success".into()
            }
        )
        .is_err());
    let binding = rig
        .service
        .begin_tool(
            &run.id,
            &member.evidence_session,
            &member.definition_id,
            false,
        )
        .unwrap()
        .unwrap();
    CURRENT_NODE
        .scope(binding, async {
            let mut action = ActionGuard::begin(
                rig.store.clone(),
                &member.evidence_session,
                "real-host-receipt",
                "read",
                ActionEffect::ReadOnly,
            )
            .unwrap();
            action.finish(true).unwrap();
        })
        .await;
    rig.member(
        "instance-0",
        PeerMemberCommand::Submit {
            task_id: task.clone(),
            expected_task_revision: rig.read().tasks[&task].revision,
            evidence: vec!["real-host-receipt".into()],
            result: "artifact checked".into(),
        },
    )
    .unwrap();
    assert_eq!(rig.read().tasks[&task].status, PeerTaskStatus::Review);
    assert!(rig
        .control(PeerControlCommand::AcceptTask {
            task_id: task.clone(),
            expected_task_revision: rig.read().tasks[&task].revision
        })
        .is_err());
    rig.service
        .finish_turn(&run.id, "instance-0", CompletionReason::Completed)
        .unwrap();
    rig.control(PeerControlCommand::AcceptTask {
        task_id: task.clone(),
        expected_task_revision: rig.read().tasks[&task].revision,
    })
    .unwrap();
    assert_eq!(rig.read().tasks[&task].status, PeerTaskStatus::Done);
    rig.control(PeerControlCommand::DisputeTask {
        task_id: task.clone(),
        expected_task_revision: rig.read().tasks[&task].revision,
        reason: "independent evidence conflicts".into(),
    })
    .unwrap();
    assert_eq!(rig.read().tasks[&task].status, PeerTaskStatus::Blocked);
    assert!(!rig.read().tasks[&task].user_accepted);
}

#[tokio::test]
async fn instruction_lifecycle_uses_atomic_owner_acceptance_cutoff_and_freezes_fork_evidence() {
    use crate::{
        command::{CommandActor, CommandActorKind, CommandEntry},
        command_service::CommandTransportContext,
        instruction_memory as im,
    };
    let rig = Rig::new();
    let ledger = im::InstructionStore::open(&rig.store).unwrap();
    ledger.configure(true).unwrap();
    let context = CommandTransportContext {
        entry: CommandEntry::Cli,
        actor: CommandActor {
            id: "fixture-owner".into(),
            kind: CommandActorKind::User,
            roles: vec!["owner".into()],
        },
        authenticated: true,
        session: Some(rig.session.id.clone()),
        project: rig.session.workspace.clone(),
        flow: None,
        capabilities: Vec::new(),
    };
    let authority = im::authority::Authority::from_context(&rig.store, &context).unwrap();
    let state = || ledger.read(&rig.session.id, &authority.project).unwrap();
    let control = |command: im::InstructionControl| {
        ledger
            .control(
                &authority,
                &im::ControlRequest {
                    expected_revision: state().revision,
                    command,
                },
                |state| {
                    state.verify_sources(&rig.store.instruction_messages(&rig.session.id)?)?;
                    im::service::input_head(&rig.store, &rig.session.id)
                },
                None,
                &Default::default(),
                |_| anyhow::bail!("此夹具没有人工修订原文"),
            )
            .unwrap()
    };
    let extract = |text: &str, kind: im::InstructionKind| {
        let message = im::authority::with_sync_authority(&rig.store, &context, text, || {
            rig.store.add_message(
                &rig.session.id,
                MessageRole::User,
                None,
                vec![Statement::new(SpeechTag::要求, text)],
            )
        })
        .unwrap()
        .unwrap();
        let attempt = new_id();
        let claimed = ledger
            .mark_attempt(
                &rig.session.id,
                &authority.project,
                state().revision,
                &message.id,
                &attempt,
            )
            .unwrap();
        let input = &claimed.inputs[&message.id];
        ledger
            .finish(
                &rig.session.id,
                &authority.project,
                claimed.revision,
                &message.id,
                &attempt,
                &[im::Suggestion {
                    message_id: message.id.clone(),
                    source_version: input.source_version.clone(),
                    start: 0,
                    end: text.chars().count(),
                    kind,
                }],
                &Default::default(),
            )
            .unwrap()
            .entries
            .values()
            .find(|entry| {
                entry
                    .sources
                    .iter()
                    .any(|source| source.message_id == message.id)
            })
            .unwrap()
            .id
            .clone()
    };
    let task = rig.read().tasks.keys().next().unwrap().clone();
    let task_ref = format!("peer:{}:{task}", rig.run.id);
    control(im::InstructionControl::BeginTask {
        task_ref: task_ref.clone(),
    });
    let a = extract("Implement task A.", im::InstructionKind::Goal);
    let ban = extract("Never deploy.", im::InstructionKind::Prohibition);
    control(im::InstructionControl::BeginTask {
        task_ref: "task-b".into(),
    });
    let b = extract("Implement task B.", im::InstructionKind::Goal);
    ledger
        .checkpoint(
            &rig.session.id,
            &authority.project,
            "before-peer-acceptance",
        )
        .unwrap();
    let cursor = rig
        .store
        .instruction_messages(&rig.session.id)
        .unwrap()
        .len();
    let before =
        im::service::protect(&rig.store, &rig.session.id, &[], &Default::default()).unwrap();
    rig.start("instance-0");
    assert_eq!(rig.claim("instance-0"), task);
    let run = rig.read();
    let member = &run.instances["instance-0"];
    let binding = rig
        .service
        .begin_tool(
            &run.id,
            &member.evidence_session,
            &member.definition_id,
            false,
        )
        .unwrap()
        .unwrap();
    CURRENT_NODE
        .scope(binding, async {
            let mut action = ActionGuard::begin(
                rig.store.clone(),
                &member.evidence_session,
                "instruction-acceptance-receipt",
                "read",
                ActionEffect::ReadOnly,
            )
            .unwrap();
            action.finish(true).unwrap();
        })
        .await;
    rig.member(
        "instance-0",
        PeerMemberCommand::Submit {
            task_id: task.clone(),
            expected_task_revision: rig.read().tasks[&task].revision,
            evidence: vec!["instruction-acceptance-receipt".into()],
            result: "bounded artifact checked".into(),
        },
    )
    .unwrap();
    rig.service
        .finish_turn(&run.id, "instance-0", CompletionReason::Completed)
        .unwrap();
    im::service::protect(&rig.store, &rig.session.id, &[], &Default::default()).unwrap();
    assert_eq!(
        state().entries[&a].status,
        im::InstructionStatus::Active,
        "正常结束和review都不是用户验收"
    );
    let run = rig.read();
    let task_revision = run.tasks[&task].revision;
    rig.service
        .control_with_instruction_acceptance(
            &rig.session.id,
            &run.id,
            &PeerControlRequest {
                expected_revision: run.revision,
                command: PeerControlCommand::AcceptTask {
                    task_id: task.clone(),
                    expected_task_revision: task_revision,
                },
            },
            Some(PeerTaskAcceptance {
                actor: authority.actor.clone(),
                instruction_revision: state().revision,
                task_revision: task_revision + 1,
            }),
        )
        .unwrap();
    assert!(im::service::validate_request(&rig.store, &before).is_err());
    im::service::protect(&rig.store, &rig.session.id, &[], &Default::default()).unwrap();
    assert_eq!(state().entries[&a].status, im::InstructionStatus::Completed);
    assert_eq!(state().entries[&b].status, im::InstructionStatus::Active);
    assert_eq!(state().entries[&ban].status, im::InstructionStatus::Active);
    let view = serde_json::to_value(rig.service.view(&rig.session.id, &run.id).unwrap()).unwrap();
    assert!(
        view.get("instructionAcceptances").is_none(),
        "成员任务板不泄露宿主验收身份/指令游标"
    );
    let fork = rig
        .store
        .create_typed_session(
            "instruction checkpoint fork",
            "peer-fixture",
            rig.session.workspace.clone(),
            None,
            Some(meta("peer-fixture", GroupType::Peer)),
        )
        .unwrap();
    ledger
        .restore(
            &rig.session.id,
            &fork.id,
            &authority.project,
            Some("before-peer-acceptance"),
        )
        .unwrap();
    rig.store
        .copy_messages_prefix(&rig.session.id, &fork.id, cursor)
        .unwrap();
    im::service::protect(&rig.store, &fork.id, &[], &Default::default()).unwrap();
    let branched = ledger.read(&fork.id, &authority.project).unwrap();
    assert_eq!(branched.entries[&a].status, im::InstructionStatus::Active);
    assert!(
        matches!(&branched.entries[&a].scope, im::InstructionScope::Task { task_ref } if task_ref.starts_with("fork-"))
    );
    control(im::InstructionControl::BeginTask { task_ref });
    let future = extract(
        "Implement the later additional requirement.",
        im::InstructionKind::Goal,
    );
    let accepted =
        im::service::protect(&rig.store, &rig.session.id, &[], &Default::default()).unwrap();
    assert_eq!(
        state().entries[&future].status,
        im::InstructionStatus::Active,
        "旧验收不能吞掉新输入/新修订"
    );
    rig.control(PeerControlCommand::DisputeTask {
        task_id: task.clone(),
        expected_task_revision: rig.read().tasks[&task].revision,
        reason: "new independent counterexample".into(),
    })
    .unwrap();
    assert!(im::service::validate_request(&rig.store, &accepted).is_err());
    im::service::protect(&rig.store, &rig.session.id, &[], &Default::default()).unwrap();
    assert_eq!(
        state().entries[&a].status,
        im::InstructionStatus::Clarification
    );
    assert_eq!(state().entries[&ban].status, im::InstructionStatus::Active);
    assert_eq!(
        ledger.read(&fork.id, &authority.project).unwrap().entries[&a].status,
        im::InstructionStatus::Active
    );
}

#[tokio::test]
async fn stale_acceptance_winning_instruction_cas_cannot_authorize_a_constraint_free_request() {
    use crate::{
        command::{CommandActor, CommandActorKind, CommandEntry},
        command_service::CommandTransportContext,
        instruction_memory as im,
    };
    let rig = Rig::new();
    let ledger = im::InstructionStore::open(&rig.store).unwrap();
    ledger.configure(true).unwrap();
    let context = CommandTransportContext {
        entry: CommandEntry::Cli,
        actor: CommandActor {
            id: "race-fixture-owner".into(),
            kind: CommandActorKind::User,
            roles: vec!["owner".into()],
        },
        authenticated: true,
        session: Some(rig.session.id.clone()),
        project: rig.session.workspace.clone(),
        flow: None,
        capabilities: Vec::new(),
    };
    let authority = im::authority::Authority::from_context(&rig.store, &context).unwrap();
    let task = rig.read().tasks.keys().next().unwrap().clone();
    ledger
        .control(
            &authority,
            &im::ControlRequest {
                expected_revision: 0,
                command: im::InstructionControl::BeginTask {
                    task_ref: format!("peer:{}:{task}", rig.run.id),
                },
            },
            |state| {
                state.verify_sources(&rig.store.instruction_messages(&rig.session.id)?)?;
                im::service::input_head(&rig.store, &rig.session.id)
            },
            None,
            &Default::default(),
            |_| anyhow::bail!("此夹具没有人工修订"),
        )
        .unwrap();
    let text = "Implement the independently checked artifact.";
    let message = im::authority::with_sync_authority(&rig.store, &context, text, || {
        rig.store.add_message(
            &rig.session.id,
            MessageRole::User,
            None,
            vec![Statement::new(SpeechTag::要求, text)],
        )
    })
    .unwrap()
    .unwrap();
    let state = ledger.read(&rig.session.id, &authority.project).unwrap();
    let attempt = new_id();
    let state = ledger
        .mark_attempt(
            &rig.session.id,
            &authority.project,
            state.revision,
            &message.id,
            &attempt,
        )
        .unwrap();
    let state = ledger
        .finish(
            &rig.session.id,
            &authority.project,
            state.revision,
            &message.id,
            &attempt,
            &[im::Suggestion {
                message_id: message.id.clone(),
                source_version: state.inputs[&message.id].source_version.clone(),
                start: 0,
                end: text.chars().count(),
                kind: im::InstructionKind::Goal,
            }],
            &Default::default(),
        )
        .unwrap();
    let entry = state.entries.keys().next().unwrap().clone();
    rig.start("instance-0");
    assert_eq!(rig.claim("instance-0"), task);
    let run = rig.read();
    let member = &run.instances["instance-0"];
    let binding = rig
        .service
        .begin_tool(
            &run.id,
            &member.evidence_session,
            &member.definition_id,
            false,
        )
        .unwrap()
        .unwrap();
    CURRENT_NODE
        .scope(binding, async {
            let mut action = ActionGuard::begin(
                rig.store.clone(),
                &member.evidence_session,
                "race-read-receipt",
                "read",
                ActionEffect::ReadOnly,
            )
            .unwrap();
            action.finish(true).unwrap();
        })
        .await;
    rig.member(
        "instance-0",
        PeerMemberCommand::Submit {
            task_id: task.clone(),
            expected_task_revision: rig.read().tasks[&task].revision,
            evidence: vec!["race-read-receipt".into()],
            result: "bounded artifact".into(),
        },
    )
    .unwrap();
    rig.service
        .finish_turn(&run.id, "instance-0", CompletionReason::Completed)
        .unwrap();
    let run = rig.read();
    let revision = run.tasks[&task].revision;
    rig.service
        .control_with_instruction_acceptance(
            &rig.session.id,
            &run.id,
            &PeerControlRequest {
                expected_revision: run.revision,
                command: PeerControlCommand::AcceptTask {
                    task_id: task.clone(),
                    expected_task_revision: revision,
                },
            },
            Some(PeerTaskAcceptance {
                actor: authority.actor,
                instruction_revision: state.revision,
                task_revision: revision + 1,
            }),
        )
        .unwrap();
    let stale = im::lifecycle::observe(&rig.store, &state).unwrap();
    rig.control(PeerControlCommand::DisputeTask {
        task_id: task.clone(),
        expected_task_revision: rig.read().tasks[&task].revision,
        reason: "counterexample arrived between observation and instruction commit".into(),
    })
    .unwrap();
    ledger.synchronize_tasks(&state, &stale).unwrap(); // 故意让旧证明先赢CAS，测试发送闸而不是调度运气。
    let raced = ledger.read(&rig.session.id, &state.project).unwrap();
    assert_eq!(
        raced.entries[&entry].status,
        im::InstructionStatus::Completed
    );
    assert!(
        im::lifecycle::version(&rig.store, &raced).is_err(),
        "不能把旧完成状态与新无验收指纹拼接"
    );
    let request =
        im::service::protect(&rig.store, &rig.session.id, &[], &Default::default()).unwrap();
    assert!(request
        .messages
        .iter()
        .any(|message| message.content.contains(text)));
    assert_eq!(
        ledger
            .read(&rig.session.id, &state.project)
            .unwrap()
            .entries[&entry]
            .status,
        im::InstructionStatus::Clarification
    );
}

#[test]
fn absent_receipt_never_releases_pending_write_and_reopen_does_not_replay() {
    let mut rig = Rig::new();
    rig.start("instance-0");
    rig.service
        .start_project_write(&rig.run.id, "instance-0", 0)
        .unwrap();
    assert!(rig
        .service
        .finish_project_write(&rig.run.id, "instance-0")
        .is_err());
    rig.lease.take();
    let reopened = PeerStore::open(Arc::new(Store::open(rig.store.root()).unwrap())).unwrap();
    let before = reopened.view(&rig.session.id, &rig.run.id).unwrap();
    let pending = before.project_write.unwrap();
    assert_eq!(pending.pending_instance.as_deref(), Some("instance-0"));
    assert!(!pending.has_live_host);
    let session = rig
        .store
        .create_typed_session(
            "second root",
            "peer-fixture",
            rig.session.workspace.clone(),
            None,
            Some(meta("peer-fixture", GroupType::Peer)),
        )
        .unwrap();
    let (new_run, _new_lease) = reopened
        .create(
            &session,
            "new root cannot reset barrier",
            ToolScope::Computer,
            instances(&rig.store, &session),
            None,
        )
        .unwrap();
    reopened.start_turn(&new_run.id, "instance-0").unwrap();
    assert!(reopened
        .start_project_write(&new_run.id, "instance-0", pending.epoch)
        .is_err());
    assert!(rig
        .store
        .list_tool_actions(&rig.session.id)
        .unwrap()
        .is_empty());
    let command = PeerControlCommand::VerifyProjectWrite {
        expected_epoch: pending.epoch,
        action_digest: pending.action_digest.clone(),
        writer_quiescent: false,
        resolution: PeerWriteResolution::ConfirmedNotApplied,
        evidence: "No dispatched tool; independently verified project and no old writers".into(),
    };
    let mut request = PeerControlRequest {
        expected_revision: before.summary.revision,
        command,
    };
    assert!(reopened
        .verify_project_write(&rig.session.id, &rig.run.id, &request, "fixture-owner")
        .is_err());
    if let PeerControlCommand::VerifyProjectWrite {
        writer_quiescent, ..
    } = &mut request.command
    {
        *writer_quiescent = true;
    }
    request.expected_revision += 1;
    assert!(reopened
        .verify_project_write(&rig.session.id, &rig.run.id, &request, "fixture-owner")
        .unwrap_err()
        .is::<PeerConflict>());
    request.expected_revision -= 1;
    reopened
        .verify_project_write(&rig.session.id, &rig.run.id, &request, "fixture-owner")
        .unwrap();
    assert!(reopened
        .verify_project_write(&rig.session.id, &rig.run.id, &request, "fixture-owner")
        .is_err());
    let verified = reopened
        .view(&rig.session.id, &rig.run.id)
        .unwrap()
        .project_write
        .unwrap();
    assert!(verified.pending_instance.is_none());
    assert!(verified.last_verification.is_some());
    assert_eq!(
        reopened.read(&rig.session.id, &rig.run.id).unwrap().status,
        PeerRunStatus::Interrupted
    );
    assert!(rig
        .store
        .list_tool_actions(&rig.session.id)
        .unwrap()
        .is_empty());
    assert!(reopened
        .start_project_write(&new_run.id, "instance-0", pending.epoch)
        .is_err());
    assert!(reopened
        .start_project_write(&new_run.id, "instance-0", verified.epoch)
        .is_ok());
    drop(_new_lease);
    let second = reopened.view(&session.id, &new_run.id).unwrap();
    let second_pending = second.project_write.unwrap();
    reopened.verify_project_write(&session.id,&new_run.id,&PeerControlRequest {expected_revision:second.summary.revision,
        command:PeerControlCommand::VerifyProjectWrite {expected_epoch:second_pending.epoch,action_digest:second_pending.action_digest,writer_quiescent:true,
            resolution:PeerWriteResolution::ConfirmedNotApplied,evidence:"Second original writer and external targets independently verified quiescent".into()}},"fixture-owner").unwrap();
    let first_history = reopened
        .view(&rig.session.id, &rig.run.id)
        .unwrap()
        .project_write
        .unwrap()
        .last_verification
        .unwrap();
    assert_eq!(first_history.run_id, rig.run.id);
    assert_eq!(first_history.epoch, pending.epoch);
    assert_eq!(
        reopened
            .view(&session.id, &new_run.id)
            .unwrap()
            .project_write
            .unwrap()
            .last_verification
            .unwrap()
            .run_id,
        new_run.id
    );
}

#[test]
fn reporter_change_discards_late_model_summary_and_preserves_current_host_facts() {
    let rig = Rig::new();
    let basis = report_digest(&rig.read()).unwrap();
    rig.control(PeerControlCommand::SetReporter {
        instance_id: "instance-1".into(),
    })
    .unwrap();
    let final_run = rig
        .service
        .conclude(
            &rig.run.id,
            Some(PeerReportDraft {
                basis_digest: basis,
                text: "STALE-ALL-SUCCESS".into(),
            }),
        )
        .unwrap();
    assert!(!final_run
        .report
        .as_deref()
        .unwrap()
        .contains("STALE-ALL-SUCCESS"));
    assert_eq!(final_run.status, PeerRunStatus::Blocked);
    assert!(final_run.report.as_deref().unwrap().contains("Blocked"));
}

struct CountingProvider {
    calls: AtomicUsize,
    requests: parking_lot::Mutex<Vec<ChatRequest>>,
}

#[test]
fn 模型精确预留不按同额串单_双份耐久用量后结算且同回执不重复计费() {
    let rig = Rig::new();
    rig.start("instance-0");
    rig.start("instance-1");
    let first = rig
        .service
        .reserve_model(
            &rig.run.id,
            "instance-0",
            2048,
            "first-model",
            &"1".repeat(64),
        )
        .unwrap();
    let second = rig
        .service
        .reserve_model(
            &rig.run.id,
            "instance-1",
            2048,
            "second-model",
            &"2".repeat(64),
        )
        .unwrap();
    for forged in [
        model::PeerModelClaim {
            instance_id: second.instance_id.clone(),
            ..first.clone()
        },
        model::PeerModelClaim {
            model: second.model.clone(),
            ..first.clone()
        },
        model::PeerModelClaim {
            request_fingerprint: second.request_fingerprint.clone(),
            ..first.clone()
        },
    ] {
        assert!(rig.service.settle_model(&forged, 3, 2).is_err());
    }
    assert_eq!(rig.read().reserved_tokens, 4096);
    rig.service.settle_model(&first, 3, 2).unwrap();
    let recorded = rig.read();
    assert_eq!((recorded.known_tokens, recorded.reserved_tokens), (5, 2048));
    assert!(
        recorded.model_attempts[&first.id]
            .usage
            .as_ref()
            .unwrap()
            .usage_durable
    );
    let root_usage = rig.store.usage_total_checked(&rig.session.id).unwrap();
    let member = &recorded.instances[&first.instance_id];
    assert_eq!(root_usage, (3, 2, 1));
    assert_eq!(
        rig.store
            .usage_total_checked(&member.evidence_session)
            .unwrap(),
        root_usage
    );
    rig.service.settle_model(&first, 3, 2).unwrap();
    assert_eq!(
        rig.store.usage_total_checked(&rig.session.id).unwrap(),
        root_usage
    );
    assert!(rig.service.settle_model(&first, 4, 2).is_err());
    assert_eq!(rig.read().reserved_tokens, 2048);
    rig.service.settle_model(&second, 4, 3).unwrap();
    assert_eq!(
        (rig.read().known_tokens, rig.read().reserved_tokens),
        (12, 0)
    );
    assert_eq!(
        rig.store.usage_total_checked(&rig.session.id).unwrap(),
        (7, 5, 2)
    );
    let public = serde_json::to_value(rig.read().view()).unwrap();
    assert!(
        public.get("modelAttempts").is_none(),
        "模型参数摘要和私有claim不进入公开任务板"
    );
}

#[test]
fn 模型用量部分耐久失败保留原预留_恢复路径不恢复当前宿主结算或新调用() {
    let rig = Rig::new();
    rig.start("instance-0");
    let claim = rig
        .service
        .reserve_model(
            &rig.run.id,
            "instance-0",
            2048,
            "fixture-model",
            &"3".repeat(64),
        )
        .unwrap();
    let evidence = rig.read().instances["instance-0"].evidence_session.clone();
    let blocked = PathBuf::from(rig.store.root())
        .join("usage")
        .join(format!("{evidence}.jsonl"));
    std::fs::create_dir_all(&blocked).unwrap();
    let error = rig.service.settle_model(&claim, 3, 2).unwrap_err();
    assert!(error.is::<PeerCommitUnconfirmed>());
    let pending = rig.read();
    assert_eq!((pending.known_tokens, pending.reserved_tokens), (0, 2048));
    assert!(pending.model_attempts[&claim.id].usage.is_none());
    assert_eq!(
        rig.store.usage_total_checked(&rig.session.id).unwrap(),
        (3, 2, 1),
        "已提交的根用量不能抹掉"
    );
    std::fs::remove_dir(&blocked).unwrap();
    assert!(rig.service.settle_model(&claim, 3, 2).is_err());
    assert!(rig
        .service
        .reserve_model(
            &rig.run.id,
            "instance-0",
            2048,
            "fixture-model",
            &"4".repeat(64)
        )
        .is_err());
    let reopened = PeerStore::open(rig.store.clone()).unwrap();
    assert!(reopened.settle_model(&claim, 3, 2).is_err());
    assert_eq!(
        rig.store.usage_total_checked(&rig.session.id).unwrap(),
        (3, 2, 1)
    );
    assert_eq!(rig.read().reserved_tokens, 2048);
}

#[test]
fn 旧平级快照没有精确claim仍保留未知计数_不能用新回执猜测释放() {
    let rig = Rig::new();
    rig.start("instance-0");
    let claim = rig
        .service
        .reserve_model(
            &rig.run.id,
            "instance-0",
            2048,
            "fixture-model",
            &"5".repeat(64),
        )
        .unwrap();
    let mut old = serde_json::to_value(rig.read()).unwrap();
    old.as_object_mut().unwrap().remove("modelAttempts");
    FsDb::open(rig.store.root())
        .unwrap()
        .put_durable("peer_runs", &rig.run.id, &old)
        .unwrap();
    assert_eq!(
        (rig.read().model_calls, rig.read().reserved_tokens),
        (1, 2048)
    );
    assert!(rig.service.settle_model(&claim, 3, 2).is_err());
    let next = rig
        .service
        .reserve_model(
            &rig.run.id,
            "instance-0",
            2048,
            "fixture-model",
            &"6".repeat(64),
        )
        .unwrap();
    rig.service.settle_model(&next, 3, 2).unwrap();
    assert_eq!(
        (rig.read().known_tokens, rig.read().reserved_tokens),
        (5, 2048)
    );
}

#[test]
fn 模型claim的原宿主释放后_重开与人工恢复不能结算未知或创建新根清零() {
    let mut rig = Rig::new();
    rig.start("instance-0");
    let claim = rig
        .service
        .reserve_model(
            &rig.run.id,
            "instance-0",
            2048,
            "fixture-model",
            &"7".repeat(64),
        )
        .unwrap();
    drop(rig.lease.take());
    let pending = rig.read();
    assert_ne!(pending.status, PeerRunStatus::Active);
    assert_eq!(pending.reserved_tokens, 2048);
    let reopened = PeerStore::open(rig.store.clone()).unwrap();
    assert!(reopened.settle_model(&claim, 3, 2).is_err());
    reopened
        .recover(&rig.session.id, &rig.run.id, pending.revision)
        .unwrap();
    assert!(reopened.settle_model(&claim, 3, 2).is_err());
    assert!(reopened
        .create(
            &rig.session,
            "not a refund",
            ToolScope::Computer,
            instances(&rig.store, &rig.session),
            None
        )
        .is_err());
    assert_eq!(rig.read().reserved_tokens, 2048);
    assert_eq!(
        rig.store.usage_total_checked(&rig.session.id).unwrap(),
        (0, 0, 0)
    );
}
#[async_trait::async_trait]
impl LlmProvider for CountingProvider {
    fn name(&self) -> &'static str {
        "peer-counting-fixture"
    }
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<ChatResponse> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().push(request);
        Ok(ChatResponse {
            content: "fixture reply".into(),
            prompt_tokens: 1,
            completion_tokens: 1,
            ..Default::default()
        })
    }
    async fn stream(
        &self,
        request: ChatRequest,
        _tx: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> anyhow::Result<ChatResponse> {
        self.chat(request).await
    }
}

#[tokio::test]
async fn same_profile_keeps_private_history_and_root_model_budget_is_not_reset() {
    let rig = Rig::new();
    rig.start("instance-0");
    rig.start("instance-1");
    let run = rig.read();
    let first = PeerContext::new(
        rig.service.clone(),
        &run,
        &run.instances["instance-0"],
        rig.registry.clone(),
    )
    .unwrap();
    let second = PeerContext::new(
        rig.service.clone(),
        &run,
        &run.instances["instance-1"],
        rig.registry.clone(),
    )
    .unwrap();
    first
        .save_private_history(
            &[ChatMessage::user("PRIVATE-HISTORY-A")],
            &ChatResponse::default(),
        )
        .unwrap();
    assert!(second.private_history().is_empty());
    let provider = CountingProvider {
        calls: AtomicUsize::new(0),
        requests: Default::default(),
    };
    CURRENT
        .scope(
            second.clone(),
            chat(
                &provider,
                ChatRequest::new("fixture", vec![ChatMessage::user(&run.constraints)]),
            ),
        )
        .await
        .unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert!(!format!("{:?}", provider.requests.lock()).contains("PRIVATE-HISTORY-A"));
    assert_eq!(rig.read().model_calls, 1);
    assert_eq!(rig.read().instances["instance-1"].model_calls, 1);
    assert_eq!(rig.read().instances["instance-0"].model_calls, 0);
    let claim = rig
        .service
        .reserve_model(
            &run.id,
            "instance-0",
            2048,
            "fixture-model",
            &"1".repeat(64),
        )
        .unwrap();
    assert!(rig.service.settle_model(&claim, 0, 0).is_err());
    assert_eq!(rig.read().reserved_tokens, 2048);
    rig.control(PeerControlCommand::StopInstance {
        instance_id: "instance-1".into(),
    })
    .unwrap();
    assert!(CURRENT
        .scope(
            second,
            chat(
                &provider,
                ChatRequest::new("fixture", vec![ChatMessage::user("late")])
            )
        )
        .await
        .is_err());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(rig.read().model_calls, 2);
}

#[test]
fn persisted_unhosted_active_root_requires_explicit_recovery_before_another_root() {
    let mut rig = Rig::new();
    rig.lease.take();
    let mut orphan = rig.read();
    orphan.status = PeerRunStatus::Active;
    FsDb::open(rig.store.root())
        .unwrap()
        .put("peer_runs", &orphan.id, &orphan)
        .unwrap();
    assert!(rig
        .service
        .create(
            &rig.session,
            "not an implicit recovery",
            ToolScope::Computer,
            instances(&rig.store, &rig.session),
            None
        )
        .is_err());
    rig.service
        .recover(&rig.session.id, &orphan.id, orphan.revision)
        .unwrap();
    let (next, _lease) = rig
        .service
        .create(
            &rig.session,
            "new explicit root",
            ToolScope::Computer,
            instances(&rig.store, &rig.session),
            None,
        )
        .unwrap();
    assert_ne!(next.id, orphan.id);
    assert_eq!(next.model_calls, 0);
}

#[test]
fn late_dispute_invalidates_detail_report_and_prevents_stale_delivery() {
    let rig = Rig::new();
    let basis = report_digest(&rig.read()).unwrap();
    let final_run = rig
        .service
        .conclude(
            &rig.run.id,
            Some(PeerReportDraft {
                basis_digest: basis,
                text: "OLD-MODEL-SUMMARY".into(),
            }),
        )
        .unwrap();
    assert!(final_run
        .report
        .as_deref()
        .unwrap()
        .contains("OLD-MODEL-SUMMARY"));
    let task = final_run.tasks.values().next().unwrap();
    rig.control(PeerControlCommand::DisputeTask {
        task_id: task.id.clone(),
        expected_task_revision: task.revision,
        reason: "new independent counter-evidence".into(),
    })
    .unwrap();
    let current = rig.read();
    assert!(!current
        .report
        .as_deref()
        .unwrap()
        .contains("OLD-MODEL-SUMMARY"));
    assert!(current
        .report
        .as_deref()
        .unwrap()
        .contains("new independent counter-evidence"));
    let delivered = AtomicUsize::new(0);
    assert!(rig
        .service
        .publish_report(&final_run, |_| {
            delivered.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .unwrap_err()
        .is::<PeerConflict>());
    assert_eq!(delivered.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn removed_member_cannot_use_frozen_snapshot_to_call_provider() {
    let rig = Rig::new();
    rig.start("instance-0");
    let run = rig.read();
    let context = PeerContext::new(
        rig.service.clone(),
        &run,
        &run.instances["instance-0"],
        rig.registry.clone(),
    )
    .unwrap();
    rig.registry
        .upsert_agent("peer-fixture", definition("third"), None)
        .unwrap();
    rig.registry
        .remove_agent("peer-fixture", "same-profile")
        .unwrap();
    let provider = CountingProvider {
        calls: AtomicUsize::new(0),
        requests: Default::default(),
    };
    assert!(CURRENT
        .scope(
            context,
            chat(
                &provider,
                ChatRequest::new(
                    "fixture",
                    vec![ChatMessage::user("not authorized by a snapshot")]
                )
            )
        )
        .await
        .is_err());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    assert_eq!(rig.read().model_calls, 0);
}

#[tokio::test]
async fn peer_action_capacity_preserves_old_failures_instead_of_trimming_evidence() {
    let rig = Rig::new();
    rig.start("instance-0");
    rig.claim("instance-0");
    let run = rig.read();
    let member = &run.instances["instance-0"];
    let binding = rig
        .service
        .begin_tool(
            &run.id,
            &member.evidence_session,
            &member.definition_id,
            false,
        )
        .unwrap()
        .unwrap();
    CURRENT_NODE
        .scope(binding.clone(), async {
            let mut failed = ActionGuard::begin(
                rig.store.clone(),
                &member.evidence_session,
                "original-failure",
                "read",
                ActionEffect::ReadOnly,
            )
            .unwrap();
            failed.finish(false).unwrap();
        })
        .await;
    let original = rig
        .store
        .list_tool_actions(&run.session_id)
        .unwrap()
        .remove(0);
    let records: Vec<_> = (0..2000)
        .map(|index| {
            let mut record = original.clone();
            record.id = format!("retained-{index}");
            record
        })
        .collect();
    FsDb::open(rig.store.root())
        .unwrap()
        .put(
            "execution_actions",
            &run.session_id,
            &json!({"session_id":run.session_id,"records":records}),
        )
        .unwrap();
    let context =
        PeerContext::new(rig.service.clone(), &run, member, rig.registry.clone()).unwrap();
    CURRENT
        .scope(
            context,
            CURRENT_NODE.scope(binding, async {
                assert!(ActionGuard::begin(
                    rig.store.clone(),
                    &member.evidence_session,
                    "new-success",
                    "read",
                    ActionEffect::ReadOnly
                )
                .is_err());
            }),
        )
        .await;
    let retained = rig.store.list_tool_actions(&run.session_id).unwrap();
    assert_eq!(retained.len(), 2000);
    assert_eq!(retained[0].call_id, "original-failure");
    assert_eq!(retained[0].result_ok, Some(false));
}

#[test]
fn oversized_member_usage_is_rejected_without_arithmetic_overflow() {
    let rig = Rig::new();
    let mut run = rig.read();
    for member in run.instances.values_mut() {
        member.model_calls = u32::MAX;
    }
    assert!(run.validate().is_err());
}

#[test]
fn mismatched_session_document_key_blocks_freeze_before_any_update() {
    let rig = Rig::new();
    let legacy = rig.store.create_session("legacy", "old-group").unwrap();
    FsDb::open(rig.store.root())
        .unwrap()
        .put("sessions", "wrong-document-key", &legacy)
        .unwrap();
    assert!(rig
        .store
        .freeze_group_session_semantics(&meta("old-group", GroupType::Hierarchical))
        .is_err());
    assert!(rig
        .store
        .get_session(&legacy.id)
        .unwrap()
        .unwrap()
        .group_snapshot
        .is_none());
}

#[path = "state_recovery_tests.rs"]
mod state_recovery_tests;

#[path = "completion_evidence_tests.rs"]
mod completion_evidence_tests;
