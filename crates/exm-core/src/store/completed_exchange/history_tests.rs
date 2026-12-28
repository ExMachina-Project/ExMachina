//! 只读完成依据夹具；不运行模型，不把临时cursor当作已持久化周期或治理成功。
use super::*;
use crate::compaction::progress::{
    CompletionCursor, CompletionHistory, CompletionHistoryUnavailable,
};

fn view(store: &Store, session: &str) -> CompletionHistory {
    store.completed_exchange_history(session).unwrap()
}

fn cursor(store: &Store, session: &str) -> CompletionCursor {
    view(store, session).baseline_cursor().unwrap()
}

async fn complete(store: &Store, session: &str) -> TurnSnapshot {
    scope(store, session, async {
        let user = store.add_message(
            session,
            MessageRole::User,
            None,
            vec![Statement::report("synthetic input")],
        )?;
        input(&user, InputKind::Interactive);
        let final_message = store.add_message_full(
            session,
            MessageRole::Orchestrator,
            Some("fixture"),
            vec![Statement::report("synthetic final reply")],
            None,
            Vec::new(),
            Vec::new(),
        )?;
        reply(&final_message, CompletionReason::Completed);
        store.finish_turn(session, "done")
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn retained_in_memory_baseline_uses_snapshot_evidence_after_reopen_not_summary_coverage() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    let origin = cursor(&fixture.store, session);
    assert!(origin.snapshot_id().is_none());
    let mut snapshots = Vec::new();
    for _ in 0..8 {
        snapshots.push(complete(&fixture.store, session).await);
    }
    let history = view(&fixture.store, session);
    assert_eq!(history.verified_answer_count(), 8);
    assert_eq!(history.completed_since(&origin).unwrap(), 8);
    let after_eight = history.baseline_cursor().unwrap();
    assert_eq!(after_eight.snapshot_id(), Some(snapshots[7].id.as_str()));
    let rows = fixture.store.context_source_messages(session).unwrap();
    let covered = snapshots[2].message_count;
    let summary_cursor = &rows[covered - 1].id;
    fixture
        .store
        .update_compaction_cursor(
            session,
            "synthetic summary of the first three answers",
            covered,
            Some(summary_cursor),
        )
        .unwrap();
    let reopened = Store::open(&fixture.root).unwrap();
    let source = reopened.get_session(session).unwrap().unwrap();
    assert_eq!(source.summary_upto, Some(covered));
    assert_eq!(
        source.summary_cursor.as_deref(),
        Some(summary_cursor.as_str())
    );
    let unchanged = reopened.context_source_messages(session).unwrap();
    assert_eq!(
        serde_json::to_vec(&rows).unwrap(),
        serde_json::to_vec(&unchanged).unwrap()
    );
    let before_new = view(&reopened, session);
    assert_eq!(before_new.completed_since(&after_eight).unwrap(), 0);
    for _ in 0..2 {
        complete(&reopened, session).await;
    }
    let after_ten = view(&reopened, session);
    assert_eq!(after_ten.verified_answer_count(), 10);
    assert_eq!(after_ten.completed_since(&after_eight).unwrap(), 2);
    assert_eq!(after_ten.completed_since(&origin).unwrap(), 10);
    assert_ne!(history.history_version(), after_ten.history_version());
    assert_ne!(history.message_prefix(), after_ten.message_prefix());
    assert!(history
        .completed_since(&after_ten.baseline_cursor().unwrap())
        .is_err());
    let source = reopened.get_session(session).unwrap().unwrap();
    assert_eq!(
        source.summary_cursor.as_deref(),
        Some(summary_cursor.as_str())
    );
}

#[tokio::test]
async fn current_input_progress_failures_and_unmarked_done_records_do_not_become_answers() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    let origin = cursor(&fixture.store, session);
    complete(&fixture.store, session).await;
    scope(&fixture.store, session, async {
        fixture.input(None, InputKind::Interactive);
        fixture.store.add_message(
            session,
            MessageRole::Unit,
            Some("internal-member"),
            vec![Statement::report("progress")],
        )?;
        assert_eq!(view(&fixture.store, session).completed_since(&origin)?, 1);
        fixture.reply("synthetic cancelled reply");
        fixture.store.finish_turn(session, "cancelled")?;
        Ok(())
    })
    .await
    .unwrap();
    fixture.input(Some("auto:fixture"), InputKind::Interactive);
    fixture.reply("unmarked report");
    fixture.store.finish_turn(session, "done").unwrap();
    let last = complete(&fixture.store, session).await;
    let history = view(&fixture.store, session);
    assert_eq!(history.verified_answer_count(), 2);
    assert_eq!(history.completed_since(&origin).unwrap(), 2);
    assert_eq!(
        history.baseline_cursor().unwrap().snapshot_id(),
        Some(last.id.as_str())
    );
}

#[tokio::test]
async fn unknown_legacy_baseline_is_not_zero_and_reading_never_resigns_or_rewrites_it() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    fixture.input(None, InputKind::Interactive);
    fixture.reply("legacy-looking done is not evidence");
    let old = fixture.store.finish_turn(session, "done").unwrap();
    let path = fixture
        .root
        .join("turn_snapshots")
        .join(format!("{}.json", crate::fsdb::sanitize(&old.id)));
    let before = std::fs::read(&path).unwrap();
    let history = view(&fixture.store, session);
    assert_eq!(history.verified_answer_count(), 0);
    let error = history.baseline_cursor().unwrap_err();
    assert!(error.is::<CompletionHistoryUnavailable>());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let new = complete(&fixture.store, session).await;
    let history = view(&fixture.store, session);
    let baseline = history.baseline_cursor().unwrap();
    assert_eq!(baseline.snapshot_id(), Some(new.id.as_str()));
    assert_eq!(history.completed_since(&baseline).unwrap(), 0);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[tokio::test]
async fn an_empty_but_unregistered_legacy_session_cannot_claim_a_verified_origin() {
    let fixture = Fixture::new();
    let source = Store::fresh_typed_session("synthetic legacy", "fixture", None, None, None);
    fixture
        .store
        .db
        .put("sessions", &source.id, &source)
        .unwrap();
    let error = fixture
        .store
        .completed_exchange_history(&source.id)
        .unwrap_err();
    assert!(error.is::<CompletionHistoryUnavailable>());
    assert!(fixture
        .store
        .registered_generation(&source)
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn undo_rebuilds_cursors_and_reused_turn_numbers_never_reuse_future_answers() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    complete(&fixture.store, session).await;
    complete(&fixture.store, session).await;
    let old_second = cursor(&fixture.store, session);
    let old_third = complete(&fixture.store, session).await;
    let future = cursor(&fixture.store, session);
    let source = fixture.store.get_session(session).unwrap().unwrap();
    fixture.store.restore_turn(&source, 2, None).unwrap();
    let restored = view(&fixture.store, session);
    assert!(restored.completed_since(&old_second).is_err());
    assert!(restored.completed_since(&future).is_err());
    let second = restored.baseline_cursor().unwrap();
    assert_eq!(second.snapshot_id(), old_second.snapshot_id());
    assert_eq!(second.attempt_id(), old_second.attempt_id());
    let rewritten = complete(&fixture.store, session).await;
    assert_eq!(rewritten.turn, old_third.turn);
    assert_ne!(rewritten.id, old_third.id);
    let history = view(&fixture.store, session);
    assert_eq!(history.completed_since(&second).unwrap(), 1);
    assert!(history.completed_since(&future).is_err());
}

#[tokio::test]
async fn forked_history_preserves_verified_answers_but_not_parent_cursors() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    complete(&fixture.store, session).await;
    let source = fixture.store.get_session(session).unwrap().unwrap();
    let before = fixture.store.history_version(session).unwrap();
    let mut branch = source.clone();
    branch.id = new_id();
    branch.parent_session = Some(source.id.clone());
    branch.parent_upto = Some(1);
    fixture
        .store
        .restore_turn(&source, 1, Some(&mut branch))
        .unwrap();
    let inherited = view(&fixture.store, &branch.id);
    assert_eq!(inherited.verified_answer_count(), 1);
    let parent = cursor(&fixture.store, session);
    assert!(inherited.completed_since(&parent).is_err());
    assert_eq!(
        inherited.baseline_cursor().unwrap().snapshot_id(),
        parent.snapshot_id()
    );
    let first = complete(&fixture.store, &branch.id).await;
    assert_eq!(first.turn, 1);
    assert_eq!(view(&fixture.store, &branch.id).verified_answer_count(), 2);
    assert_eq!(fixture.store.history_version(session).unwrap(), before);
    assert_eq!(view(&fixture.store, session).verified_answer_count(), 1);
}

#[tokio::test]
async fn same_session_id_in_another_store_cannot_consume_the_original_cursor() {
    let first = Fixture::new();
    let second = Fixture::new();
    complete(&first.store, &first.session.id).await;
    let original = cursor(&first.store, &first.session.id);
    second
        .store
        .put_session_with_source_generation(&first.session, true)
        .unwrap();
    complete(&second.store, &first.session.id).await;
    let other = view(&second.store, &first.session.id);
    assert!(other.completed_since(&original).is_err());
}

#[tokio::test]
async fn a_copied_data_root_has_its_own_cursor_even_with_identical_registered_history() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    complete(&fixture.store, session).await;
    let original_cursor = cursor(&fixture.store, session);
    let copy = fixture.root.join("isolated-copy");
    std::fs::create_dir(&copy).unwrap();
    for collection in [
        "sessions",
        "session_source",
        "messages",
        "turn_snapshots",
        "turn_heads",
        "turn_head_receipts",
    ] {
        let original = fixture.root.join(collection);
        let target = copy.join(collection);
        std::fs::create_dir(&target).unwrap();
        for entry in std::fs::read_dir(original).unwrap() {
            let entry = entry.unwrap();
            assert!(entry.file_type().unwrap().is_file());
            std::fs::copy(entry.path(), target.join(entry.file_name())).unwrap();
        }
    }
    let copied = Store::open(&copy).unwrap();
    let history = view(&copied, session);
    assert_eq!(history.verified_answer_count(), 1);
    let copied_cursor = history.baseline_cursor().unwrap();
    assert_eq!(copied_cursor.snapshot_id(), original_cursor.snapshot_id());
    assert!(history.completed_since(&original_cursor).is_err());
}

