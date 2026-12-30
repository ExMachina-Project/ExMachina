//! 全部夹具使用一次性数据根；不打开真实会话、不调用模型或改进度复选框。
#[path = "history_tests.rs"]
mod history_tests;

use super::*;
use crate::types::{Session, SpeechTag, Statement};
use serde_json::{json, Value};
use std::path::PathBuf;

struct Fixture {
    root: PathBuf,
    store: Store,
    session: Session,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("exm-completed-exchange-{}", new_id()));
        let store = Store::open(&root).unwrap();
        let session = store
            .create_session("synthetic exchange", "fixture")
            .unwrap();
        Self {
            root,
            store,
            session,
        }
    }

    fn input(&self, origin: Option<&str>, kind: InputKind) -> ChatMessage {
        let message = self
            .store
            .add_message(
                &self.session.id,
                MessageRole::User,
                origin,
                vec![Statement::new(SpeechTag::要求, "synthetic input")],
            )
            .unwrap();
        input(&message, kind);
        message
    }

    fn reply(&self, text: &str) -> ChatMessage {
        let message = self
            .store
            .add_message_full(
                &self.session.id,
                MessageRole::Orchestrator,
                Some("fixture"),
                vec![Statement::report(text)],
                None,
                Vec::new(),
                Vec::new(),
            )
            .unwrap();
        reply(&message, CompletionReason::Completed);
        message
    }

    fn records(&self) -> Vec<(TurnSnapshot, Option<CompletedExchange>)> {
        self.store
            .list_turn_snapshots(&self.session.id)
            .unwrap()
            .into_iter()
            .map(|snapshot| {
                let record = self
                    .store
                    .db
                    .get::<Value>("turn_snapshots", &snapshot.id)
                    .unwrap()
                    .unwrap();
                let completion = record["seal"]
                    .get("completedExchange")
                    .map(|value| serde_json::from_value(value.clone()).unwrap());
                (snapshot, completion)
            })
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn fifty_tools_and_stream_fragments_only_count_the_explicit_final_reply_once() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    let _round = crate::round_trace::RoundGuard::begin(session);
    scope(&fixture.store, session, async {
        let original = fixture.input(None, InputKind::Interactive);
        for index in 0..50 {
            crate::round_trace::push_thinking(session, "synthetic streaming fragment");
            crate::round_trace::push_tool(
                session,
                crate::round_trace::ToolCallRecord {
                    call_id: format!("synthetic-tool-{index}"),
                    agent_id: "fixture".into(),
                    tool: "read".into(),
                    args: json!({}),
                    ok: true,
                    duration_ms: 0,
                    summary: String::new(),
                },
            );
            fixture.store.add_message(
                session,
                MessageRole::Unit,
                Some("internal-member"),
                vec![Statement::report(
                    "internal progress is not the final reply",
                )],
            )?;
        }
        assert!(fixture.records().is_empty());
        let final_message = fixture.reply("synthetic final answer");
        let first = fixture.store.finish_turn(session, "done")?;
        let second = fixture.store.finish_turn(session, "done")?;
        assert_eq!(
            first.id, second.id,
            "重复收束返回同一已确认快照，不新增轮次或完整问答"
        );
        let records = fixture.records();
        assert_eq!(records.len(), 1);
        let completed = records[0].1.as_ref().unwrap();
        assert_eq!(
            completed.before, 0,
            "第一条输入位于before本身，不应被当作前轮消息"
        );
        assert_eq!(completed.inputs[0].id, original.id);
        assert_eq!(completed.reply_id, final_message.id);
        completed.verify_rows(&first, &fixture.store.context_source_messages(session)?)?;
        assert!(serde_json::to_value(&first)?
            .get("completedExchange")
            .is_none());
        assert!(serde_json::to_value(&first)?.get("seal").is_none());
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn failed_or_cancelled_attempts_do_not_count_and_a_successful_retry_counts_once() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    for status in [
        "failed",
        "cancelled",
        "timeout",
        "awaiting_decision",
        "done",
    ] {
        scope(&fixture.store, session, async {
            fixture.input(Some("im:synthetic-user(1)"), InputKind::Interactive);
            fixture.reply("synthetic final reply");
            fixture.store.finish_turn(session, status)?;
            Ok(())
        })
        .await
        .unwrap();
    }
    let records = fixture.records();
    assert_eq!(records.len(), 5);
    assert_eq!(
        records
            .iter()
            .filter(|(_, completed)| completed.is_some())
            .count(),
        1
    );
    assert_eq!(records.last().unwrap().0.status, "done");
}

#[tokio::test]
async fn done_alone_empty_reply_and_automatic_or_internal_inputs_are_not_completion_evidence() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    fixture.input(None, InputKind::Interactive);
    fixture.reply("outside an admitted attempt");
    fixture.store.finish_turn(session, "done").unwrap();
    for origin in [
        "auto:synthetic",
        "steer:1",
        "control:synthetic",
        "queue:auto",
        "internal:synthetic",
    ] {
        scope(&fixture.store, session, async {
            fixture.input(Some(origin), InputKind::Interactive);
            fixture.reply("synthetic final reply");
            fixture.store.finish_turn(session, "done")?;
            Ok(())
        })
        .await
        .unwrap();
    }
    for marker in ["  \n", "<沉默/>", "说明\n<沉默/>", "＜沉默 ／＞"] {
        scope(&fixture.store, session, async {
            fixture.input(None, InputKind::Interactive);
            fixture.reply(marker);
            fixture.store.finish_turn(session, "done")?;
            Ok(())
        })
        .await
        .unwrap();
    }
    scope(&fixture.store, session, async {
        fixture.input(None, InputKind::Interactive);
        fixture.store.finish_turn(session, "done")?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(fixture.records().len(), 11);
    assert!(fixture
        .records()
        .iter()
        .all(|(_, completed)| completed.is_none()));
}

#[tokio::test]
async fn each_real_dequeued_item_has_its_own_attempt_even_in_one_execution() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    let _round = crate::round_trace::RoundGuard::begin(session);
    let execution = crate::round_trace::execution_id(session).unwrap();
    let queued: Vec<_> = (0..3)
        .map(|index| {
            crate::task_queue::enqueue(session, &format!("synthetic queued {index}"), "queued", "")
                .unwrap()
        })
        .collect();
    assert!(fixture.records().is_empty(), "仅入队尚无消息或完成依据");
    assert_eq!(crate::task_queue::snapshot(session).queued, 3);
    for (index, task_id) in queued.into_iter().enumerate() {
        let dequeued = crate::task_queue::dequeue_next(session).unwrap();
        assert_eq!(dequeued.id, task_id);
        assert_eq!(dequeued.task, format!("synthetic queued {index}"));
        scope(&fixture.store, session, async {
            fixture.input(Some("queue:auto"), InputKind::Dequeued);
            fixture.reply("synthetic dequeued answer");
            fixture.store.finish_turn(session, "done")?;
            Ok(())
        })
        .await
        .unwrap();
        crate::task_queue::set_status(session, &task_id, "done", None);
        assert_eq!(
            crate::round_trace::execution_id(session).as_deref(),
            Some(execution.as_str())
        );
    }
    let records = fixture.records();
    let attempts: std::collections::BTreeSet<_> = records
        .iter()
        .map(|(_, completed)| completed.as_ref().unwrap().attempt_id())
        .collect();
    assert_eq!(attempts.len(), 3);
    assert!(records
        .iter()
        .all(|(_, completed)| completed.as_ref().unwrap().inputs[0].kind == InputKind::Dequeued));
    crate::task_queue::clear(session);
}

#[tokio::test]
async fn merged_inputs_have_one_answer_and_independent_sessions_never_share_the_attempt() {
    let first = Fixture::new();
    let second = Fixture::new();
    scope(&first.store, &first.session.id, async {
        first.input(None, InputKind::Interactive);
        first.input(Some("im:synthetic-user(2)"), InputKind::Interactive);
        scope(&second.store, &second.session.id, async {
            second.input(None, InputKind::Interactive);
            second.reply("second session answer");
            second.store.finish_turn(&second.session.id, "done")?;
            Ok(())
        })
        .await?;
        first.reply("one merged answer");
        first.store.finish_turn(&first.session.id, "done")?;
        Ok(())
    })
    .await
    .unwrap();
    let first_records = first.records();
    let second_records = second.records();
    let first_completed = first_records[0].1.as_ref().unwrap();
    let second_completed = second_records[0].1.as_ref().unwrap();
    assert_eq!(first_completed.inputs.len(), 2);
    assert_eq!(second_completed.inputs.len(), 1);
    assert_ne!(first_completed.attempt_id, second_completed.attempt_id);
}

#[tokio::test]
async fn child_tasks_and_unmarked_internal_reports_cannot_register_a_final_reply() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    scope(&fixture.store, session, async {
        fixture.input(None, InputKind::Interactive);
        let internal = fixture.store.add_message(
            session,
            MessageRole::Unit,
            Some("internal"),
            vec![Statement::report("internal report")],
        )?;
        let spawned = internal.clone();
        tokio::spawn(async move {
            reply(&spawned, CompletionReason::Completed);
        })
        .await?;
        fixture.store.finish_turn(session, "done")?;
        Ok(())
    })
    .await
    .unwrap();
    assert!(fixture.records()[0].1.is_none());
}

#[tokio::test]
async fn source_change_or_conflicting_final_replies_fail_closed_without_guessing() {
    for change_source in [false, true] {
        let fixture = Fixture::new();
        let session = &fixture.session.id;
        let result = scope(&fixture.store, session, async {
            fixture.input(None, InputKind::Interactive);
            fixture.reply("first final answer");
            if change_source {
                let mut changed = fixture.store.get_session(session)?.unwrap();
                changed.group_id = "other-fixture-group".into();
                fixture
                    .store
                    .put_session_with_source_generation(&changed, true)?;
                changed.group_id = fixture.session.group_id.clone();
                fixture
                    .store
                    .put_session_with_source_generation(&changed, true)?;
            } else {
                fixture.reply("another final answer is ambiguous");
            }
            fixture.store.finish_turn(session, "done")?;
            Ok(())
        })
        .await;
        assert!(result
            .unwrap_err()
            .is::<crate::store::TurnCommitUnconfirmed>());
        assert!(crate::store::ensure_history_ready(&fixture.store.db, session).is_err());
    }
}

#[tokio::test]
async fn old_done_snapshots_are_not_resigned_and_reopen_preserves_only_explicit_evidence() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    fixture
        .store
        .add_message(
            session,
            MessageRole::User,
            None,
            vec![Statement::report("old input")],
        )
        .unwrap();
    fixture.store.finish_turn(session, "done").unwrap();
    scope(&fixture.store, session, async {
        fixture.input(None, InputKind::Interactive);
        fixture.reply("new explicit final answer");
        fixture.store.finish_turn(session, "done")?;
        Ok(())
    })
    .await
    .unwrap();
    let records = fixture.records();
    assert!(records[0].1.is_none());
    assert!(records[1].1.is_some());
    let reopened = Store::open(&fixture.root).unwrap();
    assert_eq!(reopened.list_turn_snapshots(session).unwrap().len(), 2);
    for (snapshot, _) in records {
        let value = reopened
            .db
            .get::<Value>("turn_snapshots", &snapshot.id)
            .unwrap()
            .unwrap();
        assert_eq!(
            value["seal"].get("completedExchange").is_some(),
            snapshot.turn == 2
        );
    }
}

