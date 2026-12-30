//! 同一隔离项目经 Core 收束、撤销、分支、归档和删除；不启动外部服务或模型。
use super::*;
use crate::{
    config::ExmConfig,
    context_pruning::{digest, now_ms, Catalog, ProjectionStore, UserControl},
    Core,
};

impl Rig {
    fn open_core(&self, instructions: bool, pruning: bool) -> Core {
        let mut config = ExmConfig::load_readonly(&self.root);
        config.workspace_root = self.root.join("project");
        config.agents_dir = self.root.join("registry");
        config.data_dir = self.root.join("store");
        config.memory_md_path = self.root.join("project/MEMORY.md");
        config.use_mock = true;
        config.memory_enabled = false;
        config.hooks = Default::default();
        config.nexus.links.clear();
        config.nexus.devices.clear();
        config.mcp_servers.clear();
        config.llm.api_key.clear();
        config.llm.api_keys.clear();
        config.llm.base_url.clear();
        config.llm_profiles.clear();
        config.experiments = ExperimentsConfig {
            instruction_memory: instructions,
            context_pruning: pruning,
            ..Default::default()
        };
        Core::with_config(config).unwrap()
    }

    async fn finalize(&self, core: &Core, prompt: u64) -> TurnSnapshot {
        let session = &self.session.id;
        core.store
            .add_usage(session, prompt, 1, "offline/fixture")
            .unwrap();
        let mut events = core.subscribe();
        core.orchestrator()
            .finalize_round(session, Ok(CompletionReason::Completed), ToolScope::Chat)
            .await
            .unwrap();
        let turn = core.store.latest_turn_snapshot(session).unwrap().unwrap();
        let published: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .filter(|event| event.kind == "turn.snapshotted")
            .collect();
        assert_eq!(published.len(), 1);
        assert_eq!(published[0].payload["turn"], turn.turn);
        assert_eq!(published[0].payload["messageCount"], turn.message_count);
        assert_eq!(turn.prompt_tokens, prompt);
        assert_eq!(turn.completion_tokens, 1);
        assert!(turn.id.starts_with(&format!("{session}:{}:", turn.turn)));
        assert!(serde_json::to_value(&turn).unwrap().get("seal").is_none());
        turn
    }

    fn wire(&self, body: &str) -> (Catalog, String) {
        let catalog = Catalog::wire(&self.session.id, "offline", &[Wire::assistant(body)]).unwrap();
        let id = catalog.fragments[0].info.fragment_id.clone();
        ProjectionStore::open(&self.store)
            .unwrap()
            .remember_wire(&catalog)
            .unwrap();
        (catalog, id)
    }

    fn document(&self, collection: &str, key: &str) -> PathBuf {
        self.root
            .join("store")
            .join(collection)
            .join(format!("{}.json", crate::fsdb::sanitize(key)))
    }
}

