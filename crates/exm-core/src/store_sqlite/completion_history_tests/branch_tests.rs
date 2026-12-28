use super::*;
use crate::context_pruning::{digest, ProjectionState};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

// Independent serialization of the original five fields, in their original order.
#[derive(Serialize, Deserialize)]
struct LegacySeal {
    prefix: String,
    completed: Option<completed_exchange::CompletedExchange>,
    cycle: Option<crate::store::cycle::CycleState>,
    instruction: Option<String>,
    projection: Option<String>,
}

fn install_legacy_seals(
    store: &SqliteStore,
    session: &str,
    mut amend: impl FnMut(&mut LegacySeal),
) -> Vec<String> {
    let turns = store.list_turn_snapshots(session).unwrap();
    let conn = store.conn.lock();
    let source: String = conn
        .query_row(
            "SELECT state FROM completion_sources WHERE session_id=?1",
            [session],
            |row| row.get(0),
        )
        .unwrap();
    let seals = turns
        .iter()
        .map(|turn| {
            let raw: String = conn
                .query_row(
                    "SELECT completion_seal FROM turn_snapshots WHERE id=?1",
                    [&turn.id],
                    |row| row.get(0),
                )
                .unwrap();
            let mut old: LegacySeal = serde_json::from_str(&raw).unwrap();
            amend(&mut old);
            let raw = serde_json::to_string(&old).unwrap();
            conn.execute(
                "UPDATE turn_snapshots SET completion_seal=?2 WHERE id=?1",
                params![turn.id, raw],
            )
            .unwrap();
            raw
        })
        .collect::<Vec<_>>();
    let payload = format!(
        "[{},{},{},[{}]]",
        serde_json::to_string(session).unwrap(),
        source,
        serde_json::to_string(&turns).unwrap(),
        seals.join(",")
    );
    let manifest = format!("{:x}", Sha256::digest(payload.as_bytes()));
    conn.execute(
        "UPDATE meta SET v=?2 WHERE k='completion-head:' || ?1",
        params![session, manifest],
    )
    .unwrap();
    seals
}

