//! 隔离FsDb周期生命周期夹具。没有模型/网络/硬件；初始化不是成功治理。
use super::*;
use crate::store::completed_exchange::{self, InputKind};
use crate::types::{MessageRole, Statement};
use serde_json::Value;

fn root() -> PathBuf {
    PathBuf::from("/tmp/opencode").join(format!("exm-cycle-fixture-{}", new_id()))
}

struct Rig {
    root: PathBuf,
    store: Store,
    session: Session,
}

impl Rig {
    fn new() -> Self {
        let root = root();
        let store = Store::open(&root).unwrap();
        let session = store.create_session("synthetic cycle", "fixture").unwrap();
        Self {
            root,
            store,
            session,
        }
    }

    fn view(&self) -> CompletionHistory {
        self.store
            .completed_exchange_history(&self.session.id)
            .unwrap()
    }

    fn initialize(&self) -> CompactionCycleProgress {
        self.store
            .initialize_compaction_cycle(&self.view())
            .unwrap()
    }

    fn progress(&self) -> CompactionCycleProgress {
        self.store
            .compaction_cycle_progress(&self.session.id)
            .unwrap()
    }

    fn path(&self, collection: &str) -> PathBuf {
        self.root
            .join(collection)
            .join(format!("{}.json", self.session.id))
    }

    fn state_bytes(&self) -> Vec<u8> {
        std::fs::read(self.path(STATES)).unwrap()
    }

    fn state(&self) -> CycleState {
        self.store
            .db
            .get_bounded(STATES, &self.session.id, MAX_STATE_BYTES)
            .unwrap()
            .unwrap()
    }