#[tokio::test]
async fn repeated_settle_checks_the_predecessor_not_the_published_history_version() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    for expected_turn in 1..=3 {
        scope(&fixture.store, session, async {
            let prior_history = fixture.store.history_version(session)?;
            fixture.input(None, InputKind::Interactive);
            fixture.reply("synthetic final reply");
            let first = fixture.store.finish_turn(session, "done")?;
            let published_history = fixture.store.history_version(session)?;
            assert_eq!(first.turn, expected_turn);
            assert_ne!(prior_history, published_history);
            let repeated = fixture.store.finish_turn(session, "done")?;
            assert_eq!(repeated.id, first.id);
            assert_eq!(fixture.store.history_version(session)?, published_history);
            assert_eq!(fixture.records().len(), expected_turn);
            Ok(())
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn restoring_identical_rows_retires_the_old_settle_attempt_even_without_a_removed_turn() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    let error = scope(&fixture.store, session, async {
        fixture.input(None, InputKind::Interactive);
        fixture.reply("synthetic final reply");
        let snapshot = fixture.store.finish_turn(session, "done")?;
        let rows = fixture.store.context_source_messages(session)?;
        let source = fixture.store.get_session(session)?.unwrap();
        let generation = fixture.store.registered_generation(&source)?;
        let history = fixture.store.history_version(session)?;
        fixture.store.restore_turn(&source, snapshot.turn, None)?;
        assert_eq!(
            serde_json::to_vec(&rows)?,
            serde_json::to_vec(&fixture.store.context_source_messages(session)?)?
        );
        assert_eq!(fixture.store.registered_generation(&source)?, generation);
        assert_ne!(fixture.store.history_version(session)?, history);
        fixture.store.finish_turn(session, "done")?;
        Ok(())
    })
    .await
    .unwrap_err();
    assert!(error.is::<crate::store::TurnCommitUnconfirmed>());
    assert!(crate::store::ensure_history_ready(&fixture.store.db, session).is_err());
}

#[tokio::test]
async fn undo_and_rewrite_reuse_the_display_turn_but_not_the_snapshot_or_completion_identity() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    for _ in 0..2 {
        scope(&fixture.store, session, async {
            fixture.input(None, InputKind::Interactive);
            fixture.reply("synthetic final answer");
            fixture.store.finish_turn(session, "done")?;
            Ok(())
        })
        .await
        .unwrap();
    }
    let original = fixture.records();
    let source = fixture.store.get_session(session).unwrap().unwrap();
    fixture.store.restore_turn(&source, 1, None).unwrap();
    scope(&fixture.store, session, async {
        fixture.input(None, InputKind::Interactive);
        fixture.reply("rewritten answer");
        fixture.store.finish_turn(session, "done")?;
        Ok(())
    })
    .await
    .unwrap();
    let rewritten = fixture.records();
    assert_eq!(rewritten.len(), 2);
    assert_eq!(original[0].0.id, rewritten[0].0.id);
    assert_eq!(original[1].0.turn, rewritten[1].0.turn);
    assert_ne!(original[1].0.id, rewritten[1].0.id);
    assert_ne!(
        original[1].1.as_ref().unwrap().attempt_id,
        rewritten[1].1.as_ref().unwrap().attempt_id
    );
}

#[test]
fn absent_completed_exchange_keeps_the_old_checkpoint_serialization_exact() {
    let fixture = Fixture::new();
    let ledger = serde_json::to_string(&fixture.session.ledger).unwrap();
    let old = format!(
        r#"{{"binding":"synthetic-binding","historyDomain":null,"prefix":"synthetic-prefix","instruction":null,"projection":null,"ledger":{ledger},"rollingSummary":null,"summaryUpto":null,"summaryCursor":null}}"#
    );
    let seal: crate::store::CheckpointSeal = serde_json::from_str(&old).unwrap();
    assert_eq!(
        serde_json::to_string(&seal).unwrap(),
        old,
        "旧缺字段不补null、不改变旧commit摘要输入"
    );
}

#[test]
fn a_silence_marker_in_any_final_statement_suppresses_the_entire_delivery() {
    assert!(!is_delivered_statements(&[
        Statement::report("nonempty prefix"),
        Statement::report("<沉默/>"),
    ]));
    assert!(is_delivered_statements(&[
        Statement::report("first delivered statement"),
        Statement::report("second delivered statement"),
    ]));
}

#[tokio::test]
async fn sealed_input_references_must_match_the_original_order_kind_and_unique_ids() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    let snapshot = scope(&fixture.store, session, async {
        fixture.input(None, InputKind::Interactive);
        fixture.input(Some("im:synthetic-user(2)"), InputKind::Interactive);
        fixture.reply("one merged answer");
        fixture.store.finish_turn(session, "done")
    })
    .await
    .unwrap();
    let rows = fixture.store.context_source_messages(session).unwrap();
    let completed = fixture.records()[0].1.clone().unwrap();
    completed.verify_rows(&snapshot, &rows).unwrap();
    let mut reversed = completed.clone();
    reversed.inputs.reverse();
    assert!(reversed.verify_rows(&snapshot, &rows).is_err());
    let mut duplicated = completed.clone();
    duplicated.inputs.push(duplicated.inputs[0].clone());
    assert!(duplicated.verify_rows(&snapshot, &rows).is_err());
    let mut wrong_kind = completed.clone();
    wrong_kind.inputs[0].kind = InputKind::Dequeued;
    assert!(wrong_kind.verify_rows(&snapshot, &rows).is_err());
    let mut missing = completed;
    missing.reply_id = new_id();
    assert!(missing.verify_rows(&snapshot, &rows).is_err());
}