#[tokio::test]
async fn undo_rewrite_and_reopen_restore_one_generation_in_both_domains() {
    let rig = Rig::new(true);
    let core = rig.open_core(true, true);
    let source = &rig.session.id;
    let projection = ProjectionStore::open(&rig.store).unwrap();
    let first = rig.input("Never publish this artifact.");
    let ban = rig.extract(&first, InstructionKind::Prohibition);
    let (catalog, pin) = rig.wire("first observation");
    let version = projection.read(source).unwrap().revision;
    projection
        .control(
            &catalog,
            version,
            &UserControl::Pin {
                fragment_id: pin.clone(),
            },
        )
        .unwrap();
    rig.store
        .mutate_ledger(source, |ledger| ledger.task.goal = "original".into())
        .unwrap();
    rig.store
        .update_compaction(source, "only the old summary", 1)
        .unwrap();
    let original = rig.finalize(&core, 7).await;

    rig.control(
        rig.state().revision,
        InstructionControl::Revoke { id: ban.clone() },
    )
    .unwrap();
    let future = rig.input("Later branch correction.");
    let (_, future_fragment) = rig.wire("later private observation");
    projection
        .control(
            &catalog,
            projection.read(source).unwrap().revision,
            &UserControl::Unpin {
                fragment_id: pin.clone(),
            },
        )
        .unwrap();
    rig.store
        .mutate_ledger(source, |ledger| ledger.task.goal = "future".into())
        .unwrap();
    rig.store
        .update_compaction(source, "future summary", 2)
        .unwrap();
    let discarded = rig.finalize(&core, 11).await;
    let old_revision = rig.state().revision;
    let old_projection = projection.read(source).unwrap();
    let branch = core.fork_session(source, 1).unwrap();
    assert_eq!(branch.ledger.task.goal, "original");
    assert_eq!(
        branch.rolling_summary.as_deref(),
        Some("only the old summary")
    );
    assert_eq!(branch.workspace, rig.session.workspace);
    assert_eq!(rig.state().entries[&ban].status, InstructionStatus::Revoked);
    assert!(rig.state().inputs.contains_key(&future.id));
    assert_eq!(
        digest(&projection.read(source).unwrap()).unwrap(),
        digest(&old_projection).unwrap()
    );
    let stale = service::protect(&rig.store, source, &[], &Default::default()).unwrap();
    let result = core.undo_session(source, 1, false).await.unwrap();
    assert_eq!(result["archived"], 1);
    assert_eq!(result["cursor"], original.message_count);
    assert_eq!(
        rig.store.list_archived_messages(source).unwrap()[0].id,
        future.id
    );
    assert!(service::validate_request(&rig.store, &stale).is_err());
    assert!(rig.state().revision > old_revision);
    assert!(projection.read(source).unwrap().revision > old_projection.revision);
    assert!(rig
        .document(
            "context_projection_archives",
            &digest(&old_projection).unwrap()
        )
        .is_file());
    assert!(!core
        .store
        .get_session(source)
        .unwrap()
        .unwrap()
        .ledger
        .task
        .goal
        .contains("future"));
    assert!(core.fork_session(source, 2).is_err());
    assert!(rig
        .store
        .put_turn_snapshot(&TurnSnapshot {
            message_count: 1,
            ..discarded.clone()
        })
        .is_err());

    let replacement = rig.input("Keep the replacement bounded.");
    let (_, rewritten_fragment) = rig.wire("replacement observation");
    let rewritten = rig.finalize(&core, 3).await;
    assert_eq!(rewritten.turn, discarded.turn);
    assert_ne!(rewritten.id, discarded.id);
    assert_eq!(rig.store.usage_total_checked(source).unwrap(), (21, 3, 3));
    for snapshot in [&discarded, &rewritten] {
        let key = digest(&(source, &snapshot.id)).unwrap();
        assert!(rig.document("instruction_checkpoints", &key).is_file());
        assert!(rig
            .document("context_projection_checkpoints_v2", &key)
            .is_file());
    }
    drop(core);
    let reopened = rig.open_core(true, true);
    let second_branch = reopened.fork_session(source, 2).unwrap();
    rig.control(
        rig.state().revision,
        InstructionControl::Revoke { id: ban.clone() },
    )
    .unwrap();
    reopened.delete_session(source).unwrap();
    assert!(service::protect(&reopened.store, source, &[], &Default::default()).is_err());
    assert!(reopened.store.insert_session(&rig.session).is_err());
    assert!(reopened
        .store
        .add_message(
            source,
            MessageRole::System,
            None,
            vec![Statement::warn("late")]
        )
        .is_err());
    assert!(reopened.store.list_messages(source, 0).unwrap().is_empty());
    assert!(reopened
        .store
        .list_archived_messages(source)
        .unwrap()
        .is_empty());
    assert_eq!(
        reopened.store.usage_total_checked(source).unwrap(),
        (21, 3, 3)
    );
    for snapshot in [&original, &discarded, &rewritten] {
        assert!(!rig
            .document(
                "instruction_checkpoints",
                &digest(&(source, &snapshot.id)).unwrap()
            )
            .exists());
    }
    for (child, second) in [(&branch, false), (&second_branch, true)] {
        let request =
            service::protect(&reopened.store, &child.id, &[], &Default::default()).unwrap();
        assert_eq!(request.messages.len(), 1);
        assert!(request.messages[0]
            .content
            .contains("Never publish this artifact."));
        assert!(!request.messages[0]
            .content
            .contains("Later branch correction."));
        let state = service::snapshot(&reopened.store, &child.id).unwrap().0;
        assert_eq!(state.entries[&ban].session_id, child.id);
        assert_eq!(state.inputs.contains_key(&replacement.id), second);
        let projected = projection.read(&child.id).unwrap();
        assert!(projected.pins.contains(&pin));
        assert!(!projected.wire_sources.contains_key(&future_fragment));
        assert_eq!(
            projected.wire_sources.contains_key(&rewritten_fragment),
            second
        );
        assert_eq!(
            projection.wire_source(&child.id, &pin).unwrap()[0].content,
            "first observation"
        );
    }
    reopened.undo_session(&branch.id, 0, false).await.unwrap();
    assert!(service::snapshot(&reopened.store, &branch.id)
        .unwrap()
        .0
        .entries
        .is_empty());
    assert!(reopened
        .store
        .context_source_messages(&branch.id)
        .unwrap()
        .is_empty());
    assert!(projection.read(&branch.id).unwrap().pins.is_empty());
}

#[tokio::test]
async fn closing_reopening_archiving_and_deleting_do_not_grant_acceptance() {
    let rig = Rig::new(true);
    let core = rig.open_core(true, false);
    let session = &rig.session.id;
    let entry = rig.extract(
        &rig.input("Prepare the requested report."),
        InstructionKind::Goal,
    );
    let snap = rig.finalize(&core, 5).await;
    let before = rig.state();
    assert_eq!(before.entries[&entry].status, InstructionStatus::Active);
    let prepared = service::protect(&rig.store, session, &[], &Default::default()).unwrap();
    core.set_session_archived(session, true).unwrap();
    assert!(service::validate_request(&rig.store, &prepared).is_err());
    assert!(service::protect(&rig.store, session, &[], &Default::default()).is_err());
    assert!(core.fork_session(session, 1).is_err());
    core.set_session_archived(session, false).unwrap();
    assert_eq!(before.version().unwrap(), rig.state().version().unwrap());
    assert!(service::validate_request(&rig.store, &prepared).is_err());
    rig.control(before.revision, InstructionControl::CloseSession)
        .unwrap();
    let branch = core.fork_session(session, 1).unwrap();
    core.undo_session(session, 1, false).await.unwrap();
    for id in [session, &branch.id] {
        assert!(service::snapshot(&rig.store, id).unwrap().0.closed);
        assert!(service::protect(&rig.store, id, &[], &Default::default()).is_err());
    }
    drop(core);
    let off = rig.open_core(false, false);
    let offline = rig.input("This offline change is not a verified instruction.");
    assert!(!rig.state().inputs.contains_key(&offline.id));
    assert!(service::protect(&off.store, session, &[], &Default::default()).is_err());
    drop(off);
    let on = rig.open_core(true, false);
    assert!(service::protect(&on.store, session, &[], &Default::default()).is_err());
    rig.control(
        rig.state().revision,
        InstructionControl::Reconcile {
            input_head: service::input_head(&on.store, session).unwrap(),
            keep_ids: vec![entry.clone()],
            keep_input_ids: vec![],
        },
    )
    .unwrap();
    let ready = service::protect(&on.store, session, &[], &Default::default()).unwrap();
    assert!(ready.messages[0]
        .content
        .contains("Prepare the requested report."));
    assert!(!ready.messages[0].content.contains("offline change"));
    assert_eq!(
        rig.state().entries[&entry].status,
        InstructionStatus::Active
    );
    on.delete_session(session).unwrap();
    drop(on);
    let after = rig.open_core(true, false);
    assert!(service::validate_request(&after.store, &ready).is_err());
    assert!(service::protect(&after.store, session, &[], &Default::default()).is_err());
    assert!(rig.service().read(session, rig.project()).is_err());
    assert!(rig.document("instruction_tombstones", session).is_file());
    assert!(!rig.document("instruction_memories", session).exists());
    assert!(!rig
        .document(
            "instruction_checkpoints",
            &digest(&(session, &snap.id)).unwrap()
        )
        .exists());
}