    fn restore(&self, turn: usize) {
        let current = self.store.get_session(&self.session.id).unwrap().unwrap();
        self.store.restore_turn(&current, turn, None).unwrap();
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

async fn answer(store: &Store, session: &str) -> TurnSnapshot {
    completed_exchange::scope(store, session, async {
        let input = store.add_message(
            session,
            MessageRole::User,
            None,
            vec![Statement::report("synthetic cycle input")],
        )?;
        completed_exchange::input(&input, InputKind::Interactive);
        let reply = store.add_message_full(
            session,
            MessageRole::Orchestrator,
            Some("fixture"),
            vec![Statement::report("synthetic cycle reply")],
            None,
            Vec::new(),
            Vec::new(),
        )?;
        completed_exchange::reply(&reply, crate::types::CompletionReason::Completed);
        store.finish_turn(session, "done")
    })
    .await
    .unwrap()
}

#[test]
fn reads_do_not_create_a_cycle_and_missing_is_not_zero() {
    let rig = Rig::new();
    let error = rig
        .store
        .compaction_cycle_progress(&rig.session.id)
        .unwrap_err();
    assert!(error.is::<CompletionHistoryUnavailable>());
    assert!(!rig.path(STATES).exists() && !rig.path(RECEIPTS).exists());
    assert!(rig
        .store
        .history_version(&rig.session.id)
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn governance_moves_only_the_cycle_to_the_latest_completed_answer() {
    let rig = Rig::new();
    rig.initialize();
    for _ in 0..8 {
        answer(&rig.store, &rig.session.id).await;
    }
    let before = rig.view();
    let session = &rig.session.id;
    let rows = rig.store.context_source_messages(session).unwrap();
    for (summary, upto) in [("", 6), ("split", 5), ("too far", 20)] {
        assert!(rig
            .store
            .publish_compaction_summary(&before, summary, upto)
            .is_err());
        assert_eq!(rig.view(), before);
    }
    let progress = rig
        .store
        .publish_compaction_summary(&before, "first three", 6)
        .unwrap();
    assert_eq!(progress.source(), CycleBaselineSource::Governance);
    assert_eq!(progress.baseline(), &before.baseline_cursor().unwrap());
    assert_eq!(progress.completed_turns(), 0);
    assert_eq!(progress.revision(), 2);
    assert!(rig
        .store
        .publish_compaction_summary(&before, "late", 8)
        .is_err());
    let reopened = Store::open(&rig.root).unwrap();
    for _ in 0..2 {
        answer(&reopened, session).await;
    }
    assert_eq!(
        reopened
            .compaction_cycle_progress(session)
            .unwrap()
            .completed_turns(),
        2
    );
    let source = reopened.get_session(session).unwrap().unwrap();
    assert_eq!(source.rolling_summary.as_deref(), Some("first three"));
    assert_eq!(source.summary_upto, Some(6));
    assert_eq!(source.summary_cursor.as_ref(), Some(&rows[5].id));
    assert_eq!(
        digest(&&reopened.context_source_messages(session).unwrap()[..16]).unwrap(),
        before.message_prefix()
    );
    rig.restore(9);
    assert_eq!(rig.progress().completed_turns(), 1);
    rig.restore(2);
    assert_eq!(rig.progress().completed_turns(), 2);
    assert!(rig
        .store
        .get_session(session)
        .unwrap()
        .unwrap()
        .rolling_summary
        .is_none());
}

#[tokio::test]
async fn failed_publication_after_summary_keeps_the_history_unavailable_after_reopen() {
    let rig = Rig::new();
    rig.initialize();
    answer(&rig.store, &rig.session.id).await;
    let old = rig.view();
    let failure = rig
        .store
        .publish_summary_checked(&old, "one", 2, &|| anyhow::bail!("interrupted"))
        .unwrap_err();
    assert!(failure.is::<crate::store::TurnCommitUnconfirmed>());
    let reopened = Store::open(&rig.root).unwrap();
    assert!(reopened.get_session(&rig.session.id).is_err());
    assert!(reopened.compaction_cycle_progress(&rig.session.id).is_err());
    assert!(reopened
        .publish_compaction_summary(&old, "retry", 2)
        .is_err());
}

#[tokio::test]
async fn empty_origin_is_durable_and_reinitializing_never_consumes_new_answers() {
    let rig = Rig::new();
    let initial = rig.initialize();
    let before = rig.state_bytes();
    assert_eq!(initial.source(), CycleBaselineSource::NewSession);
    assert_eq!(initial.completed_turns(), 0);
    assert!(initial.baseline().snapshot_id().is_none());
    for _ in 0..2 {
        answer(&rig.store, &rig.session.id).await;
    }
    let repeated = rig.initialize();
    assert_eq!(repeated.completed_turns(), 2);
    assert_eq!(repeated.revision(), initial.revision());
    assert_eq!(repeated.revision_id(), initial.revision_id());
    assert_eq!(rig.state_bytes(), before);
    let reopened = Store::open(rig.root.join(".")).unwrap();
    assert_eq!(
        reopened
            .compaction_cycle_progress(&rig.session.id)
            .unwrap()
            .completed_turns(),
        2
    );
}

#[tokio::test]
async fn durable_upgrade_baseline_survives_a_fresh_process() {
    const CHILD: &str = "EXM_SYNTHETIC_CYCLE_REOPEN";
    if let Ok(suffix) = std::env::var(CHILD) {
        assert!(
            uuid::Uuid::parse_str(&suffix).is_ok_and(|id| !id.is_nil() && id.to_string() == suffix)
        );
        let root = PathBuf::from("/tmp/opencode").join(format!("exm-cycle-fixture-{suffix}"));
        let (parent, session, snapshot, summary_cursor): (u32, String, String, String) =
            serde_json::from_slice(&std::fs::read(root.join("expected.json")).unwrap()).unwrap();
        assert_ne!(parent, std::process::id());
        let store = Store::open(&root).unwrap();
        let before = store.compaction_cycle_progress(&session).unwrap();
        assert_eq!(before.source(), CycleBaselineSource::Upgrade);
        assert_eq!(before.baseline().snapshot_id(), Some(snapshot.as_str()));
        assert_eq!(before.completed_turns(), 0);
        let rows = store.context_source_messages(&session).unwrap();
        assert_eq!(rows.len(), 16);
        assert_eq!(
            store.get_session(&session).unwrap().unwrap().summary_upto,
            Some(6)
        );
        for _ in 0..2 {
            answer(&store, &session).await;
        }
        let after = store.compaction_cycle_progress(&session).unwrap();
        assert_eq!(after.completed_turns(), 2);
        assert_eq!(after.revision_id(), before.revision_id());
        let source = store.get_session(&session).unwrap().unwrap();
        assert_eq!(
            source.summary_cursor.as_deref(),
            Some(summary_cursor.as_str())
        );
        assert_eq!(store.context_source_messages(&session).unwrap().len(), 20);
        println!("synthetic-cycle-reopened:{suffix}");
        return;
    }
    let rig = Rig::new();
    let mut last = None;
    for _ in 0..8 {
        last = Some(answer(&rig.store, &rig.session.id).await);
    }
    let rows = rig.store.context_source_messages(&rig.session.id).unwrap();
    let summary_cursor = rows[5].id.clone();
    rig.store
        .update_compaction_cursor(
            &rig.session.id,
            "synthetic first-three-answer summary",
            6,
            Some(&summary_cursor),
        )
        .unwrap();
    let last = last.unwrap();
    let snapshot_path = rig
        .root
        .join(TURNS)
        .join(format!("{}.json", sanitize(&last.id)));
    let original = std::fs::read(&snapshot_path).unwrap();
    let progress = rig.initialize();
    assert_eq!(progress.baseline().snapshot_id(), Some(last.id.as_str()));
    assert_eq!(
        std::fs::read(&snapshot_path).unwrap(),
        original,
        "初始化不回写旧快照或摘要"
    );
    std::fs::write(
        rig.root.join("expected.json"),
        serde_json::to_vec(&(
            std::process::id(),
            &rig.session.id,
            &last.id,
            &summary_cursor,
        ))
        .unwrap(),
    )
    .unwrap();
    let suffix = rig
        .root
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .strip_prefix("exm-cycle-fixture-")
        .unwrap();
    let output = tokio::time::timeout(std::time::Duration::from_secs(15),
        tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "store::turn_history::cycle::tests::durable_upgrade_baseline_survives_a_fresh_process", "--nocapture"])
            .env(CHILD, suffix).kill_on_drop(true).output()).await.unwrap().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains(&format!("synthetic-cycle-reopened:{suffix}")));
    assert_eq!(rig.progress().completed_turns(), 2);
    assert_eq!(std::fs::read(snapshot_path).unwrap(), original);
}

#[tokio::test]
async fn a_cold_process_detects_both_cycle_documents_missing_before_any_turn_snapshot() {
    const CHILD: &str = "EXM_SYNTHETIC_CYCLE_MISSING";
    if let Ok(suffix) = std::env::var(CHILD) {
        assert!(
            uuid::Uuid::parse_str(&suffix).is_ok_and(|id| !id.is_nil() && id.to_string() == suffix)
        );
        let root = PathBuf::from("/tmp/opencode").join(format!("exm-cycle-fixture-{suffix}"));
        let (parent, session): (u32, String) =
            serde_json::from_slice(&std::fs::read(root.join("expected-missing.json")).unwrap())
                .unwrap();
        assert_ne!(parent, std::process::id());
        let store = Store::open(&root).unwrap();
        let view = store.completed_exchange_history(&session).unwrap();
        assert!(store.compaction_cycle_progress(&session).is_err());
        assert!(store.initialize_compaction_cycle(&view).is_err());
        assert!(!root.join(STATES).join(format!("{session}.json")).exists());
        assert!(!root.join(RECEIPTS).join(format!("{session}.json")).exists());
        println!("synthetic-cycle-missing:{suffix}");
        return;
    }
    let rig = Rig::new();
    rig.initialize();
    rig.store
        .db
        .delete_durable(STATES, &rig.session.id)
        .unwrap();
    rig.store
        .db
        .delete_durable(RECEIPTS, &rig.session.id)
        .unwrap();
    std::fs::write(
        rig.root.join("expected-missing.json"),
        serde_json::to_vec(&(std::process::id(), &rig.session.id)).unwrap(),
    )
    .unwrap();
    let suffix = rig
        .root
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .strip_prefix("exm-cycle-fixture-")
        .unwrap();
    let output = tokio::time::timeout(std::time::Duration::from_secs(15),
        tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "store::turn_history::cycle::tests::a_cold_process_detects_both_cycle_documents_missing_before_any_turn_snapshot", "--nocapture"])
            .env(CHILD, suffix).kill_on_drop(true).output()).await.unwrap().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains(&format!("synthetic-cycle-missing:{suffix}")));
}

