//! SQLite单独失败关闭；不以旧快照或另一后端的证据替代原生接线。
use super::*;
use crate::compaction::progress::CompletionHistoryUnavailable;

fn isolated_root(name: &str) -> PathBuf {
    let root = if cfg!(unix) {
        PathBuf::from("/tmp/opencode")
    } else {
        std::env::temp_dir()
    };
    root.join(format!("exm-sqlite-completion-{name}-{}", new_id()))
}

#[test]
fn sqlite_done_and_empty_sessions_never_claim_fsdb_completion_evidence() {
    let root = isolated_root("history");
    let store = SqliteStore::open(&root).unwrap();
    let source = store
        .create_session("synthetic completion history", "fixture")
        .unwrap();
    assert!(store
        .completed_exchange_history(&source.id)
        .unwrap_err()
        .is::<CompletionHistoryUnavailable>());
    assert!(store
        .compaction_cycle_progress(&source.id)
        .unwrap_err()
        .is::<CompletionHistoryUnavailable>());
    let snapshot = TurnSnapshot {
        id: format!("{}:1", source.id),
        session_id: source.id.clone(),
        turn: 1,
        message_count: 0,
        checkpoint_ids: Vec::new(),
        prompt_tokens: 0,
        completion_tokens: 0,
        status: "done".into(),
        created_at: now_iso(),
    };
    store.put_turn_snapshot(&snapshot).unwrap();
    let old = serde_json::to_vec(&store.list_turn_snapshots(&source.id).unwrap()).unwrap();
    assert!(store
        .completed_exchange_history(&source.id)
        .unwrap_err()
        .is::<CompletionHistoryUnavailable>());
    assert_eq!(
        serde_json::to_vec(&store.list_turn_snapshots(&source.id).unwrap()).unwrap(),
        old
    );
    drop(store);
    let reopened = SqliteStore::open(&root).unwrap();
    assert!(reopened
        .completed_exchange_history(&source.id)
        .unwrap_err()
        .is::<CompletionHistoryUnavailable>());
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn sqlite_unknown_commit_barrier_precedes_the_unsupported_progress_error() {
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