#[tokio::test]
async fn archive_and_unarchive_retire_cursors_without_erasing_confirmed_answers() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    complete(&fixture.store, session).await;
    let original = cursor(&fixture.store, session);
    fixture.store.set_session_archived(session, true).unwrap();
    assert!(fixture.store.completed_exchange_history(session).is_err());
    fixture.store.set_session_archived(session, false).unwrap();
    let history = view(&fixture.store, session);
    assert_eq!(history.verified_answer_count(), 1);
    assert!(history.completed_since(&original).is_err());
    assert_eq!(
        history.baseline_cursor().unwrap().snapshot_id(),
        original.snapshot_id()
    );
}

#[tokio::test]
async fn the_shared_message_index_does_not_admit_a_reply_after_the_selected_snapshot() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    let first = complete(&fixture.store, session).await;
    complete(&fixture.store, session).await;
    let records = fixture.records();
    let mut proof = records[0].1.clone().unwrap();
    proof.reply_id = records[1].1.as_ref().unwrap().reply_id.clone();
    let rows = fixture.store.context_source_messages(session).unwrap();
    let index = EvidenceRows::new(session, &rows).unwrap();
    assert!(proof.verify_index(&first, &index).is_err());
    let future = records[1].1.as_ref().unwrap();
    assert!(future.verify_index(&first, &index).is_err());
}

#[tokio::test]
async fn missing_completion_rows_and_unknown_snapshot_commits_never_turn_into_empty_progress() {
    for unknown in [false, true] {
        let fixture = Fixture::new();
        let session = &fixture.session.id;
        complete(&fixture.store, session).await;
        if unknown {
            let result: Result<()> = crate::store::publish_history(
                &fixture.store.db,
                session,
                "synthetic_failure",
                1,
                || anyhow::bail!("synthetic uncertain commit"),
            );
            assert!(result.is_err());
        } else {
            fixture
                .store
                .db
                .rewrite_lines::<ChatMessage>("messages", session, &[])
                .unwrap();
        }
        assert!(fixture.store.completed_exchange_history(session).is_err());
    }
}