#[tokio::test]
async fn stale_history_or_changed_summary_cannot_be_signed_as_a_new_upgrade_baseline() {
    for changed_summary in [false, true] {
        let rig = Rig::new();
        answer(&rig.store, &rig.session.id).await;
        let expected = rig.view();
        if changed_summary {
            let rows = rig.store.context_source_messages(&rig.session.id).unwrap();
            rig.store
                .update_compaction_cursor(
                    &rig.session.id,
                    "synthetic changed summary",
                    2,
                    Some(&rows[1].id),
                )
                .unwrap();
        } else {
            answer(&rig.store, &rig.session.id).await;
        }
        assert!(rig.store.initialize_compaction_cycle(&expected).is_err());
        assert!(!rig.path(STATES).exists() && !rig.path(RECEIPTS).exists());
    }
}

#[tokio::test]
async fn old_done_without_explicit_evidence_does_not_produce_a_durable_baseline() {
    let rig = Rig::new();
    rig.store
        .add_message(
            &rig.session.id,
            MessageRole::User,
            None,
            vec![Statement::report("legacy input")],
        )
        .unwrap();
    rig.store.finish_turn(&rig.session.id, "done").unwrap();
    assert!(rig.store.initialize_compaction_cycle(&rig.view()).is_err());
    assert!(!rig.path(STATES).exists() && !rig.path(RECEIPTS).exists());
}