#[tokio::test]
async fn an_observation_cannot_be_rebound_to_another_store_with_the_same_session_id() {
    let first = Fixture::new();
    let second = Fixture::new();
    second
        .store
        .put_session_with_source_generation(&first.session, true)
        .unwrap();
    let session = &first.session.id;
    let result = scope(&first.store, session, async {
        let message = second.store.add_message(
            session,
            MessageRole::User,
            None,
            vec![Statement::report("synthetic input in another store")],
        )?;
        input(&message, InputKind::Interactive);
        let message = second.store.add_message_full(
            session,
            MessageRole::Unit,
            Some("fixture"),
            vec![Statement::report("synthetic answer in another store")],
            None,
            Vec::new(),
            Vec::new(),
        )?;
        reply(&message, CompletionReason::Completed);
        second.store.finish_turn(session, "done")?;
        Ok(())
    })
    .await;
    assert!(result
        .unwrap_err()
        .is::<crate::store::TurnCommitUnconfirmed>());
    assert!(first.records().is_empty());
}

#[tokio::test]
async fn unregistered_legacy_sessions_continue_without_resigning_old_source_or_completion() {
    let fixture = Fixture::new();
    let legacy = Store::fresh_typed_session("synthetic legacy", "fixture", None, None, None);
    fixture
        .store
        .db
        .put("sessions", &legacy.id, &legacy)
        .unwrap();
    let original = std::fs::read(
        fixture
            .root
            .join("sessions")
            .join(format!("{}.json", legacy.id)),
    )
    .unwrap();
    let snapshot = scope(&fixture.store, &legacy.id, async {
        let message = fixture.store.add_message(
            &legacy.id,
            MessageRole::User,
            None,
            vec![Statement::report("synthetic legacy input")],
        )?;
        input(&message, InputKind::Interactive);
        let message = fixture.store.add_message_full(
            &legacy.id,
            MessageRole::Orchestrator,
            Some("fixture"),
            vec![Statement::report("synthetic legacy reply")],
            None,
            Vec::new(),
            Vec::new(),
        )?;
        reply(&message, CompletionReason::Completed);
        fixture.store.finish_turn(&legacy.id, "done")
    })
    .await
    .unwrap();
    let record = fixture
        .store
        .db
        .get::<Value>("turn_snapshots", &snapshot.id)
        .unwrap()
        .unwrap();
    assert!(record["seal"].get("completedExchange").is_none());
    assert!(fixture
        .store
        .registered_generation(&legacy)
        .unwrap()
        .is_none());
    assert_eq!(
        std::fs::read(
            fixture
                .root
                .join("sessions")
                .join(format!("{}.json", legacy.id))
        )
        .unwrap(),
        original
    );
}