#[tokio::test]
async fn attempts_after_checkpoint_survive_undo_and_cannot_be_reclaimed_on_a_fork() {
    let rig = Rig::new(true);
    let core = rig.open_core(true, true);
    let session = &rig.session.id;
    let input = rig.input("Keep private data local.");
    let (catalog, _) = rig.wire("first receipt");
    rig.finalize(&core, 4).await;
    let projection = ProjectionStore::open(&rig.store).unwrap();
    let execution = new_id();
    let claim = projection
        .reserve_instruction(
            session,
            &execution,
            session,
            &digest(&input.id).unwrap(),
            700,
            &Default::default(),
            10_000,
            5,
        )
        .unwrap()
        .unwrap();
    rig.service()
        .mark_attempt(
            session,
            rig.project(),
            rig.state().revision,
            &input.id,
            &claim.id,
        )
        .unwrap();
    let candidate = catalog.version().unwrap();
    let raw = projection
        .claim(
            session,
            projection.read(session).unwrap().revision,
            &execution,
            &candidate,
            "fixture/model",
            300,
            &Default::default(),
            session,
            10_000,
            5,
            now_ms(),
        )
        .unwrap()
        .unwrap();
    let branch = core.fork_session(session, 1).unwrap();
    core.undo_session(session, 1, false).await.unwrap();
    drop(core);
    let reopened = rig.open_core(true, true);
    for id in [session, &branch.id] {
        let state = service::snapshot(&reopened.store, id).unwrap().0;
        assert!(!state.inputs[&input.id].processed);
        assert_eq!(state.inputs[&input.id].attempt.as_ref(), Some(&claim.id));
        assert!(rig
            .service()
            .mark_attempt(id, rig.project(), state.revision, &input.id, "replay")
            .is_err());
        let request = service::protect(&reopened.store, id, &[], &Default::default()).unwrap();
        assert!(request.messages[0]
            .content
            .contains("Keep private data local."));
    }
    let state = projection.read(session).unwrap();
    assert_eq!(state.attempts.len(), 1);
    assert_eq!(state.attempts[0].id, raw.id);
    assert_eq!(state.attempts[0].status, "usage_unknown");
    assert!(projection.read(&branch.id).unwrap().attempts.is_empty());
    assert!(projection
        .check_request_budget(session, 1004, 0, 0)
        .is_err());
    assert!(projection
        .claim(
            session,
            state.revision,
            &new_id(),
            &candidate,
            "fixture/model",
            300,
            &Default::default(),
            session,
            10_000,
            5,
            now_ms()
        )
        .unwrap()
        .is_none());
    reopened.delete_session(session).unwrap();
    assert!(projection
        .check_request_budget(session, 1004, 0, 0)
        .is_err());
    assert!(projection
        .reserve_instruction(
            session,
            &new_id(),
            session,
            &digest(&"after-delete").unwrap(),
            10,
            &Default::default(),
            10_000,
            5
        )
        .is_err());
    assert_eq!(
        service::snapshot(&reopened.store, &branch.id)
            .unwrap()
            .0
            .inputs[&input.id]
            .attempt
            .as_ref(),
        Some(&claim.id)
    );
}