#[tokio::test]
async fn restore_uses_the_selected_cycle_checkpoint_and_never_reuses_a_future_answer() {
    let rig = Rig::new();
    for _ in 0..2 {
        answer(&rig.store, &rig.session.id).await;
    }
    let initial = rig.initialize();
    answer(&rig.store, &rig.session.id).await;
    let future = answer(&rig.store, &rig.session.id).await;
    assert_eq!(rig.progress().completed_turns(), 2);
    rig.restore(3);
    let restored = rig.progress();
    assert_eq!(restored.completed_turns(), 1);
    assert_eq!(
        restored.baseline().snapshot_id(),
        initial.baseline().snapshot_id()
    );
    assert_eq!(restored.revision(), 2);
    assert_ne!(restored.revision_id(), initial.revision_id());
    assert!(rig.view().completed_since(initial.baseline()).is_err());
    let replacement = answer(&rig.store, &rig.session.id).await;
    assert_eq!(replacement.turn, future.turn);
    assert_ne!(replacement.id, future.id);
    assert_eq!(rig.progress().completed_turns(), 2);
    assert_eq!(
        rig.store
            .db
            .list_strict::<CycleState>(ARCHIVES, MAX_STATE_BYTES)
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn restore_before_upgrade_keeps_an_explicit_unknown_tombstone_not_future_progress() {
    let rig = Rig::new();
    for _ in 0..2 {
        answer(&rig.store, &rig.session.id).await;
    }
    rig.initialize();
    answer(&rig.store, &rig.session.id).await;
    rig.restore(1);
    assert!(rig.state().baseline.is_none());
    let before = rig.state_bytes();
    assert!(rig
        .store
        .compaction_cycle_progress(&rig.session.id)
        .unwrap_err()
        .is::<CompletionHistoryUnavailable>());
    assert!(rig.store.initialize_compaction_cycle(&rig.view()).is_err());
    assert_eq!(rig.state_bytes(), before);
    answer(&rig.store, &rig.session.id).await;
    assert!(rig
        .store
        .compaction_cycle_progress(&rig.session.id)
        .is_err());
}

#[tokio::test]
async fn undo_to_origin_preserves_only_a_previously_published_empty_session_origin() {
    let rig = Rig::new();
    let initial = rig.initialize();
    answer(&rig.store, &rig.session.id).await;
    rig.restore(0);
    let restored = rig.progress();
    assert_eq!(restored.completed_turns(), 0);
    assert!(restored.baseline().snapshot_id().is_none());
    assert!(restored.revision() > initial.revision());
    answer(&rig.store, &rig.session.id).await;
    assert_eq!(rig.progress().completed_turns(), 1);
}

#[tokio::test]
async fn fork_seals_an_independent_cycle_at_the_selected_checkpoint() {
    let rig = Rig::new();
    rig.initialize();
    answer(&rig.store, &rig.session.id).await;
    let source = rig.store.get_session(&rig.session.id).unwrap().unwrap();
    let original = rig.state_bytes();
    let mut branch = source.clone();
    branch.id = new_id();
    branch.parent_session = Some(source.id.clone());
    branch.parent_upto = Some(1);
    rig.store
        .restore_turn(&source, 1, Some(&mut branch))
        .unwrap();
    assert_eq!(rig.state_bytes(), original);
    assert_eq!(rig.progress().completed_turns(), 1);
    let state = rig
        .store
        .db
        .get_bounded::<CycleState>(STATES, &branch.id, MAX_STATE_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(state.session, branch.id);
    assert!(state.baseline.is_some());
    let child = rig.store.compaction_cycle_progress(&branch.id).unwrap();
    assert_eq!(child.completed_turns(), 1);
    assert_ne!(child.revision_id(), rig.progress().revision_id());
    answer(&rig.store, &branch.id).await;
    assert_eq!(
        rig.store
            .compaction_cycle_progress(&branch.id)
            .unwrap()
            .completed_turns(),
        2
    );
    assert_eq!(rig.progress().completed_turns(), 1);
    assert_eq!(rig.state_bytes(), original);
}

#[tokio::test]
async fn missing_or_rolled_back_cycle_documents_do_not_reinitialize_even_through_an_alias() {
    let rig = Rig::new();
    rig.initialize();
    let old_state = rig.state_bytes();
    let old_receipt = std::fs::read(rig.path(RECEIPTS)).unwrap();
    answer(&rig.store, &rig.session.id).await;
    rig.restore(1);
    assert_eq!(rig.progress().revision(), 2);
    std::fs::write(rig.path(STATES), old_state).unwrap();
    std::fs::write(rig.path(RECEIPTS), old_receipt).unwrap();
    let alias = Store::open(rig.root.join(".")).unwrap();
    assert!(alias.compaction_cycle_progress(&rig.session.id).is_err());
    assert!(alias.initialize_compaction_cycle(&rig.view()).is_err());
}

#[test]
fn deleting_state_and_receipt_before_first_snapshot_is_not_forgotten_by_drop() {
    let root = root();
    let store = Store::open(&root).unwrap();
    let source = store
        .create_session("synthetic cycle drop", "fixture")
        .unwrap();
    let history = store.completed_exchange_history(&source.id).unwrap();
    store.initialize_compaction_cycle(&history).unwrap();
    store.db.delete_durable(STATES, &source.id).unwrap();
    store.db.delete_durable(RECEIPTS, &source.id).unwrap();
    drop(store);
    let reopened = Store::open(root.join(".")).unwrap();
    assert!(reopened.compaction_cycle_progress(&source.id).is_err());
    assert!(reopened.initialize_compaction_cycle(&history).is_err());
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn initialization_failure_between_state_and_receipt_preserves_the_unknown_history_barrier() {
    let rig = Rig::new();
    let error = rig
        .store
        .initialize_cycle_checked(&rig.view(), &|| anyhow::bail!("synthetic publish failure"))
        .unwrap_err();
    assert!(error.is::<TurnCommitUnconfirmed>());
    assert!(rig.path(STATES).exists());
    assert!(!rig.path(RECEIPTS).exists());
    let marker = rig
        .root
        .join(RECOVERY)
        .join(format!("{}.json", digest(&rig.session.id).unwrap()));
    let original = std::fs::read(&marker).unwrap();
    let state = rig.state_bytes();
    let reopened = Store::open(&rig.root).unwrap();
    assert!(reopened
        .compaction_cycle_progress(&rig.session.id)
        .unwrap_err()
        .is::<TurnCommitUnconfirmed>());
    assert!(reopened.get_session(&rig.session.id).is_err());
    assert_eq!(std::fs::read(marker).unwrap(), original);
    assert_eq!(rig.state_bytes(), state);
}

#[test]
fn initialization_failure_after_receipt_does_not_report_success_or_repair_the_head() {
    let rig = Rig::new();
    let expected = rig.view();
    assert!(!rig.root.join(HEADS).exists());
    let error = rig
        .store
        .initialize_cycle_checked(&expected, &|| {
            std::fs::write(rig.root.join(HEADS), b"synthetic head publication failure")?;
            Ok(())
        })
        .unwrap_err();
    assert!(error.is::<TurnCommitUnconfirmed>());
    let state = rig.state_bytes();
    let receipt = std::fs::read(rig.path(RECEIPTS)).unwrap();
    let marker = rig
        .root
        .join(RECOVERY)
        .join(format!("{}.json", digest(&rig.session.id).unwrap()));
    let original = std::fs::read(&marker).unwrap();
    let reopened = Store::open(&rig.root).unwrap();
    assert!(reopened
        .compaction_cycle_progress(&rig.session.id)
        .unwrap_err()
        .is::<TurnCommitUnconfirmed>());
    assert!(reopened
        .initialize_compaction_cycle(&expected)
        .unwrap_err()
        .is::<TurnCommitUnconfirmed>());
    assert_eq!(rig.state_bytes(), state);
    assert_eq!(std::fs::read(rig.path(RECEIPTS)).unwrap(), receipt);
    assert_eq!(std::fs::read(marker).unwrap(), original);
    assert!(rig.root.join(HEADS).is_file());
}

#[test]
fn an_initialized_cycle_cannot_append_an_unsealed_legacy_first_snapshot() {
    let rig = Rig::new();
    rig.initialize();
    let state = rig.state_bytes();
    let head = std::fs::read(rig.path(HEADS)).unwrap();
    let legacy = TurnSnapshot {
        id: format!("{}:1", rig.session.id),
        session_id: rig.session.id.clone(),
        turn: 1,
        message_count: 0,
        checkpoint_ids: Vec::new(),
        prompt_tokens: 0,
        completion_tokens: 0,
        status: "done".into(),
        created_at: now_iso(),
    };
    assert!(rig.store.put_turn_snapshot(&legacy).is_err());
    assert!(rig
        .store
        .list_turn_snapshots(&rig.session.id)
        .unwrap()
        .is_empty());
    assert_eq!(rig.state_bytes(), state);
    assert_eq!(std::fs::read(rig.path(HEADS)).unwrap(), head);
    assert_eq!(rig.progress().completed_turns(), 0);
}

#[tokio::test]
async fn archive_round_trip_preserves_the_cycle_but_retires_pre_archive_cursors() {
    let rig = Rig::new();
    let initial = rig.initialize();
    answer(&rig.store, &rig.session.id).await;
    let state = rig.state_bytes();
    rig.store
        .set_session_archived(&rig.session.id, true)
        .unwrap();
    assert!(rig
        .store
        .compaction_cycle_progress(&rig.session.id)
        .is_err());
    assert_eq!(rig.state_bytes(), state);
    rig.store
        .set_session_archived(&rig.session.id, false)
        .unwrap();
    let restored = rig.progress();
    assert_eq!(restored.completed_turns(), 1);
    assert_eq!(restored.revision_id(), initial.revision_id());
    assert!(rig.view().completed_since(initial.baseline()).is_err());
    assert_eq!(rig.state_bytes(), state);
    answer(&rig.store, &rig.session.id).await;
    assert_eq!(rig.progress().completed_turns(), 2);
}

#[test]
fn unsupported_versions_and_malformed_cycle_documents_are_never_rewritten() {
    for malformed in [false, true] {
        let rig = Rig::new();
        rig.initialize();
        if malformed {
            let mut value: Value = serde_json::from_slice(&rig.state_bytes()).unwrap();
            value["unexpected"] = Value::Bool(true);
            rig.store.db.put(STATES, &rig.session.id, &value).unwrap();
        } else {
            let mut state = rig.state();
            state.version = 2;
            rig.store.db.put(STATES, &rig.session.id, &state).unwrap();
            rig.store
                .db
                .put(RECEIPTS, &rig.session.id, &digest(&state).unwrap())
                .unwrap();
        }
        let original = rig.state_bytes();
        assert!(rig
            .store
            .compaction_cycle_progress(&rig.session.id)
            .is_err());
        assert!(rig.store.initialize_compaction_cycle(&rig.view()).is_err());
        assert_eq!(rig.state_bytes(), original);
    }
}

#[test]
fn managed_cycle_does_not_allow_legacy_summary_writes_or_sqlite_downgrade() {
    let rig = Rig::new();
    rig.initialize();
    let original = rig.state_bytes();
    let source = std::fs::read(rig.path("sessions")).unwrap();
    assert!(rig
        .store
        .update_compaction(&rig.session.id, "synthetic unpaired summary", 1)
        .is_err());
    assert!(crate::store_sqlite::SqliteStore::open(&rig.root).is_err());
    assert_eq!(rig.state_bytes(), original);
    assert_eq!(std::fs::read(rig.path("sessions")).unwrap(), source);
    assert_eq!(rig.progress().completed_turns(), 0);
}

#[tokio::test]
async fn inconsistent_summary_coverage_is_rejected_before_initialization_writes() {
    let rig = Rig::new();
    answer(&rig.store, &rig.session.id).await;
    rig.store
        .update_compaction_cursor(
            &rig.session.id,
            "synthetic bad coverage",
            1,
            Some("not-the-original-message"),
        )
        .unwrap();
    assert!(rig.store.initialize_compaction_cycle(&rig.view()).is_err());
    assert!(!rig.path(STATES).exists() && !rig.path(RECEIPTS).exists());
}

#[tokio::test]
async fn cycle_checkpoint_is_private_and_old_snapshots_are_not_resigned() {
    let rig = Rig::new();
    let old = answer(&rig.store, &rig.session.id).await;
    let path = rig
        .root
        .join(TURNS)
        .join(format!("{}.json", sanitize(&old.id)));
    let original = std::fs::read(&path).unwrap();
    rig.initialize();
    let new = answer(&rig.store, &rig.session.id).await;
    assert_eq!(std::fs::read(path).unwrap(), original);
    let stored: Value = rig.store.db.get(TURNS, &new.id).unwrap().unwrap();
    assert!(stored["seal"]["compactionCycle"].is_object());
    let response =
        serde_json::to_value(rig.store.list_turn_snapshots(&rig.session.id).unwrap()).unwrap();
    assert!(!response.to_string().contains("compactionCycle"));
}

#[test]
fn absent_cycle_keeps_old_turn_head_and_checkpoint_hash_inputs_exact() {
    let old = r#"{"lineage":null,"base":null,"manifest":"","retired":{"prompt":0,"completion":0}}"#;
    let head: TurnHead = serde_json::from_str(old).unwrap();
    assert_eq!(serde_json::to_string(&head).unwrap(), old);
    let records: Vec<StoredTurn> = Vec::new();
    let entries: Vec<(&TurnSnapshot, &Option<String>)> = Vec::new();
    let expected = digest(&(
        "synthetic-session",
        entries,
        head.retired,
        &head.lineage,
        &head.base,
    ))
    .unwrap();
    assert_eq!(
        head.manifest("synthetic-session", &records).unwrap(),
        expected
    );
}

#[tokio::test]
async fn pruning_checkpoints_alone_cannot_claim_a_new_cycle_or_reuse_future_progress() {
    let rig = Rig::new();
    rig.initialize();
    for _ in 0..2 {
        answer(&rig.store, &rig.session.id).await;
    }
    rig.store
        .prune_turn_snapshots_after(&rig.session.id, 1)
        .unwrap();
    assert!(rig.state().baseline.is_none());
    assert!(rig
        .store
        .compaction_cycle_progress(&rig.session.id)
        .is_err());
    assert_eq!(
        rig.store
            .context_source_messages(&rig.session.id)
            .unwrap()
            .len(),
        4
    );
}

#[tokio::test]
async fn zero_turn_branch_and_undo_after_governance_only_use_a_verified_origin() {
    let rig = Rig::new();
    rig.initialize();
    let session = &rig.session.id;
    answer(&rig.store, session).await;
    rig.store
        .publish_compaction_summary(&rig.view(), "later", 2)
        .unwrap();
    answer(&rig.store, session).await;
    let parent = rig.store.get_session(session).unwrap().unwrap();
    let mut empty = parent.clone();
    empty.id = new_id();
    empty.parent_session = Some(session.clone());
    empty.parent_upto = Some(0);
    rig.store
        .restore_turn(&parent, 0, Some(&mut empty))
        .unwrap();
    assert_eq!(
        rig.store
            .compaction_cycle_progress(&empty.id)
            .unwrap()
            .completed_turns(),
        0
    );
    assert!(rig
        .store
        .context_source_messages(&empty.id)
        .unwrap()
        .is_empty());
    assert!(rig
        .store
        .get_session(&empty.id)
        .unwrap()
        .unwrap()
        .rolling_summary
        .is_none());
    answer(&rig.store, &empty.id).await;
    assert_eq!(
        rig.store
            .compaction_cycle_progress(&empty.id)
            .unwrap()
            .completed_turns(),
        1
    );
    let mut fork = parent.clone();
    fork.id = new_id();
    fork.parent_session = Some(session.clone());
    fork.parent_upto = Some(2);
    rig.store.restore_turn(&parent, 2, Some(&mut fork)).unwrap();
    let saved = rig
        .store
        .db
        .get_bounded::<CycleState>(STATES, &fork.id, MAX_STATE_BYTES)
        .unwrap()
        .unwrap();
    assert!(saved.empty_origin.is_none());
    assert_eq!(
        rig.store
            .compaction_cycle_progress(&fork.id)
            .unwrap()
            .completed_turns(),
        1
    );
    rig.store.restore_turn(&fork, 0, None).unwrap();
    assert!(rig.store.compaction_cycle_progress(&fork.id).is_err());
    assert!(rig
        .store
        .get_session(&fork.id)
        .unwrap()
        .unwrap()
        .rolling_summary
        .is_none());
    assert_eq!(rig.progress().completed_turns(), 1);
    rig.restore(0);
    let reboot = Store::open(&rig.root).unwrap();
    let origin = reboot.compaction_cycle_progress(session).unwrap();
    assert_eq!(origin.source(), CycleBaselineSource::NewSession);
    assert_eq!(origin.completed_turns(), 0);
    assert!(reboot
        .get_session(session)
        .unwrap()
        .unwrap()
        .rolling_summary
        .is_none());
}

mod projection;