#[tokio::test]
async fn removing_the_completion_evidence_is_not_accepted_as_an_old_snapshot() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    scope(&fixture.store, session, async {
        fixture.input(None, InputKind::Interactive);
        fixture.reply("synthetic final reply");
        fixture.store.finish_turn(session, "done")?;
        Ok(())
    })
    .await
    .unwrap();
    let snapshot = fixture.records()[0].0.clone();
    let mut stored = fixture
        .store
        .db
        .get::<Value>("turn_snapshots", &snapshot.id)
        .unwrap()
        .unwrap();
    stored["seal"]
        .as_object_mut()
        .unwrap()
        .remove("completedExchange")
        .unwrap();
    fixture
        .store
        .db
        .put("turn_snapshots", &snapshot.id, &stored)
        .unwrap();
    assert!(fixture.store.list_turn_snapshots(session).is_err());
}

#[tokio::test]
async fn an_idempotent_settle_must_not_hide_usage_added_after_the_published_answer() {
    let fixture = Fixture::new();
    let session = &fixture.session.id;
    let error = scope(&fixture.store, session, async {
        fixture.input(None, InputKind::Interactive);
        fixture.reply("synthetic final reply");
        fixture.store.finish_turn(session, "done")?;
        fixture
            .store
            .add_usage(session, 3, 1, "synthetic/late-usage")?;
        fixture.store.finish_turn(session, "done")?;
        Ok(())
    })
    .await
    .unwrap_err();
    assert!(error.is::<crate::store::TurnCommitUnconfirmed>());
    assert_eq!(
        fixture.store.usage_total_checked(session).unwrap(),
        (3, 1, 1)
    );
}