#[tokio::test]
async fn missing_or_swapped_sources_reject_before_truncation_or_branch_publication() {
    for fault in [
        "missing",
        "edited",
        "instruction",
        "projection",
        "wire",
        "document",
        "duplicate",
        "scope",
        "scope-aba",
        "missing-first",
        "missing-last",
        "missing-head",
    ] {
        let rig = Rig::new(true);
        let core = rig.open_core(true, true);
        let session = &rig.session.id;
        rig.input("Original protected task.");
        let (_, id) = rig.wire("protected observation");
        let snap = rig.finalize(&core, 1).await;
        rig.input("Later protected task.");
        rig.wire("later source");
        let later = rig.finalize(&core, 2).await;
        let key = digest(&(session, &snap.id)).unwrap();
        let later_key = digest(&(session, &later.id)).unwrap();
        let log = rig
            .root
            .join("store/messages")
            .join(format!("{session}.jsonl"));
        match fault {
            "missing" => std::fs::remove_file(&log).unwrap(),
            "edited" => {
                let text = std::fs::read_to_string(&log).unwrap();
                std::fs::write(
                    &log,
                    text.replace("Original protected task.", "Replaced task."),
                )
                .unwrap();
            }
            "instruction" => {
                std::fs::remove_file(rig.document("instruction_checkpoints", &key)).unwrap()
            }
            "projection" => {
                let collection = "context_projection_checkpoints_v2";
                std::fs::copy(
                    rig.document(collection, &later_key),
                    rig.document(collection, &key),
                )
                .unwrap();
            }
            "wire" => std::fs::remove_file(rig.document(
                "context_fragment_sources",
                &digest(&(session, &id)).unwrap(),
            ))
            .unwrap(),
            "document" => std::fs::write(rig.document("turn_snapshots", &snap.id), b"{").unwrap(),
            "missing-first" => {
                std::fs::remove_file(rig.document("turn_snapshots", &snap.id)).unwrap()
            }
            "missing-last" => {
                std::fs::remove_file(rig.document("turn_snapshots", &later.id)).unwrap()
            }
            "missing-head" => std::fs::remove_file(rig.document("turn_heads", session)).unwrap(),
            "duplicate" => {
                let copy = TurnSnapshot {
                    id: format!("{session}:1"),
                    ..snap.clone()
                };
                assert!(rig.store.put_turn_snapshot(&copy).is_err());
                FsDb::open(rig.store.root())
                    .unwrap()
                    .put("turn_snapshots", &copy.id, &copy)
                    .unwrap();
            }
            "scope" => rig
                .store
                .set_session_memory_partition(session, Some("other"))
                .unwrap(),
            "scope-aba" => {
                rig.store
                    .set_session_memory_partition(session, Some("other"))
                    .unwrap();
                rig.store
                    .set_session_memory_partition(session, None)
                    .unwrap();
                assert_eq!(
                    rig.store
                        .get_session(session)
                        .unwrap()
                        .unwrap()
                        .memory_partition,
                    rig.session.memory_partition
                );
            }
            _ => unreachable!(),
        }
        let instructions = rig.state().version().unwrap();
        let projection = ProjectionStore::open(&rig.store).unwrap();
        let previous = digest(&projection.read(session).unwrap()).unwrap();
        let messages = std::fs::read(&log).ok();
        if matches!(
            fault,
            "missing-first" | "missing-last" | "missing-head" | "duplicate" | "document"
        ) {
            assert!(
                Store::open(rig.store.root())
                    .unwrap()
                    .list_turn_snapshots(session)
                    .is_err(),
                "{fault}"
            );
            assert!(
                core.undo_session(session, 0, false).await.is_err(),
                "{fault}"
            );
        }
        assert!(core.fork_session(session, 1).is_err(), "{fault}");
        assert!(
            core.undo_session(session, 1, false).await.is_err(),
            "{fault}"
        );
        assert_eq!(rig.store.list_sessions().unwrap().len(), 1, "{fault}");
        assert_eq!(rig.state().version().unwrap(), instructions, "{fault}");
        assert_eq!(
            digest(&projection.read(session).unwrap()).unwrap(),
            previous,
            "{fault}"
        );
        assert_eq!(std::fs::read(&log).ok(), messages, "{fault}");
        assert!(rig
            .store
            .list_archived_messages(session)
            .unwrap()
            .is_empty());
    }
}

#[tokio::test]
async fn interrupted_undo_keeps_archived_facts_and_blocks_reopened_injection() {
    let rig = Rig::new(true);
    let core = rig.open_core(true, true);
    let session = &rig.session.id;
    rig.input("Keep the first input.");
    rig.wire("initial source");
    rig.finalize(&core, 1).await;
    let later = rig.input("Further restriction.");
    rig.wire("later source");
    rig.finalize(&core, 2).await;
    let request = service::protect(&rig.store, session, &[], &Default::default()).unwrap();
    let mut events = core.subscribe();
    // 两份时点均可预检，故障只发生在发布投影归档时。
    std::fs::write(
        rig.root.join("store/context_projection_archives"),
        b"not a directory",
    )
    .unwrap();
    let error = core.undo_session(session, 1, false).await.unwrap_err();
    assert!(error.to_string().contains("turn_commit_unconfirmed"));
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok()).any(|event| event.kind == "session.undo")
    );
    drop(core);
    let reopened = rig.open_core(true, true);
    assert!(rig
        .document("turn_recovery", &digest(session).unwrap())
        .is_file());
    assert_eq!(
        rig.store.list_archived_messages(session).unwrap()[0].id,
        later.id
    );
    assert!(service::validate_request(&reopened.store, &request).is_err());
    assert!(service::protect(&reopened.store, session, &[], &Default::default()).is_err());
    assert!(ProjectionStore::open(&reopened.store)
        .unwrap()
        .read(session)
        .is_err());
    assert!(reopened.undo_session(session, 1, false).await.is_err());
    assert!(reopened.fork_session(session, 1).is_err());
    assert_eq!(rig.store.list_archived_messages(session).unwrap().len(), 1);
}

