//! SQLite 原生完成依据和周期回归。只用隔离数据根与合成问答，不调用模型。
use super::*;
use crate::compaction::progress::{CompletionHistoryUnavailable, CycleBaselineSource};
use crate::store::completed_exchange::{self, InputKind};

fn fixture_root(suffix: &str) -> PathBuf {
    let root = if cfg!(unix) {
        PathBuf::from("/tmp/opencode")
    } else {
        std::env::temp_dir()
    };
    root.join(format!("exm-sqlite-completion-{suffix}"))
}

#[cfg(unix)]
fn isolated_root(name: &str) -> PathBuf {
    fixture_root(&format!("{name}-{}", new_id()))
}

struct Fixture {
    root: PathBuf,
    session: String,
}

impl Fixture {
    fn new() -> (Self, SqliteStore) {
        let root = fixture_root(&new_id());
        let store = SqliteStore::open(&root).unwrap();
        let session = store
            .create_session("synthetic SQLite history", "fixture")
            .unwrap()
            .id;
        (Self { root, session }, store)
    }

    fn reopen(&self) -> SqliteStore {
        SqliteStore::open(&self.root).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn snapshot(store: &SqliteStore, session: &str, status: &str) -> Result<TurnSnapshot> {
    let turn = store.list_turn_snapshots(session)?.len() + 1;
    Ok(TurnSnapshot {
        id: format!("{session}:{turn}:{}", new_id()),
        session_id: session.to_owned(),
        turn,
        message_count: store.instruction_messages(session)?.len(),
        checkpoint_ids: Vec::new(),
        prompt_tokens: 0,
        completion_tokens: 0,
        status: status.into(),
        created_at: now_iso(),
    })
}

fn write_pair(store: &SqliteStore, session: &str) -> Result<(ChatMessage, ChatMessage)> {
    let user = store.add_message(
        session,
        MessageRole::User,
        None,
        vec![Statement::report("synthetic input")],
    )?;
    let reply = store.add_message(
        session,
        MessageRole::Orchestrator,
        Some("fixture"),
        vec![Statement::report("synthetic reply")],
    )?;
    Ok((user, reply))
}

async fn settle(store: &SqliteStore, session: &str, status: &str, replay: bool) -> TurnSnapshot {
    let start = store
        .capture_exchange_start(session)
        .unwrap()
        .expect("registered SQLite source");
    completed_exchange::scope_from(Some(start), async {
        let (user, reply) = write_pair(store, session)?;
        completed_exchange::input(&user, InputKind::Interactive);
        completed_exchange::reply(&reply, CompletionReason::Completed);
        let snap = snapshot(store, session, status)?;
        store.put_turn_snapshot(&snap)?;
        if replay {
            store.put_turn_snapshot(&snap)?;
            let mut changed = snap.clone();
            changed.prompt_tokens += 1;
            assert!(store.put_turn_snapshot(&changed).is_err());
        }
        Ok(snap)
    })
    .await
    .unwrap()
}

async fn answer(store: &SqliteStore, session: &str) -> TurnSnapshot {
    settle(store, session, "done", false).await
}

fn branch_target(store: &SqliteStore, session: &str, turn: usize) -> Session {
    let mut child = store.get_session(session).unwrap().unwrap();
    child.id = new_id();
    child.parent_session = Some(session.into());
    child.parent_upto = Some(turn);
    child.rolling_summary = None;
    child.summary_cursor = None;
    child.summary_upto = None;
    store.insert_session(&child).unwrap();
    child
}

#[path = "completion_history_tests/branch_tests.rs"]
mod branch_tests;

#[tokio::test]
async fn sqlite_undo_and_edit_reuse_only_the_turn_number_and_preserve_usage() {
    let (fixture, store) = Fixture::new();
    let id = &fixture.session;
    store
        .initialize_compaction_cycle(&store.completed_exchange_history(id).unwrap())
        .unwrap();
    answer(&store, id).await;
    store
        .mutate_ledger(id, |l| l.risk.blockers.push("kept".into()))
        .unwrap();
    let second = answer(&store, id).await;
    let selected = store.completed_exchange_history(id).unwrap();
    store
        .mutate_ledger(id, |l| l.risk.blockers.push("future".into()))
        .unwrap();
    let third = answer(&store, id).await;
    store.add_usage(id, 57, 21, "fixture").unwrap();
    let history = store.completed_exchange_history(id).unwrap();
    store
        .publish_compaction_summary(&history, "future summary", 2)
        .unwrap();
    let fourth = answer(&store, id).await;
    assert!(store.restore_turn(&selected, 2).is_err());
    let current = store.completed_exchange_history(id).unwrap();
    assert!(store.restore_turn(&current, 5).is_err());
    let retired = store.restore_turn(&current, 2).unwrap();
    assert_eq!(
        retired.iter().map(|t| &t.id).collect::<Vec<_>>(),
        [&fourth.id, &third.id]
    );
    assert_eq!(store.usage_total(id), (57, 21, 1));
    assert_eq!(store.ledger_of(id).unwrap().risk.blockers, ["kept"]);
    assert_eq!(
        store.instruction_messages(id).unwrap().len(),
        second.message_count
    );
    assert_eq!(store.list_archived_messages(id).unwrap().len(), 4);
    assert!(store
        .get_session(id)
        .unwrap()
        .unwrap()
        .rolling_summary
        .is_none());
    assert_eq!(
        store
            .compaction_cycle_progress(id)
            .unwrap()
            .completed_turns(),
        2
    );
    assert!(store.restore_turn(&current, 2).is_err());
    assert!(store.put_turn_snapshot(&third).is_err());
    drop(store);
    let store = fixture.reopen();
    let replacement = answer(&store, id).await;
    assert_eq!(replacement.turn, third.turn);
    assert_ne!(replacement.id, third.id);
    let rewritten = store.completed_exchange_history(id).unwrap();
    assert!(rewritten
        .completed_since(&selected.baseline_cursor().unwrap())
        .is_err());
    assert!(rewritten
        .completed_since(&current.baseline_cursor().unwrap())
        .is_err());
    assert_eq!(
        store
            .compaction_cycle_progress(id)
            .unwrap()
            .completed_turns(),
        3
    );
    assert_eq!(store.usage_total(id), (57, 21, 1));
}

#[tokio::test]
async fn sqlite_restores_the_selected_summary_and_distinguishes_an_older_unknown_cycle() {
    let (fixture, store) = Fixture::new();
    let id = &fixture.session;
    let legacy = answer(&store, id).await;
    store
        .initialize_compaction_cycle(&store.completed_exchange_history(id).unwrap())
        .unwrap();
    answer(&store, id).await;
    store
        .publish_compaction_summary(
            &store.completed_exchange_history(id).unwrap(),
            "selected",
            2,
        )
        .unwrap();
    let third = answer(&store, id).await;
    store
        .publish_compaction_summary(&store.completed_exchange_history(id).unwrap(), "later", 4)
        .unwrap();
    answer(&store, id).await;
    store
        .restore_turn(&store.completed_exchange_history(id).unwrap(), third.turn)
        .unwrap();
    let restored = store.get_session(id).unwrap().unwrap();
    assert_eq!(restored.rolling_summary.as_deref(), Some("selected"));
    assert_eq!(restored.summary_upto, Some(2));
    assert_eq!(
        store
            .compaction_cycle_progress(id)
            .unwrap()
            .completed_turns(),
        1
    );
    store
        .restore_turn(&store.completed_exchange_history(id).unwrap(), legacy.turn)
        .unwrap();
    assert!(store.compaction_cycle_progress(id).is_err());
    assert!(store
        .initialize_compaction_cycle(&store.completed_exchange_history(id).unwrap())
        .is_err());
    assert!(store
        .get_session(id)
        .unwrap()
        .unwrap()
        .rolling_summary
        .is_none());
}

#[tokio::test]
async fn sqlite_zero_turn_fork_and_complete_reset_never_borrow_a_future_summary() {
    let (fixture, store) = Fixture::new();
    let parent = &fixture.session;
    store
        .initialize_compaction_cycle(&store.completed_exchange_history(parent).unwrap())
        .unwrap();
    answer(&store, parent).await;
    answer(&store, parent).await;
    store
        .publish_compaction_summary(
            &store.completed_exchange_history(parent).unwrap(),
            "later",
            2,
        )
        .unwrap();
    let original = store.completed_exchange_history(parent).unwrap();
    let zero = branch_target(&store, parent, 0);
    assert!(store.copy_messages_prefix(parent, &zero.id, 1).is_err());
    store.copy_messages_prefix(parent, &zero.id, 0).unwrap();
    assert_eq!(
        store
            .compaction_cycle_progress(&zero.id)
            .unwrap()
            .completed_turns(),
        0
    );
    assert!(store
        .get_session(&zero.id)
        .unwrap()
        .unwrap()
        .rolling_summary
        .is_none());
    assert_eq!(answer(&store, &zero.id).await.turn, 1);
    let branch = branch_target(&store, parent, 2);
    store.copy_messages_prefix(parent, &branch.id, 4).unwrap();
    answer(&store, &branch.id).await;
    store
        .restore_turn(&store.completed_exchange_history(&branch.id).unwrap(), 0)
        .unwrap();
    assert_eq!(store.list_archived_messages(&branch.id).unwrap().len(), 6);
    assert_eq!(
        store
            .compaction_cycle_progress(&branch.id)
            .unwrap()
            .completed_turns(),
        0
    );
    assert_eq!(store.completed_exchange_history(parent).unwrap(), original);
    store.restore_turn(&original, 0).unwrap();
    drop(store);
    let store = fixture.reopen();
    assert_eq!(
        store
            .compaction_cycle_progress(parent)
            .unwrap()
            .completed_turns(),
        0
    );
    assert!(store
        .get_session(parent)
        .unwrap()
        .unwrap()
        .rolling_summary
        .is_none());
    for session in [parent, &branch.id] {
        assert_eq!(answer(&store, session).await.turn, 1);
        assert_eq!(
            store
                .compaction_cycle_progress(session)
                .unwrap()
                .completed_turns(),
            1
        );
    }
}

#[tokio::test]
async fn sqlite_failed_undo_rolls_back_every_table_and_does_not_retire_the_turn() {
    let (fixture, store) = Fixture::new();
    let id = &fixture.session;
    store
        .initialize_compaction_cycle(&store.completed_exchange_history(id).unwrap())
        .unwrap();
    answer(&store, id).await;
    let second = answer(&store, id).await;
    let history = store.completed_exchange_history(id).unwrap();
    store.conn.lock().execute_batch("CREATE TEMP TRIGGER reject_undo AFTER UPDATE ON meta
        WHEN OLD.k LIKE 'completion-head:%' BEGIN SELECT RAISE(ABORT,'synthetic-undo-failure'); END;").unwrap();
    let err = store.restore_turn(&history, 1).unwrap_err();
    assert!(format!("{err:#}").contains("synthetic-undo-failure"));
    drop(store);
    let store = fixture.reopen();
    assert_eq!(store.completed_exchange_history(id).unwrap(), history);
    assert_eq!(
        store.latest_turn_snapshot(id).unwrap().unwrap().id,
        second.id
    );
    assert_eq!(
        store
            .compaction_cycle_progress(id)
            .unwrap()
            .completed_turns(),
        2
    );
    assert!(store.list_archived_messages(id).unwrap().is_empty());
    assert_eq!(store.restore_turn(&history, 1).unwrap().len(), 1);
}

#[tokio::test]
async fn sqlite_branch_uses_only_the_selected_checkpoint_and_remaps_summary_ids() {
    let (fixture, store) = Fixture::new();
    let parent = &fixture.session;
    store
        .initialize_compaction_cycle(&store.completed_exchange_history(parent).unwrap())
        .unwrap();
    answer(&store, parent).await;
    settle(&store, parent, "failed", false).await;
    let third = answer(&store, parent).await;
    let before = store.completed_exchange_history(parent).unwrap();
    let published = store
        .publish_compaction_summary(&before, "one confirmed", 2)
        .unwrap();
    let fourth = answer(&store, parent).await;
    let parent_rows = store.instruction_messages(parent).unwrap();
    let original = store.completed_exchange_history(parent).unwrap();
    let early = branch_target(&store, parent, 2);
    store.copy_messages_prefix(parent, &early.id, 4).unwrap();
    assert_eq!(
        store
            .compaction_cycle_progress(&early.id)
            .unwrap()
            .completed_turns(),
        1
    );
    assert!(store
        .get_session(&early.id)
        .unwrap()
        .unwrap()
        .rolling_summary
        .is_none());
    assert_eq!(
        store
            .completed_exchange_history(&early.id)
            .unwrap()
            .verified_answer_count(),
        1
    );
    let child = branch_target(&store, parent, 4);
    store
        .copy_messages_prefix(parent, &child.id, fourth.message_count)
        .unwrap();
    let copied = store.instruction_messages(&child.id).unwrap();
    assert!(copied
        .iter()
        .zip(&parent_rows)
        .all(|(a, b)| a.id != b.id && a.session_id == child.id));
    let session = store.get_session(&child.id).unwrap().unwrap();
    assert_eq!(session.summary_cursor.as_ref(), Some(&copied[1].id));
    assert_eq!(session.summary_upto, Some(2));
    assert_eq!(session.rolling_summary.as_deref(), Some("one confirmed"));
    let current = store.completed_exchange_history(&child.id).unwrap();
    assert_eq!(current.verified_answer_count(), 3);
    assert_eq!(
        current.baseline_cursor().unwrap().snapshot_id(),
        Some(fourth.id.as_str())
    );
    assert!(current.completed_since(published.baseline()).is_err());
    let branch = store.compaction_cycle_progress(&child.id).unwrap();
    assert_eq!(branch.baseline().snapshot_id(), Some(third.id.as_str()));
    assert_eq!(branch.completed_turns(), 1);
    assert_ne!(branch.revision_id(), published.revision_id());
    assert!(store.list_turn_snapshots(&child.id).unwrap().is_empty());
    let first = answer(&store, &child.id).await;
    assert_eq!(first.turn, 1);
    assert_eq!(store.completed_exchange_history(parent).unwrap(), original);
    store
        .publish_compaction_summary(&original, "future", 6)
        .unwrap();
    drop(store);
    let store = fixture.reopen();
    assert_eq!(
        store
            .compaction_cycle_progress(&child.id)
            .unwrap()
            .completed_turns(),
        2
    );
    let nested = branch_target(&store, &child.id, 1);
    store
        .copy_messages_prefix(&child.id, &nested.id, first.message_count)
        .unwrap();
    assert_eq!(
        store
            .compaction_cycle_progress(&nested.id)
            .unwrap()
            .completed_turns(),
        2
    );
    let cp = store.completed_exchange_history(&child.id).unwrap();
    store
        .publish_compaction_summary(&cp, "child only", 6)
        .unwrap();
    assert_eq!(
        store
            .compaction_cycle_progress(&child.id)
            .unwrap()
            .completed_turns(),
        0
    );
    assert_eq!(
        store
            .get_session(parent)
            .unwrap()
            .unwrap()
            .rolling_summary
            .as_deref(),
        Some("future")
    );
    assert_eq!(
        store
            .get_session(&nested.id)
            .unwrap()
            .unwrap()
            .rolling_summary
            .as_deref(),
        Some("one confirmed")
    );
    assert_eq!(
        store
            .compaction_cycle_progress(&nested.id)
            .unwrap()
            .completed_turns(),
        2
    );
}

#[tokio::test]
async fn sqlite_branch_refuses_wrong_scope_bad_prefix_and_partial_publication() {
    let (fixture, store) = Fixture::new();
    let parent = &fixture.session;
    let snap = answer(&store, parent).await;
    let mut wrong = branch_target(&store, parent, 1);
    wrong.group_id = "other".into();
    store.insert_session(&wrong).unwrap();
    assert!(store
        .copy_messages_prefix(parent, &wrong.id, snap.message_count)
        .is_err());
    let target = branch_target(&store, parent, 1);
    assert!(store.copy_messages_prefix(parent, &target.id, 1).is_err());
    assert!(store.instruction_messages(&target.id).unwrap().is_empty());
    store.conn.lock().execute_batch(
        "CREATE TEMP TRIGGER reject_branch AFTER UPDATE ON meta WHEN OLD.k LIKE 'completion-head:%'
         BEGIN SELECT RAISE(ABORT,'synthetic-branch-failure'); END;"
    ).unwrap();
    let err = store
        .copy_messages_prefix(parent, &target.id, 2)
        .unwrap_err();
    assert!(format!("{err:#}").contains("synthetic-branch-failure"));
    drop(store);
    let store = fixture.reopen();
    assert!(store.instruction_messages(&target.id).unwrap().is_empty());
    assert!(store.completed_exchange_history(&target.id).is_err());
    store.copy_messages_prefix(parent, &target.id, 2).unwrap();
    let history = store.completed_exchange_history(&target.id).unwrap();
    let upgraded = store.initialize_compaction_cycle(&history).unwrap();
    assert_eq!(upgraded.source(), CycleBaselineSource::Upgrade);
    assert_eq!(upgraded.baseline().snapshot_id(), Some(snap.id.as_str()));
    assert!(store.truncate_messages(&target.id, 1).is_err());
    store
        .conn
        .lock()
        .execute(
            "UPDATE messages SET agent_id='changed' WHERE session_id=?1 AND seq=2",
            [&target.id],
        )
        .unwrap();
    assert!(store.compaction_cycle_progress(&target.id).is_err());
    assert!(store.capture_exchange_start(&target.id).is_err());
    assert_eq!(
        store
            .completed_exchange_history(parent)
            .unwrap()
            .verified_answer_count(),
        1
    );
}

#[tokio::test]
async fn sqlite_unbound_copy_cannot_guess_answers_from_a_matching_count() {
    let (fixture, store) = Fixture::new();
    let snap = answer(&store, &fixture.session).await;
    let target = store.create_session("unmanaged", "fixture").unwrap();
    store
        .copy_messages_prefix(&fixture.session, &target.id, snap.message_count)
        .unwrap();
    let error = store.completed_exchange_history(&target.id).unwrap_err();
    assert!(matches!(
        error.downcast_ref::<CompletionHistoryUnavailable>(),
        Some(CompletionHistoryUnavailable::Inherited)
    ));
}

#[tokio::test]
async fn sqlite_summary_commit_advances_the_cycle_independently_of_coverage() {
    let (fixture, store) = Fixture::new();
    let session = &fixture.session;
    let origin = store.completed_exchange_history(session).unwrap();
    store.initialize_compaction_cycle(&origin).unwrap();
    for _ in 0..8 {
        answer(&store, session).await;
    }
    let before = store.completed_exchange_history(session).unwrap();
    let rows = store.instruction_messages(session).unwrap();
    let eighth = store.latest_turn_snapshot(session).unwrap().unwrap();
    for (summary, upto) in [("  ", 6), ("split", 5), ("past end", 18), ("none", 0)] {
        assert!(store
            .publish_compaction_summary(&before, summary, upto)
            .is_err());
        assert_eq!(store.completed_exchange_history(session).unwrap(), before);
        assert_eq!(
            store
                .compaction_cycle_progress(session)
                .unwrap()
                .completed_turns(),
            8
        );
    }
    let published = store
        .publish_compaction_summary(&before, "first three", 6)
        .unwrap();
    assert_eq!(published.source(), CycleBaselineSource::Governance);
    assert_eq!(published.baseline().snapshot_id(), Some(eighth.id.as_str()));
    assert_eq!(published.completed_turns(), 0);
    assert_eq!(published.revision(), 2);
    assert!(store
        .publish_compaction_summary(&before, "late", 8)
        .is_err());
    drop(store);
    let store = fixture.reopen();
    assert_eq!(store.compaction_cycle_progress(session).unwrap(), published);
    for _ in 0..2 {
        answer(&store, session).await;
    }
    let after = store.get_session(session).unwrap().unwrap();
    assert_eq!(after.rolling_summary.as_deref(), Some("first three"));
    assert_eq!(after.summary_cursor.as_ref(), Some(&rows[5].id));
    assert_eq!(after.summary_upto, Some(6));
    let actual = store.instruction_messages(session).unwrap();
    assert_eq!(
        crate::context_pruning::digest(&&actual[..16]).unwrap(),
        before.message_prefix()
    );
    let history = store.completed_exchange_history(session).unwrap();
    assert_eq!(history.verified_answer_count(), 10);
    for upto in [4, 6] {
        assert!(store
            .publish_compaction_summary(&history, "unchanged", upto)
            .is_err());
    }
    assert_eq!(
        store
            .compaction_cycle_progress(session)
            .unwrap()
            .completed_turns(),
        2
    );
}

#[tokio::test]
async fn sqlite_summary_and_cycle_roll_back_together_on_failed_receipt() {
    let (fixture, store) = Fixture::new();
    let session = &fixture.session;
    store
        .initialize_compaction_cycle(&store.completed_exchange_history(session).unwrap())
        .unwrap();
    answer(&store, session).await;
    let before = store.completed_exchange_history(session).unwrap();
    let progress = store.compaction_cycle_progress(session).unwrap();
    store.conn.lock().execute_batch(
        "CREATE TEMP TRIGGER reject_summary BEFORE UPDATE ON meta WHEN OLD.k LIKE 'completion-head:%'
         BEGIN SELECT RAISE(ABORT,'synthetic-publication-failure'); END;"
    ).unwrap();
    let error = store
        .publish_compaction_summary(&before, "one", 2)
        .unwrap_err();
    assert!(format!("{error:#}").contains("synthetic-publication-failure"));
    drop(store);
    let store = fixture.reopen();
    assert_eq!(store.completed_exchange_history(session).unwrap(), before);
    assert_eq!(store.compaction_cycle_progress(session).unwrap(), progress);
    assert!(store
        .get_session(session)
        .unwrap()
        .unwrap()
        .rolling_summary
        .is_none());
    write_pair(&store, session).unwrap();
    assert!(store
        .publish_compaction_summary(&before, "stale rows", 2)
        .is_err());
    assert_eq!(store.compaction_cycle_progress(session).unwrap(), progress);
}

#[tokio::test]
async fn sqlite_concurrent_publishers_only_one_can_consume_a_history_version() {
    let (fixture, store) = Fixture::new();
    let session = &fixture.session;
    store
        .initialize_compaction_cycle(&store.completed_exchange_history(session).unwrap())
        .unwrap();
    answer(&store, session).await;
    let version = store.completed_exchange_history(session).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let other = fixture.reopen();
    let launch = |db: &SqliteStore, text: &'static str| {
        barrier.wait();
        db.publish_compaction_summary(&version, text, 2)
            .map(|_| text)
    };
    let winner = std::thread::scope(|scope| {
        let a = scope.spawn(|| launch(&store, "A"));
        let b = launch(&other, "B");
        let accepted: Vec<_> = [a.join().unwrap(), b].into_iter().flatten().collect();
        assert_eq!(accepted.len(), 1);
        accepted[0]
    });
    assert_eq!(
        store
            .get_session(session)
            .unwrap()
            .unwrap()
            .rolling_summary
            .as_deref(),
        Some(winner)
    );
    assert_eq!(
        other.compaction_cycle_progress(session).unwrap().revision(),
        2
    );
}

#[tokio::test]
async fn sqlite_summary_within_active_attempt_does_not_lose_or_double_count_the_answer() {
    let (fixture, store) = Fixture::new();
    let session = &fixture.session;
    store
        .initialize_compaction_cycle(&store.completed_exchange_history(session).unwrap())
        .unwrap();
    answer(&store, session).await;
    let start = store.capture_exchange_start(session).unwrap();
    completed_exchange::scope_from(start, async {
        let user = store.add_message(
            session,
            MessageRole::User,
            None,
            vec![Statement::report("current")],
        )?;
        completed_exchange::input(&user, InputKind::Interactive);
        let version = store.completed_exchange_history(session)?;
        assert!(store
            .publish_compaction_summary(&version, "current is protected", 3)
            .is_err());
        store.publish_compaction_summary(&version, "previous", 2)?;
        let reply = store.add_message(
            session,
            MessageRole::Orchestrator,
            None,
            vec![Statement::report("delivered")],
        )?;
        completed_exchange::reply(&reply, CompletionReason::Completed);
        let snap = snapshot(&store, session, "done")?;
        store.put_turn_snapshot(&snap)?;
        store.put_turn_snapshot(&snap)
    })
    .await
    .unwrap();
    assert_eq!(
        store
            .compaction_cycle_progress(session)
            .unwrap()
            .completed_turns(),
        1
    );
    assert_eq!(
        store
            .completed_exchange_history(session)
            .unwrap()
            .verified_answer_count(),
        2
    );
}

#[tokio::test]
async fn sqlite_old_done_is_not_a_verified_answer_or_a_new_empty_origin() {
    let (fixture, store) = Fixture::new();
    let session = &fixture.session;
    let empty = store.completed_exchange_history(session).unwrap();
    assert_eq!(empty.verified_answer_count(), 0);
    assert!(empty.baseline_cursor().unwrap().snapshot_id().is_none());
    assert!(store
        .compaction_cycle_progress(session)
        .unwrap_err()
        .is::<CompletionHistoryUnavailable>());
    write_pair(&store, session).unwrap();
    let mut old = snapshot(&store, session, "done").unwrap();
    old.id = format!("{session}:1");
    store.put_turn_snapshot(&old).unwrap();
    let original = serde_json::to_vec(&old).unwrap();
    drop(store);
    let reopened = fixture.reopen();
    let legacy = reopened.completed_exchange_history(session).unwrap();
    assert_eq!(legacy.verified_answer_count(), 0);
    assert!(legacy
        .baseline_cursor()
        .unwrap_err()
        .is::<CompletionHistoryUnavailable>());
    assert!(reopened.initialize_compaction_cycle(&legacy).is_err());
    assert!(reopened.compaction_cycle_progress(session).is_err());
    let verified = answer(&reopened, session).await;
    let history = reopened.completed_exchange_history(session).unwrap();
    assert_eq!(history.verified_answer_count(), 1);
    assert_eq!(
        history.baseline_cursor().unwrap().snapshot_id(),
        Some(verified.id.as_str())
    );
    assert_eq!(
        serde_json::to_vec(&reopened.list_turn_snapshots(session).unwrap()[0]).unwrap(),
        original
    );
}

#[tokio::test]
async fn sqlite_repeated_settlement_is_idempotent_and_failed_attempts_do_not_count() {
    let (fixture, store) = Fixture::new();
    let session = &fixture.session;
    let empty = store.completed_exchange_history(session).unwrap();
    let initial = store.initialize_compaction_cycle(&empty).unwrap();
    assert_eq!(initial.source(), CycleBaselineSource::NewSession);
    assert_eq!(initial.completed_turns(), 0);
    let mut unsealed = snapshot(&store, session, "done").unwrap();
    unsealed.id = format!("{session}:1");
    assert!(store.put_turn_snapshot(&unsealed).is_err());
    assert!(store.list_turn_snapshots(session).unwrap().is_empty());
    for status in ["failed", "cancelled"] {
        settle(&store, session, status, false).await;
        assert_eq!(
            store
                .compaction_cycle_progress(session)
                .unwrap()
                .completed_turns(),
            0
        );
    }
    let done = settle(&store, session, "done", true).await;
    assert_eq!(store.list_turn_snapshots(session).unwrap().len(), 3);
    let history = store.completed_exchange_history(session).unwrap();
    assert_eq!(history.verified_answer_count(), 1);
    assert_eq!(
        history.baseline_cursor().unwrap().snapshot_id(),
        Some(done.id.as_str())
    );
    let repeated = store.initialize_compaction_cycle(&history).unwrap();
    assert_eq!(repeated.revision_id(), initial.revision_id());
    assert_eq!(repeated.completed_turns(), 1);
    drop(store);
    assert_eq!(
        fixture.reopen().compaction_cycle_progress(session).unwrap(),
        repeated
    );
}

#[tokio::test]
async fn sqlite_cycle_initialization_rejects_stale_history_messages_and_summary() {
    for change in ["snapshot", "message", "summary"] {
        let (fixture, store) = Fixture::new();
        let session = &fixture.session;
        answer(&store, session).await;
        let original = store.completed_exchange_history(session).unwrap();
        let writer = fixture.reopen();
        match change {
            "snapshot" => {
                answer(&writer, session).await;
            }
            "message" => {
                writer
                    .add_message(
                        session,
                        MessageRole::User,
                        None,
                        vec![Statement::report("unanswered input")],
                    )
                    .unwrap();
            }
            _ => {
                let rows = writer.instruction_messages(session).unwrap();
                writer
                    .update_compaction_cursor(session, "updated summary", 2, Some(&rows[1].id))
                    .unwrap();
            }
        }
        assert!(
            store.initialize_compaction_cycle(&original).is_err(),
            "{change}"
        );
        assert!(
            writer.compaction_cycle_progress(session).is_err(),
            "{change}"
        );
        let current = writer.completed_exchange_history(session).unwrap();
        let accepted = writer.initialize_compaction_cycle(&current).unwrap();
        assert_eq!(accepted.baseline(), &current.baseline_cursor().unwrap());
        assert_eq!(accepted.completed_turns(), 0);
        assert!(store
            .update_compaction(session, "stale standalone summary", 2)
            .is_err());
        assert_eq!(store.compaction_cycle_progress(session).unwrap(), accepted);
    }
}

#[tokio::test]
async fn sqlite_invalid_legacy_summary_cannot_initialize_or_rewrite_a_cycle() {
    let (fixture, store) = Fixture::new();
    let session = &fixture.session;
    answer(&store, session).await;
    let original = store.completed_exchange_history(session).unwrap();
    store.conn.lock().execute(
        "UPDATE sessions SET rolling_summary='old summary',summary_upto=2,summary_cursor='wrong-source' WHERE id=?1",
        [session],
    ).unwrap();
    assert!(store.initialize_compaction_cycle(&original).is_err());
    if let Ok(invalid) = store.completed_exchange_history(session) {
        assert!(store.initialize_compaction_cycle(&invalid).is_err());
    }
    assert!(store.compaction_cycle_progress(session).is_err());
    let source = store.get_session(session).unwrap().unwrap();
    assert_eq!(source.summary_cursor.as_deref(), Some("wrong-source"));
    assert_eq!(source.rolling_summary.as_deref(), Some("old summary"));
}

#[tokio::test]
async fn sqlite_rejected_prune_does_not_publish_partial_retirement_or_progress() {
    let (fixture, store) = Fixture::new();
    let session = &fixture.session;
    let empty = store.completed_exchange_history(session).unwrap();
    store.initialize_compaction_cycle(&empty).unwrap();
    let original = answer(&store, session).await;
    let history = store.completed_exchange_history(session).unwrap();
    let progress = store.compaction_cycle_progress(session).unwrap();
    // 临时触发器仅绑定当前连接，模拟已进入数据库事务后的确定性拒绝。
    store
        .conn
        .lock()
        .execute_batch(
            "CREATE TEMP TRIGGER reject_prune AFTER DELETE ON turn_snapshots
         BEGIN SELECT RAISE(ABORT, 'synthetic-prune-failure'); END;",
        )
        .unwrap();
    let error = store.prune_turn_snapshots_after(session, 0).unwrap_err();
    assert!(format!("{error:#}").contains("synthetic-prune-failure"));
    drop(store);
    let reopened = fixture.reopen();
    assert_eq!(
        reopened.completed_exchange_history(session).unwrap(),
        history
    );
    assert_eq!(
        reopened.compaction_cycle_progress(session).unwrap(),
        progress
    );
    assert_eq!(
        reopened.latest_turn_snapshot(session).unwrap().unwrap().id,
        original.id
    );
    reopened.prune_turn_snapshots_after(session, 0).unwrap();
    assert!(reopened.list_turn_snapshots(session).unwrap().is_empty());
    assert!(reopened.compaction_cycle_progress(session).is_err());
}

#[tokio::test]
async fn sqlite_copied_database_cannot_consume_the_original_root_cursor() {
    let (fixture, store) = Fixture::new();
    let session = &fixture.session;
    answer(&store, session).await;
    let history = store.completed_exchange_history(session).unwrap();
    let cursor = history.baseline_cursor().unwrap();
    // 关闭最后一个连接后复制已完成 checkpoint 的库，避免漏掉尚在 WAL 中的证据。
    store
        .conn
        .lock()
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    drop(store);
    let copy = Fixture {
        root: fixture_root(&new_id()),
        session: session.clone(),
    };
    std::fs::create_dir(&copy.root).unwrap();
    std::fs::copy(
        fixture.root.join("store.sqlite"),
        copy.root.join("store.sqlite"),
    )
    .unwrap();
    let other = copy.reopen();
    let copied = other.completed_exchange_history(session).unwrap();
    assert_eq!(copied.verified_answer_count(), 1);
    assert_eq!(
        copied.baseline_cursor().unwrap().snapshot_id(),
        cursor.snapshot_id()
    );
    assert!(copied.completed_since(&cursor).is_err());
    assert!(other.initialize_compaction_cycle(&history).is_err());
    assert!(other.compaction_cycle_progress(session).is_err());
    other.initialize_compaction_cycle(&copied).unwrap();
    assert!(fixture.reopen().compaction_cycle_progress(session).is_err());
}

#[tokio::test]
async fn sqlite_prune_retires_the_snapshot_and_preserves_an_unknown_cycle() {
    let (fixture, store) = Fixture::new();
    let session = &fixture.session;
    let initial = store.completed_exchange_history(session).unwrap();
    store.initialize_compaction_cycle(&initial).unwrap();
    let first = answer(&store, session).await;
    let before = store
        .completed_exchange_history(session)
        .unwrap()
        .baseline_cursor()
        .unwrap();
    let future = answer(&store, session).await;
    let old = store.completed_exchange_history(session).unwrap();
    store.prune_turn_snapshots_after(session, 1).unwrap();
    assert_eq!(store.instruction_messages(session).unwrap().len(), 4);
    assert!(store.put_turn_snapshot(&future).is_err());
    assert!(store.initialize_compaction_cycle(&old).is_err());
    drop(store);
    let reopened = fixture.reopen();
    let current = reopened.completed_exchange_history(session).unwrap();
    assert_eq!(current.verified_answer_count(), 1);
    assert_eq!(
        current.baseline_cursor().unwrap().snapshot_id(),
        Some(first.id.as_str())
    );
    assert!(current.completed_since(&before).is_err());
    assert!(current
        .completed_since(&old.baseline_cursor().unwrap())
        .is_err());
    assert!(reopened.compaction_cycle_progress(session).is_err());
    assert!(reopened.initialize_compaction_cycle(&current).is_err());
    assert_eq!(
        reopened
            .truncate_messages(session, first.message_count)
            .unwrap(),
        2
    );
    let rewritten = answer(&reopened, session).await;
    assert_eq!(rewritten.turn, future.turn);
    assert_ne!(rewritten.id, future.id);
    assert!(reopened.compaction_cycle_progress(session).is_err());
}

#[tokio::test]
async fn sqlite_upgrade_baseline_survives_a_fresh_process() {
    const CHILD: &str = "EXM_TEST_SQLITE_CYCLE_REOPEN";
    if let Ok(suffix) = std::env::var(CHILD) {
        assert!(
            uuid::Uuid::parse_str(&suffix).is_ok_and(|id| !id.is_nil() && id.to_string() == suffix)
        );
        let root = fixture_root(&suffix);
        let (parent, session, eighth, cursor, revision, prefix): (
            u32,
            String,
            String,
            String,
            String,
            String,
        ) = serde_json::from_slice(&std::fs::read(root.join("expected.json")).unwrap()).unwrap();
        assert_ne!(parent, std::process::id());
        let store = SqliteStore::open(&root).unwrap();
        let progress = store.compaction_cycle_progress(&session).unwrap();
        assert_eq!(progress.source(), CycleBaselineSource::Upgrade);
        assert_eq!(progress.baseline().snapshot_id(), Some(eighth.as_str()));
        assert_eq!(progress.revision_id(), revision);
        assert_eq!(progress.completed_turns(), 0);
        let rows = store.instruction_messages(&session).unwrap();
        assert_eq!(rows.len(), 16);
        assert_eq!(crate::context_pruning::digest(&rows).unwrap(), prefix);
        assert_eq!(rows[5].id, cursor);
        for _ in 0..2 {
            answer(&store, &session).await;
        }
        let source = store.get_session(&session).unwrap().unwrap();
        assert_eq!(source.summary_upto, Some(6));
        assert_eq!(source.summary_cursor.as_deref(), Some(cursor.as_str()));
        let after = store.compaction_cycle_progress(&session).unwrap();
        assert_eq!(after.completed_turns(), 2);
        assert_eq!(after.revision_id(), revision);
        println!("sqlite-cycle-reopened:{suffix}");
        return;
    }
    let (fixture, store) = Fixture::new();
    let session = &fixture.session;
    for _ in 0..8 {
        answer(&store, session).await;
    }
    let rows = store.instruction_messages(session).unwrap();
    let snapshots = store.list_turn_snapshots(session).unwrap();
    let covered = snapshots[2].message_count;
    assert_eq!(covered, 6);
    let cursor = &rows[covered - 1].id;
    store
        .update_compaction_cursor(
            session,
            "synthetic first three answers",
            covered,
            Some(cursor),
        )
        .unwrap();
    let history = store.completed_exchange_history(session).unwrap();
    assert_eq!(history.verified_answer_count(), 8);
    let initial = store.initialize_compaction_cycle(&history).unwrap();
    assert_eq!(
        initial.baseline().snapshot_id(),
        Some(snapshots[7].id.as_str())
    );
    let prefix = crate::context_pruning::digest(&rows).unwrap();
    let expected = (
        std::process::id(),
        session,
        &snapshots[7].id,
        cursor,
        initial.revision_id(),
        prefix,
    );
    std::fs::write(
        fixture.root.join("expected.json"),
        serde_json::to_vec(&expected).unwrap(),
    )
    .unwrap();
    drop(store);
    let suffix = fixture
        .root
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .strip_prefix("exm-sqlite-completion-")
        .unwrap();
    let output = tokio::time::timeout(std::time::Duration::from_secs(30),
        tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "store_sqlite::completion_history_tests::sqlite_upgrade_baseline_survives_a_fresh_process", "--nocapture"])
            .env(CHILD, suffix).kill_on_drop(true).output()).await.unwrap().unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains(&format!("sqlite-cycle-reopened:{suffix}")));
    let reopened = fixture.reopen();
    let after = reopened.instruction_messages(session).unwrap();
    assert_eq!(after.len(), 20);
    assert_eq!(
        serde_json::to_vec(&after[..16]).unwrap(),
        serde_json::to_vec(&rows).unwrap()
    );
    let turns = reopened.list_turn_snapshots(session).unwrap();
    assert_eq!(turns.len(), 10);
    assert_eq!(
        serde_json::to_vec(&turns[..8]).unwrap(),
        serde_json::to_vec(&snapshots).unwrap()
    );
    assert_eq!(
        reopened
            .compaction_cycle_progress(session)
            .unwrap()
            .completed_turns(),
        2
    );
}