#[tokio::test]
async fn unknown_model_usage_is_failed_even_after_a_reply_and_a_cleanup_cancel() {
    let fixture = Fixture::new();
    let mut config = crate::config::ExmConfig::load_readonly(&fixture.root);
    config.data_dir = fixture.root.clone();
    config.agents_dir = fixture.root.join("registry");
    config.workspace_root = fixture.root.join("project");
    config.memory_md_path = fixture.root.join("project/MEMORY.md");
    config.use_mock = true;
    config.memory_enabled = false;
    config.security.auth_key = "synthetic-exchange-auth".into();
    config.llm = Default::default();
    config.llm_profiles.clear();
    config.hooks = Default::default();
    config.nexus.links.clear();
    config.nexus.devices.clear();
    config.mcp_servers.clear();
    config.experiments = Default::default();
    let core = crate::Core::with_config(config).unwrap();
    let session = core.create_session("unknown usage fixture").unwrap();
    let session_id = session.id.as_str();
    let _round = crate::round_trace::RoundGuard::begin(session_id);
    let error = scope(&core.store, session_id, async {
        let input_message = core.store.add_message(
            session_id,
            MessageRole::User,
            None,
            vec![Statement::report("synthetic input")],
        )?;
        input(&input_message, InputKind::Interactive);
        let reply_message = core.store.add_message_full(
            session_id,
            MessageRole::Orchestrator,
            Some("fixture"),
            vec![Statement::report(
                "a reply does not prove confirmed model usage",
            )],
            None,
            Vec::new(),
            Vec::new(),
        )?;
        reply(&reply_message, CompletionReason::Completed);
        crate::round_trace::request_cancel(session_id);
        core.orchestrator()
            .finalize_round(
                session_id,
                Err(anyhow::anyhow!(crate::tools::ModelUsageCommitUnconfirmed)),
                crate::types::ToolScope::Chat,
            )
            .await
    })
    .await
    .unwrap_err();
    assert!(error.is::<crate::tools::ModelUsageCommitUnconfirmed>());
    let records = core.store.list_turn_snapshots(session_id).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, "failed");
    let record = core
        .store
        .db
        .get::<Value>("turn_snapshots", &records[0].id)
        .unwrap()
        .unwrap();
    assert!(record["seal"].get("completedExchange").is_none());
    let events = core.store.list_events(session_id).unwrap();
    assert!(events
        .iter()
        .filter_map(|event| event.get("payload"))
        .any(|event| event["type"] == "run.error"
            && event["payload"]["completionReason"] == "failed"
            && event["payload"]["code"] == "model_usage_commit_unconfirmed"));
}