#[tokio::test]
async fn same_root_blocks_concurrent_history_and_rejects_an_old_request_after_empty_undo() {
    let rig = Rig::new(false);
    let core = rig.open_core(false, true);
    let session = &rig.session.id;
    let alias = rig.root.join("store-alias");
    std::os::unix::fs::symlink(rig.store.root(), &alias).unwrap();
    let other = Store::open(&alias).unwrap();
    let lock = other.session_run_lock(session);
    let held = lock.try_lock().unwrap();
    assert!(core.undo_session(session, 0, false).await.is_err());
    assert!(core.fork_session(session, 0).is_err());
    assert!(rig.store.history_version(session).unwrap().is_none());
    drop(held);
    let before = crate::context_pruning::request::source_version(&other, session).unwrap();
    core.undo_session(session, 0, false).await.unwrap();
    assert_ne!(
        crate::context_pruning::request::source_version(&other, session).unwrap(),
        before
    );
    assert!(other.context_source_messages(session).unwrap().is_empty());
    assert_eq!(
        ProjectionStore::open(&other)
            .unwrap()
            .read(session)
            .unwrap()
            .revision,
        0
    );
    assert_eq!(rig.state().revision, 0);
}

#[tokio::test]
async fn confirmed_messages_have_complete_steps_and_cannot_be_backfilled_after_snapshot() {
    let rig = Rig::new(true);
    let core = rig.open_core(true, true);
    let session = &rig.session.id;
    let input = rig.input("Keep the whole response.");
    let prior = rig.authority();
    let response = rig
        .store
        .add_message_full(
            session,
            MessageRole::Orchestrator,
            None,
            vec![Statement::report("Final answer")],
            Some("isolated process".into()),
            vec![],
            vec![crate::round_trace::TraceStep::Thinking {
                text: "isolated process".into(),
            }],
        )
        .unwrap();
    rig.store
        .record_checkpoint_ref(session, "2026-01-01", "one.txt")
        .unwrap();
    let first = rig.finalize(&core, 5).await;
    prior
        .check_current_source(&rig.store, &rig.session)
        .unwrap();
    assert_eq!(first.checkpoint_ids, ["2026-01-01/one.txt"]);
    assert!(rig.store.drain_checkpoint_refs(session).unwrap().is_empty());
    let other = Store::open(rig.store.root()).unwrap();
    assert!(other
        .attach_inbound_checked(
            session,
            &input.id,
            vec![InboundAttachment {
                kind: "file".into(),
                path: "late.txt".into(),
                name: "late.txt".into(),
                source_session: None,
            }]
        )
        .is_err());
    let branch = core.fork_session(session, 1).unwrap();
    let rows = other.context_source_messages(&branch.id).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(other.list_turn_snapshots(&branch.id).unwrap().is_empty());
    assert!(other.truncate_messages(&branch.id, 1).is_err());
    assert!(other
        .attach_inbound_checked(
            &branch.id,
            &input.id,
            vec![InboundAttachment {
                kind: "file".into(),
                path: "late.txt".into(),
                name: "late.txt".into(),
                source_session: None,
            }]
        )
        .is_err());
    assert!(rows[0].attachments.is_empty());
    assert_eq!(rows[1].turn, Some(1));
    assert_eq!(rows[1].thinking.as_deref(), Some("isolated process"));
    assert_eq!(
        digest(&rows[1].steps).unwrap(),
        digest(&response.steps).unwrap()
    );
    let branch_text = "新分支的第一轮".repeat(20);
    other
        .add_message(
            &branch.id,
            MessageRole::User,
            None,
            vec![Statement::report(&branch_text)],
        )
        .unwrap();
    for origin in ["steer:local", "control:instructions"] {
        other
            .add_message(
                &branch.id,
                MessageRole::User,
                Some(origin),
                vec![Statement::report("not the preview")],
            )
            .unwrap();
    }
    let snapshot = other.finish_turn(&branch.id, "done").unwrap();
    let previews = other.turn_previews(&branch.id).unwrap();
    assert_eq!(previews.len(), 1);
    assert_eq!(previews[0].0.id, snapshot.id);
    assert_eq!(
        previews[0].1,
        branch_text.chars().take(80).collect::<String>()
    );
    core.undo_session(session, 0, false).await.unwrap();
    assert!(prior
        .check_current_source(&rig.store, &rig.session)
        .is_err());
    rig.authority()
        .check_current_source(&other, &rig.session)
        .unwrap();
    std::fs::remove_file(rig.document("turn_heads", session)).unwrap();
    assert!(
        other.list_turn_snapshots(session).is_err(),
        "无活跃轮时也不能丢失已撤销的费用"
    );
    assert!(other.check_run_history(&rig.session).is_err());
    assert_eq!(other.usage_total_checked(session).unwrap(), (5, 1, 1));
}

#[tokio::test]
async fn branch_base_rejects_changed_inherited_messages_before_first_independent_turn() {
    let rig = Rig::new(true);
    let core = rig.open_core(true, true);
    rig.input("Original instruction.");
    rig.store
        .add_message(
            &rig.session.id,
            MessageRole::Orchestrator,
            None,
            vec![Statement::report("original reply")],
        )
        .unwrap();
    rig.finalize(&core, 2).await;
    let branch = core.fork_session(&rig.session.id, 1).unwrap();
    let request = service::protect(&rig.store, &branch.id, &[], &Default::default()).unwrap();
    let mut messages = rig.store.context_source_messages(&branch.id).unwrap();
    messages[1].statements[0].text = "different reply".into();
    FsDb::open(rig.store.root())
        .unwrap()
        .rewrite_lines_durable("messages", &branch.id, &messages)
        .unwrap();
    let reopened = Store::open(rig.store.root()).unwrap();
    assert!(reopened.check_run_history(&branch).is_err());
    assert!(service::validate_request(&reopened, &request).is_err());
    assert!(service::protect(&reopened, &branch.id, &[], &Default::default()).is_err());
    assert!(core.undo_session(&branch.id, 0, false).await.is_err());
    assert!(core.fork_session(&branch.id, 0).is_err());
    reopened.check_run_history(&rig.session).unwrap();
    assert_eq!(
        reopened.context_source_messages(&rig.session.id).unwrap()[1].statements[0].text,
        "original reply"
    );
}