#[tokio::test]
async fn legacy_manifest_survives_reopen_and_missing_summary_does_not_become_empty_proof() {
    let (fixture, store) = Fixture::new();
    let id = &fixture.session;
    store
        .initialize_compaction_cycle(&store.completed_exchange_history(id).unwrap())
        .unwrap();
    answer(&store, id).await;
    store
        .publish_compaction_summary(
            &store.completed_exchange_history(id).unwrap(),
            "old summary",
            2,
        )
        .unwrap();
    let selected = answer(&store, id).await;
    let original = install_legacy_seals(&store, id, |_| {});
    assert!(original
        .iter()
        .all(|s| !s.contains("\"ledger\"") && !s.contains("\"summary\"")));
    drop(store);
    let store = fixture.reopen();
    assert_eq!(
        store
            .compaction_cycle_progress(id)
            .unwrap()
            .completed_turns(),
        1
    );
    assert_eq!(
        store
            .completed_exchange_history(id)
            .unwrap()
            .verified_answer_count(),
        2
    );
    let branch = branch_target(&store, id, selected.turn);
    store
        .copy_messages_prefix(id, &branch.id, selected.message_count)
        .unwrap();
    assert!(store.compaction_cycle_progress(&branch.id).is_err());
    assert!(store
        .get_session(&branch.id)
        .unwrap()
        .unwrap()
        .rolling_summary
        .is_none());
    let current = store.completed_exchange_history(id).unwrap();
    store.restore_turn(&current, selected.turn).unwrap();
    assert!(store.compaction_cycle_progress(id).is_err());
    assert!(store
        .get_session(id)
        .unwrap()
        .unwrap()
        .rolling_summary
        .is_none());
    let raw: String = store
        .conn
        .lock()
        .query_row(
            "SELECT completion_seal FROM turn_snapshots WHERE id=?1",
            [&selected.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(raw, original[1]);
}

#[tokio::test]
async fn repeated_settlement_after_ledger_edit_preserves_both_versions() {
    let (fixture, store) = Fixture::new();
    let session = &fixture.session;
    let start = store.capture_exchange_start(session).unwrap().unwrap();
    completed_exchange::scope_from(Some(start), async {
        let (user, reply) = write_pair(&store, session)?;
        completed_exchange::input(&user, InputKind::Interactive);
        completed_exchange::reply(&reply, CompletionReason::Completed);
        let mut ledger = store.ledger_of(session)?;
        ledger.task.goal = "at checkpoint".into();
        store.update_ledger(session, &ledger)?;
        let snap = snapshot(&store, session, "done")?;
        store.put_turn_snapshot(&snap)?;
        let original = store.completed_exchange_history(session)?;
        ledger.task.goal = "edited later".into();
        store.update_ledger(session, &ledger)?;
        store.put_turn_snapshot(&snap)?;
        assert_eq!(store.completed_exchange_history(session)?, original);
        assert_eq!(store.ledger_of(session)?.task.goal, "edited later");
        let branch = branch_target(&store, session, snap.turn);
        store.copy_messages_prefix(session, &branch.id, snap.message_count)?;
        assert_eq!(store.ledger_of(&branch.id)?.task.goal, "at checkpoint");
        assert_eq!(store.ledger_of(session)?.task.goal, "edited later");
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn extra_checkpoint_files_are_rejected_before_publishing_a_branch() {
    for projection in [false, true] {
        let (fixture, store) = Fixture::new();
        let session = &fixture.session;
        let project = fixture.root.canonicalize().unwrap().display().to_string();
        let mut parent = store.get_session(session).unwrap().unwrap();
        parent.workspace = Some(project.clone());
        store.insert_session(&parent).unwrap();
        let snap = answer(&store, session).await;
        let before = store.completed_exchange_history(session).unwrap();
        let branch = branch_target(&store, session, snap.turn);
        let key = digest(&(session, &snap.id)).unwrap();
        if projection {
            store
                .fsdb
                .put(
                    "context_projection_checkpoints_v2",
                    &key,
                    &ProjectionState::empty(session),
                )
                .unwrap();
        } else {
            let state =
                crate::instruction_memory::InstructionState::empty(session, &project, "disabled");
            store
                .fsdb
                .put("instruction_checkpoints", &key, &state)
                .unwrap();
        }
        let error = store
            .copy_messages_prefix(session, &branch.id, snap.message_count)
            .unwrap_err();
        assert!(
            error.to_string().contains(if projection {
                "投影检查点"
            } else {
                "指令检查点"
            }),
            "{error:#}"
        );
        drop(store);
        let store = fixture.reopen();
        assert!(store.instruction_messages(&branch.id).unwrap().is_empty());
        assert!(store.completed_exchange_history(&branch.id).is_err());
        assert_eq!(store.completed_exchange_history(session).unwrap(), before);
        assert!(!store
            .fsdb
            .exists("context_projections", &branch.id)
            .unwrap());
        assert!(!store
            .fsdb
            .exists("instruction_memories", &branch.id)
            .unwrap());
    }
}

#[tokio::test]
async fn selected_instruction_and_projection_are_remapped_together_or_neither_is_published() {
    use crate::context_pruning::{
        history_source_version, Decision, ProjectionAction, ProjectionStore,
    };
    use crate::instruction_memory::{InstructionState, InstructionStore};
    use serde_json::json;

    let (fixture, store) = Fixture::new();
    let id = &fixture.session;
    let project = fixture.root.canonicalize().unwrap().display().to_string();
    let mut parent = store.get_session(id).unwrap().unwrap();
    parent.workspace = Some(project.clone());
    store.insert_session(&parent).unwrap();
    let snap = answer(&store, id).await;
    let original = store.instruction_messages(id).unwrap();
    let input = &original[0];
    let version = digest(&(&input.id, &input.role, &input.agent_id, &input.statements)).unwrap();
    let text = &input.statements[0].text;
    let instruction: InstructionState = serde_json::from_value(json!({
        "format": 1, "sessionId": id, "project": project, "revision": 1,
        "generation": "disabled", "taskRef": "task-fixture", "closed": false,
        "inputs": { (input.id.clone()): {
            "messageId": input.id, "sourceVersion": version,
            "authority": {"session": id, "project": project, "entry": "chat", "actor": "fixture"},
            "text": text, "taskRef": "task-fixture", "generation": "disabled",
            "order": 1, "processed": true, "attempt": "original-attempt"
        }},
        "entries": { "rule": {
            "id": "rule", "sessionId": id, "actor": "fixture", "scope": {"kind":"session"},
            "kind": "goal", "text": text, "status": "active", "pinned": true, "revision": 1,
            "sources": [{ "messageId": input.id, "sourceVersion": version, "start": 0, "end": text.chars().count() }],
            "supersedes": null, "evidence": []
        }},
        "history": [{"id": "event", "revision": 1, "action": "input_accepted", "actor": "fixture", "ids": [input.id], "at": "fixture"}]
    })).unwrap();
    instruction.validate(id).unwrap();
    instruction.verify_sources(&original).unwrap();
    assert!(!serde_json::to_string(&instruction)
        .unwrap()
        .contains("attemptOrigin"));
    let mut projection = ProjectionState::empty(id);
    projection.revision = 1;
    let fragment = format!("h-{}", digest(&original[1].id).unwrap());
    projection.pins.insert(fragment.clone());
    projection.decisions.insert(
        fragment,
        Decision {
            action: ProjectionAction::Keep,
            reason: "selected".into(),
            source_version: history_source_version(&original[1]).unwrap(),
        },
    );
    let key = digest(&(id, &snap.id)).unwrap();
    store
        .fsdb
        .put("instruction_memories", id, &instruction)
        .unwrap();
    store
        .fsdb
        .put("instruction_checkpoints", &key, &instruction)
        .unwrap();
    store
        .fsdb
        .put("context_projections", id, &projection)
        .unwrap();
    store
        .fsdb
        .put("context_projection_checkpoints_v2", &key, &projection)
        .unwrap();
    install_legacy_seals(&store, id, |seal| {
        seal.projection = Some(digest(&projection).unwrap());
        seal.instruction = Some(digest(&instruction).unwrap());
    });
    let branch = branch_target(&store, id, 1);
    let result = store.copy_messages_prefix(id, &branch.id, snap.message_count);
    if cfg!(unix) {
        assert_eq!(result.unwrap(), 2);
        drop(store);
        let store = fixture.reopen();
        let copies = store.instruction_messages(&branch.id).unwrap();
        let restored = InstructionStore::open_root(&fixture.root)
            .unwrap()
            .read(&branch.id, &project)
            .unwrap();
        restored.verify_sources(&copies).unwrap();
        assert_ne!(copies[0].id, input.id);
        assert_eq!(
            restored.inputs[&copies[0].id].attempt_origin.as_deref(),
            Some(version.as_str())
        );
        assert_eq!(restored.entries["rule"].sources[0].message_id, copies[0].id);
        assert_eq!(restored.history[0].ids, vec![copies[0].id.clone()]);
        let projected = ProjectionStore::open_root(&fixture.root)
            .unwrap()
            .read(&branch.id)
            .unwrap();
        let copied = format!("h-{}", digest(&copies[1].id).unwrap());
        assert!(projected.pins.contains(&copied));
        assert_eq!(
            projected.decisions[&copied].source_version,
            history_source_version(&copies[1]).unwrap()
        );
        assert_eq!(
            store
                .completed_exchange_history(&branch.id)
                .unwrap()
                .verified_answer_count(),
            1
        );
    } else {
        let error = result.unwrap_err();
        assert!(
            error.to_string().contains("不支持耐久跨文件分支"),
            "{error:#}"
        );
        drop(store);
        let store = fixture.reopen();
        assert!(store.instruction_messages(&branch.id).unwrap().is_empty());
        assert!(!store
            .fsdb
            .exists("instruction_memories", &branch.id)
            .unwrap());
        assert!(!store
            .fsdb
            .exists("context_projections", &branch.id)
            .unwrap());
        assert_eq!(
            store
                .completed_exchange_history(id)
                .unwrap()
                .verified_answer_count(),
            1
        );
    }
}