#[tokio::test]
async fn sqlite_pre_upgrade_rows_are_not_signed_or_backfilled() {
    let (fixture, store) = Fixture::new();
    let session = &fixture.session;
    let empty = store.create_session("old empty", "fixture").unwrap();
    let (_, reply) = write_pair(&store, session).unwrap();
    let legacy = snapshot(&store, session, "done").unwrap();
    store.put_turn_snapshot(&legacy).unwrap();
    store
        .update_compaction_cursor(session, "old summary", 2, Some(&reply.id))
        .unwrap();
    let before = store.instruction_messages(session).unwrap();
    // 重现升级前的数据库形状。旧版已有唯一快照 ID 和 turn-head，无完成证据。
    store
        .conn
        .lock()
        .execute_batch(
            "DELETE FROM meta WHERE k='completion-schema' OR k LIKE 'completion-head:%';
         DROP TABLE completion_sources;
         ALTER TABLE turn_snapshots DROP COLUMN completion_seal;",
        )
        .unwrap();
    drop(store);
    let upgraded = fixture.reopen();
    for id in [session, &empty.id] {
        let history = upgraded.completed_exchange_history(id).unwrap();
        assert_eq!(history.verified_answer_count(), 0);
        assert!(history.baseline_cursor().is_err());
        assert!(upgraded.initialize_compaction_cycle(&history).is_err());
    }
    let first = answer(&upgraded, session).await;
    let history = upgraded.completed_exchange_history(session).unwrap();
    let progress = upgraded.initialize_compaction_cycle(&history).unwrap();
    assert_eq!(progress.baseline().snapshot_id(), Some(first.id.as_str()));
    assert_eq!(progress.source(), CycleBaselineSource::Upgrade);
    let turns = upgraded.list_turn_snapshots(session).unwrap();
    assert_eq!(
        serde_json::to_value(&turns[0]).unwrap(),
        serde_json::to_value(&legacy).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&upgraded.instruction_messages(session).unwrap()[..2]).unwrap(),
        serde_json::to_value(&before).unwrap()
    );
    let missing: bool = upgraded
        .conn
        .lock()
        .query_row(
            "SELECT completion_seal IS NULL FROM turn_snapshots WHERE id=?1",
            [&legacy.id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(missing);
}

#[tokio::test]
async fn sqlite_damaged_history_cannot_recreate_missing_evidence_or_accept_legacy_writes() {
    for damage in [
        "UPDATE messages SET statements='[]' WHERE seq=2",
        "UPDATE turn_snapshots SET completion_seal=NULL",
        "UPDATE turn_snapshots SET prompt_tokens=prompt_tokens+1",
        "DELETE FROM meta WHERE k LIKE 'completion-head:%'",
        "DELETE FROM completion_sources",
        "UPDATE completion_sources SET state=json_set(state,'$.cycle',NULL)",
        "UPDATE sessions SET workspace='someone-else'",
    ] {
        let (fixture, store) = Fixture::new();
        let session = &fixture.session;
        let initial = store.completed_exchange_history(session).unwrap();
        store.initialize_compaction_cycle(&initial).unwrap();
        answer(&store, session).await;
        let current = store.completed_exchange_history(session).unwrap();
        store.conn.lock().execute(damage, []).unwrap();
        drop(store);
        let reopened = fixture.reopen();
        assert!(
            reopened.completed_exchange_history(session).is_err(),
            "{damage}"
        );
        assert!(
            reopened.compaction_cycle_progress(session).is_err(),
            "{damage}"
        );
        assert!(
            reopened.initialize_compaction_cycle(&current).is_err(),
            "{damage}"
        );
        assert!(
            reopened.update_compaction(session, "manual", 1).is_err(),
            "{damage}"
        );
        assert!(
            reopened.prune_turn_snapshots_after(session, 0).is_err(),
            "{damage}"
        );
    }
}

#[tokio::test]
async fn sqlite_rejects_rebinding_and_retains_ordinary_ledger_edits() {
    let (fixture, store) = Fixture::new();
    let session = &fixture.session;
    let before = store.completed_exchange_history(session).unwrap();
    let mut original = store.get_session(session).unwrap().unwrap();
    original.workspace = Some("fixture-workspace".into());
    store.insert_session(&original).unwrap();
    assert!(store.initialize_compaction_cycle(&before).is_err());
    let history = store.completed_exchange_history(session).unwrap();
    store.initialize_compaction_cycle(&history).unwrap();
    answer(&store, session).await;
    let expected = store.compaction_cycle_progress(session).unwrap();
    original.title = "kept title".into();
    store.insert_session(&original).unwrap();
    store.update_ledger(session, &original.ledger).unwrap();
    let mut changed = original.clone();
    changed.memory_partition = Some("other partition".into());
    assert!(store.insert_session(&changed).is_err());
    original.rolling_summary = Some("unconfirmed".into());
    original.summary_upto = Some(2);
    assert!(store.insert_session(&original).is_err());
    assert_eq!(store.compaction_cycle_progress(session).unwrap(), expected);
    let kept = store.get_session(session).unwrap().unwrap();
    assert_eq!(kept.title, "kept title");
    assert!(kept.rolling_summary.is_none());
}

#[tokio::test]
async fn sqlite_rejects_observation_from_a_stale_attempt_and_preserves_fresh_turn() {
    let (fixture, store) = Fixture::new();
    let session = &fixture.session;
    let stale = store.capture_exchange_start(session).unwrap();
    let actual = answer(&store, session).await;
    completed_exchange::scope_from(stale, async {
        let (input, reply) = write_pair(&store, session)?;
        completed_exchange::input(&input, InputKind::Interactive);
        completed_exchange::reply(&reply, CompletionReason::Completed);
        assert!(store
            .put_turn_snapshot(&snapshot(&store, session, "done")?)
            .is_err());
        Ok(())
    })
    .await
    .unwrap();
    let current = store.completed_exchange_history(session).unwrap();
    assert_eq!(current.verified_answer_count(), 1);
    assert_eq!(
        current.baseline_cursor().unwrap().snapshot_id(),
        Some(actual.id.as_str())
    );
}

#[tokio::test]
async fn sqlite_failed_snapshot_publication_leaves_no_seal_or_completed_turn() {
    let (fixture, store) = Fixture::new();
    let session = &fixture.session;
    let history = store.completed_exchange_history(session).unwrap();
    let initial = store.initialize_compaction_cycle(&history).unwrap();
    store.conn.lock().execute_batch(
        "CREATE TEMP TRIGGER reject_head BEFORE UPDATE ON meta WHEN OLD.k LIKE 'completion-head:%'
         BEGIN SELECT RAISE(ABORT, 'synthetic-publish-failure'); END;",
    ).unwrap();
    let start = store.capture_exchange_start(session).unwrap();
    completed_exchange::scope_from(start, async {
        let (input, reply) = write_pair(&store, session)?;
        completed_exchange::input(&input, InputKind::Interactive);
        completed_exchange::reply(&reply, CompletionReason::Completed);
        let error = store
            .put_turn_snapshot(&snapshot(&store, session, "done")?)
            .unwrap_err();
        assert!(format!("{error:#}").contains("synthetic-publish-failure"));
        Ok(())
    })
    .await
    .unwrap();
    drop(store);
    let reopened = fixture.reopen();
    assert!(reopened.list_turn_snapshots(session).unwrap().is_empty());
    assert_eq!(
        reopened.compaction_cycle_progress(session).unwrap(),
        initial
    );
    assert_eq!(reopened.instruction_messages(session).unwrap().len(), 2);
    let first = answer(&reopened, session).await;
    assert_eq!(first.turn, 1);
    assert_eq!(
        reopened
            .compaction_cycle_progress(session)
            .unwrap()
            .completed_turns(),
        1
    );
}

#[test]
fn sqlite_existing_recovery_marker_blocks_cycle_reads_and_initialization() {
    let (fixture, store) = Fixture::new();
    let session = &fixture.session;
    let expected = store.completed_exchange_history(session).unwrap();
    // 模拟磁盘已有待核验标记，不依赖 POSIX 的跨文件发布接口。
    let key = crate::context_pruning::digest(session).unwrap();
    let marker = serde_json::json!({"session":session,"action":"sqlite_snapshot","turn":1,"replayAllowed":false});
    store.fsdb.put("turn_recovery", &key, &marker).unwrap();
    drop(store);
    let reopened = fixture.reopen();
    for error in [
        reopened.completed_exchange_history(session).unwrap_err(),
        reopened.compaction_cycle_progress(session).unwrap_err(),
        reopened.initialize_compaction_cycle(&expected).unwrap_err(),
    ] {
        assert!(
            error.is::<crate::store::TurnCommitUnconfirmed>(),
            "{error:#}"
        );
    }
    assert_eq!(
        reopened
            .fsdb
            .get::<serde_json::Value>("turn_recovery", &key)
            .unwrap(),
        Some(marker)
    );
}

#[cfg(unix)]
#[test]
fn sqlite_uncertain_publication_blocks_native_progress() {
    let root = isolated_root("unknown");
    let store = SqliteStore::open(&root).unwrap();
    let source = store
        .create_session("synthetic unknown commit", "fixture")
        .unwrap();
    let result: Result<()> =
        crate::store::publish_history(&store.fsdb, &source.id, "synthetic_failure", 0, || {
            anyhow::bail!("synthetic uncertain commit")
        });
    assert!(result.is_err());
    let error = store.completed_exchange_history(&source.id).unwrap_err();
    assert!(error.is::<crate::store::TurnCommitUnconfirmed>());
    assert!(!error.is::<CompletionHistoryUnavailable>());
    assert!(store
        .compaction_cycle_progress(&source.id)
        .unwrap_err()
        .is::<crate::store::TurnCommitUnconfirmed>());
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_previously_migrated_sqlite_store_still_rejects_later_fsdb_cycle_state() {
    let root = isolated_root("later-fsdb-cycle");
    let sqlite = SqliteStore::open(&root).unwrap();
    let source = sqlite
        .create_session("synthetic original SQLite session", "fixture")
        .unwrap();
    drop(sqlite);
    let native = crate::store::Store::open(&root).unwrap();
    let original = native
        .create_session("synthetic native cycle", "fixture")
        .unwrap();
    let history = native.completed_exchange_history(&original.id).unwrap();
    native.initialize_compaction_cycle(&history).unwrap();
    assert!(SqliteStore::open(&root).is_err());
    let connection = Connection::open(root.join("store.sqlite")).unwrap();
    let stored: String = connection
        .query_row(
            "SELECT title FROM sessions WHERE id=?1",
            [&source.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, source.title);
    assert_eq!(
        native
            .compaction_cycle_progress(&original.id)
            .unwrap()
            .completed_turns(),
        0
    );
    drop(connection);
    drop(native);
    std::fs::remove_dir_all(root).unwrap();
}