#[tokio::test]
async fn usage_unknown_blocks_a_waiting_authorized_batch_even_with_a_confirmed_snapshot() {
    let rig = Rig::new(true);
    let core = rig.open_core(true, false);
    let session = &rig.session.id;
    let _round = crate::round_trace::RoundGuard::begin(session);
    rig.input("First task.");
    let next = crate::task_queue::enqueue(session, "Waiting task", "queued", "").unwrap();
    let batch =
        crate::task_queue::authorize_batch(session, "fixture-user", ToolScope::Chat).unwrap();
    assert!(crate::task_queue::batch_is_authorized_for(
        session,
        &batch.batch_id
    ));
    crate::round_trace::request_cancel(session);
    let error = core
        .orchestrator()
        .finalize_round(
            session,
            Err(anyhow::anyhow!(crate::tools::ModelUsageCommitUnconfirmed)),
            ToolScope::Chat,
        )
        .await
        .unwrap_err();
    assert!(error.is::<crate::tools::ModelUsageCommitUnconfirmed>());
    assert_eq!(
        rig.store
            .latest_turn_snapshot(session)
            .unwrap()
            .unwrap()
            .status,
        "failed"
    );
    assert_eq!(crate::task_queue::batch(session).unwrap().status, "blocked");
    assert!(!crate::task_queue::batch_is_authorized_for(
        session,
        &batch.batch_id
    ));
    assert!(crate::task_queue::dequeue_next_batch_for(session, &batch.batch_id).is_none());
    assert!(crate::task_queue::dequeue_next(session).is_none());
    assert_eq!(
        crate::task_queue::get(session, &next).unwrap().status,
        "queued"
    );
    crate::task_queue::clear(session);
}

#[tokio::test]
async fn corrupt_archive_rejects_undo_before_any_published_content_is_replaced() {
    let rig = Rig::new(true);
    let core = rig.open_core(true, true);
    let session = &rig.session.id;
    rig.input("Keep this instruction.");
    rig.finalize(&core, 2).await;
    let before = rig.state().version().unwrap();
    let archive = rig.root.join("store/message_archive");
    std::fs::create_dir_all(&archive).unwrap();
    let path = archive.join(format!("{session}.jsonl"));
    std::fs::write(&path, b"{partial").unwrap();
    assert!(core.undo_session(session, 0, false).await.is_err());
    assert_eq!(std::fs::read(path).unwrap(), b"{partial");
    assert_eq!(rig.state().version().unwrap(), before);
    assert_eq!(rig.store.context_source_messages(session).unwrap().len(), 1);
    assert_eq!(rig.store.list_turn_snapshots(session).unwrap().len(), 1);
    assert!(!rig
        .document("turn_recovery", &digest(session).unwrap())
        .exists());
}

#[tokio::test]
async fn cold_process_checks_a_fork_and_a_pending_restore_without_replaying() {
    const CHILD: &str = "EXM_ISOLATED_TURN_RECOVERY_FIXTURE";
    if let Some(name) = std::env::var_os(CHILD) {
        let name = name.to_str().unwrap();
        assert_eq!(uuid::Uuid::parse_str(name).unwrap().to_string(), name);
        let root = PathBuf::from("/tmp/opencode").join(format!("exm-instruction-fixture-{name}"));
        let (parent_pid, session, branch, pin): (u32, String, String, String) =
            serde_json::from_slice(&std::fs::read(root.join("expect.json")).unwrap()).unwrap();
        assert_ne!(parent_pid, std::process::id());
        let store = Store::open(root.join("store")).unwrap();
        assert!(store.get_session(&session).is_err());
        assert!(store.list_turn_snapshots(&session).is_err());
        assert!(service::protect(&store, &session, &[], &Default::default()).is_err());
        assert_eq!(store.list_archived_messages(&session).unwrap().len(), 1);
        let request = service::protect(&store, &branch, &[], &Default::default()).unwrap();
        assert!(request.messages[0]
            .content
            .contains("Original cold-process requirement."));
        assert!(!request.messages[0].content.contains("Later private input."));
        let projection = ProjectionStore::open(&store).unwrap();
        assert!(projection.read(&session).is_err());
        assert!(projection.read(&branch).unwrap().pins.contains(&pin));
        assert_eq!(
            projection.wire_source(&branch, &pin).unwrap()[0].content,
            "first wire"
        );
        assert_eq!(store.usage_total_checked(&branch).unwrap(), (0, 0, 0));
        println!("cold-recovery-verified:{name}");
        return;
    }
    let rig = Rig::new(true);
    let core = rig.open_core(true, true);
    let session = &rig.session.id;
    rig.input("Original cold-process requirement.");
    let (catalog, pin) = rig.wire("first wire");
    let projection = ProjectionStore::open(&rig.store).unwrap();
    let revision = projection.read(session).unwrap().revision;
    projection
        .control(
            &catalog,
            revision,
            &UserControl::Pin {
                fragment_id: pin.clone(),
            },
        )
        .unwrap();
    rig.finalize(&core, 3).await;
    rig.input("Later private input.");
    rig.wire("later wire");
    rig.finalize(&core, 4).await;
    let branch = core.fork_session(session, 1).unwrap();
    std::fs::write(
        rig.root.join("store/context_projection_archives"),
        b"isolated error",
    )
    .unwrap();
    assert!(core.undo_session(session, 1, false).await.is_err());
    drop(core);
    let name = rig
        .root
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .strip_prefix("exm-instruction-fixture-")
        .unwrap();
    std::fs::write(
        rig.root.join("expect.json"),
        serde_json::to_vec(&(std::process::id(), session, &branch.id, &pin)).unwrap(),
    )
    .unwrap();
    let marker = rig.document("turn_recovery", &digest(session).unwrap());
    let original = std::fs::read(&marker).unwrap();
    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "instruction_memory::tests::recovery_tests::cold_process_checks_a_fork_and_a_pending_restore_without_replaying", "--nocapture"])
        .env(CHILD, name).kill_on_drop(true).output().await.unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(&format!("cold-recovery-verified:{name}"))
    );
    assert_eq!(std::fs::read(marker).unwrap(), original);
    assert_eq!(rig.store.list_archived_messages(session).unwrap().len(), 1);
    assert_eq!(rig.store.usage_total_checked(session).unwrap(), (7, 2, 2));
}

#[tokio::test]
async fn failed_publication_never_announces_a_snapshot_or_masks_unknown_usage() {
    for unknown in [false, true] {
        let rig = Rig::new(true);
        let core = rig.open_core(true, true);
        let session = &rig.session.id;
        rig.input("PRIVATE-FAILURE-INPUT");
        rig.wire("local source");
        rig.store
            .record_checkpoint_ref(session, "2026-01-01", "a.txt")
            .unwrap();
        std::fs::write(
            rig.root.join("store/context_projection_checkpoints_v2"),
            b"not a directory",
        )
        .unwrap();
        let mut events = core.subscribe();
        let _round = crate::round_trace::RoundGuard::begin(session);
        let queued =
            crate::task_queue::enqueue(session, "Next offline task", "queued", "").unwrap();
        let outcome = if unknown {
            crate::round_trace::request_cancel(session);
            Err(anyhow::anyhow!(crate::tools::ModelUsageCommitUnconfirmed))
        } else {
            Ok(CompletionReason::Completed)
        };
        let error = core
            .orchestrator()
            .finalize_round(session, outcome, ToolScope::Chat)
            .await
            .unwrap_err();
        assert_eq!(
            error.is::<crate::tools::ModelUsageCommitUnconfirmed>(),
            unknown
        );
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(!events.iter().any(|event| event.kind == "turn.snapshotted"));
        let failed = events
            .iter()
            .find(|event| event.kind == "turn.snapshot_failed")
            .unwrap();
        assert_eq!(failed.payload["replayAllowed"], false);
        assert_eq!(failed.payload["barrierConfirmed"], true);
        assert_eq!(failed.payload["actionMayHaveCompleted"], true);
        assert!(!failed.payload.to_string().contains("PRIVATE-FAILURE-INPUT"));
        if unknown {
            let run = events
                .iter()
                .find(|event| event.kind == "run.error")
                .unwrap();
            assert_eq!(run.payload["completionReason"], "failed");
            assert_eq!(run.payload["code"], "model_usage_commit_unconfirmed");
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event.kind == "run.error")
                    .count(),
                1
            );
            assert_eq!(run.payload["replayAllowed"], false);
        }
        let queue = crate::task_queue::list(session);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].id, queued);
        assert_eq!(queue[0].status, "pending_recovery");
        crate::task_queue::clear(session);
        let reopened = Store::open(rig.store.root()).unwrap();
        assert!(reopened.get_session(session).is_err());
        assert!(reopened.list_turn_snapshots(session).is_err());
        assert!(reopened.drain_checkpoint_refs(session).is_err());
        assert!(reopened.finish_turn(session, "done").is_err());
        assert!(reopened.list_sessions().unwrap().is_empty());
        let db = FsDb::open(reopened.root()).unwrap();
        assert!(db
            .list_strict::<TurnSnapshot>("turn_snapshots", 4 * 1024 * 1024)
            .unwrap()
            .is_empty());
        assert!(rig
            .document("turn_recovery", &digest(session).unwrap())
            .is_file());
        assert_eq!(
            db.list_strict::<InstructionState>("instruction_checkpoints", MAX_STATE_BYTES)
                .unwrap()
                .len(),
            1,
            "只有会话起点，投影预检失败不能写入额外指令时点"
        );
        let refs: Vec<serde_json::Value> = FsDb::open(rig.store.root())
            .unwrap()
            .read_lines_complete_bounded("turn_checkpoints", session, 4096)
            .unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0]["ref"], "2026-01-01/a.txt");
    }
}

#[test]
fn sqlite_reopens_exact_checkpoint_ids_and_rejects_corrupt_rows() {
    use crate::store_sqlite::SqliteStore;
    let rig = Rig::new(false);
    let root = rig.root.join("sqlite");
    let sqlite = SqliteStore::open(&root).unwrap();
    let mut session = sqlite
        .create_session("isolated SQLite history", "fixture")
        .unwrap();
    session.workspace = Some(rig.project().into());
    sqlite.insert_session(&session).unwrap();
    let mut context = rig.context.clone();
    context.session = Some(session.id.clone());
    let ledger = InstructionStore::open_root(&root).unwrap();
    ledger.configure(true).unwrap();
    let input = sqlite
        .add_user_input(&context, "Retain original input.", None)
        .unwrap();
    let projection = ProjectionStore::open_root(&root).unwrap();
    let catalog = Catalog::wire(&session.id, "offline", &[Wire::assistant("original")]).unwrap();
    projection.remember_wire(&catalog).unwrap();
    let mut snap = TurnSnapshot {
        id: format!("{}:1:{}", session.id, new_id()),
        session_id: session.id.clone(),
        turn: 1,
        message_count: 1,
        checkpoint_ids: vec!["2026-01-01/a.txt".into()],
        prompt_tokens: 0,
        completion_tokens: 0,
        status: "done".into(),
        created_at: now_iso(),
    };
    sqlite.put_turn_snapshot(&snap).unwrap();
    let first = snap.id.clone();
    snap.id = format!("{}:1:{}", session.id, new_id());
    assert!(sqlite.put_turn_snapshot(&snap).is_err());
    sqlite.prune_turn_snapshots_after(&session.id, 0).unwrap();
    assert!(sqlite
        .put_turn_snapshot(&TurnSnapshot {
            id: first.clone(),
            ..snap.clone()
        })
        .is_err());
    let revision = projection.read(&session.id).unwrap().revision;
    projection
        .control(
            &catalog,
            revision,
            &UserControl::Pin {
                fragment_id: catalog.fragments[0].info.fragment_id.clone(),
            },
        )
        .unwrap();
    sqlite.put_turn_snapshot(&snap).unwrap();
    drop(sqlite);
    let reopened = SqliteStore::open(&root).unwrap();
    let active = reopened.list_turn_snapshots(&session.id).unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, snap.id);
    for (id, pinned) in [(&first, false), (&snap.id, true)] {
        let key = digest(&(&session.id, id)).unwrap();
        let saved: InstructionState = reopened
            .fsdb
            .get_bounded("instruction_checkpoints", &key, MAX_STATE_BYTES)
            .unwrap()
            .unwrap();
        assert!(saved.inputs.contains_key(&input.id));
        let state: crate::context_pruning::ProjectionState = reopened
            .fsdb
            .get_bounded("context_projection_checkpoints_v2", &key, 4 * 1024 * 1024)
            .unwrap()
            .unwrap();
        assert_eq!(
            state.pins.contains(&catalog.fragments[0].info.fragment_id),
            pinned
        );
    }
    let conn = rusqlite::Connection::open(root.join("store.sqlite")).unwrap();
    conn.execute(
        "UPDATE turn_snapshots SET checkpoint_ids='{' WHERE id=?1",
        [&snap.id],
    )
    .unwrap();
    assert!(reopened.list_turn_snapshots(&session.id).is_err());
    assert!(reopened.prune_turn_snapshots_after(&session.id, 0).is_err());
    conn.execute("DELETE FROM turn_snapshots WHERE id=?1", [&snap.id])
        .unwrap();
    assert!(
        reopened.list_turn_snapshots(&session.id).is_err(),
        "最后一行消失不能读作空快照"
    );
}

#[test]
fn sqlite_copies_only_complete_messages_and_aborts_damaged_legacy_import() {
    use crate::store_sqlite::SqliteStore;
    let rig = Rig::new(false);
    let root = rig.root.join("sqlite-copy");
    let sqlite = SqliteStore::open(&root).unwrap();
    let source = sqlite.create_session("source", "fixture").unwrap();
    let branch = sqlite.create_session("branch", "fixture").unwrap();
    let row = sqlite
        .add_message_full(
            &source.id,
            MessageRole::Orchestrator,
            None,
            vec![Statement::report("complete")],
            Some("local".into()),
            vec![],
            vec![crate::round_trace::TraceStep::Thinking {
                text: "local".into(),
            }],
        )
        .unwrap();
    assert!(sqlite
        .copy_messages_prefix(&source.id, &branch.id, 2)
        .is_err());
    assert!(sqlite.list_messages(&branch.id, 0).unwrap().is_empty());
    sqlite
        .copy_messages_prefix(&source.id, &branch.id, 1)
        .unwrap();
    assert!(sqlite
        .copy_messages_prefix(&source.id, &branch.id, 1)
        .is_err());
    drop(sqlite);
    let reopened = SqliteStore::open(&root).unwrap();
    let copied = reopened.list_messages(&branch.id, 0).unwrap();
    assert_eq!(copied.len(), 1);
    assert_eq!(copied[0].turn, Some(1));
    assert_ne!(copied[0].id, row.id);
    assert_eq!(copied[0].session_id, branch.id);
    assert_eq!(
        digest(&copied[0].steps).unwrap(),
        digest(&row.steps).unwrap()
    );
    assert_eq!(reopened.list_messages(&source.id, 0).unwrap()[0].id, row.id);

    // 只把夹具内的旧格式会话与损坏原文放进新的迁移副本。
    let copy = rig.root.join("damaged-legacy-copy");
    let legacy = FsDb::open(&copy).unwrap();
    legacy.put("sessions", &source.id, &source).unwrap();
    legacy.append_line("messages", &source.id, &row).unwrap();
    legacy
        .append_line("messages", &source.id, &json!({"incomplete":true}))
        .unwrap();
    let log = copy.join("messages").join(format!("{}.jsonl", source.id));
    let before = std::fs::read(&log).unwrap();
    assert!(SqliteStore::open(&copy).is_err());
    assert_eq!(std::fs::read(log).unwrap(), before);
    let conn = rusqlite::Connection::open(copy.join("store.sqlite")).unwrap();
    for table in ["sessions", "messages", "turn_snapshots", "meta"] {
        let count: usize = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0, "{table}: 导入失败不得遗留半份历史或已迁移标记");
    }
}
