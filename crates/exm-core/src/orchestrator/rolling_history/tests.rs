//! 请求级回归。脚本模型只记录本次实际外发内容，使用隔离的本地会话。
use super::*;
use crate::{
    config::{CompactionTrigger, ExmConfig, LlmProfile, ModelEntry},
    model_routing::ModelRouting,
    provider::{ChatRequest, ChatResponse, LlmProvider, ModelPool, StreamDelta},
    types::{new_id, MessageRole, Statement, ToolName, ToolScope},
};
use parking_lot::Mutex;
use std::{path::PathBuf, sync::Arc};

#[derive(Clone, Copy)]
enum Reply {
    KnownFailure,
    Empty,
    Summary,
    Metered,
    UnknownAndStop,
}

#[derive(Clone, Copy)]
enum Route {
    Single,
    Directed,
    Planning,
}

struct Script {
    reply: Reply,
    session: String,
    summaries: Mutex<Vec<String>>,
    business: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl LlmProvider for Script {
    fn name(&self) -> &'static str {
        "rolling-history-fixture"
    }
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<ChatResponse> {
        let messages = request
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let content = if request
            .messages
            .first()
            .is_some_and(|m| m.content == crate::compaction::COMPACTER_SYSTEM)
        {
            self.summaries.lock().push(messages);
            match self.reply {
                Reply::KnownFailure => anyhow::bail!("fixture summary unavailable"),
                Reply::Empty => "  ".to_owned(),
                Reply::Summary | Reply::Metered => "NEW-SUMMARY".to_owned(),
                Reply::UnknownAndStop => {
                    crate::round_trace::request_cancel(&self.session);
                    return Err(anyhow::anyhow!("unconfirmed receipt")
                        .context(crate::tools::ModelUsageCommitUnconfirmed));
                }
            }
        } else {
            let planning = messages.contains("按 OrchestratorPlan 契约输出 JSON");
            self.business.lock().push(messages);
            if planning {
                serde_json::json!({
                    "goal":"fixture", "routeLevel":"L0", "boundary":{"inScope":[],"forbidden":[]},
                    "nodes":[], "finalAnswer":[Statement::report("fixture complete")]
                })
                .to_string()
            } else {
                "fixture complete".to_owned()
            }
        };
        Ok(ChatResponse {
            content,
            prompt_tokens: if matches!(self.reply, Reply::Metered) {
                17
            } else {
                0
            },
            completion_tokens: if matches!(self.reply, Reply::Metered) {
                9
            } else {
                0
            },
            ..Default::default()
        })
    }
    async fn stream(
        &self,
        request: ChatRequest,
        tx: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> anyhow::Result<ChatResponse> {
        let response = self.chat(request).await?;
        let _ = tx.send(StreamDelta::Text(response.content.clone()));
        Ok(response)
    }
}

struct Root(PathBuf);
impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
struct Rig {
    orchestrator: Arc<Orchestrator>,
    script: Arc<Script>,
    _core: crate::Core,
    _root: Root,
}
impl Rig {
    fn new(reply: Reply, count: usize) -> Self {
        Self::configured(reply, count, false)
    }

    fn configured(reply: Reply, count: usize, dynamic: bool) -> Self {
        Self::with_model(reply, count, dynamic, None, 360)
    }

    fn with_model(
        reply: Reply,
        count: usize,
        dynamic: bool,
        model: Option<ModelEntry>,
        old_chars: usize,
    ) -> Self {
        Self::with_pool(reply, count, dynamic, model, old_chars, |_, _| {})
    }

    fn with_pool(
        reply: Reply,
        count: usize,
        dynamic: bool,
        model: Option<ModelEntry>,
        old_chars: usize,
        configure: impl FnOnce(&mut ModelPool, &Arc<Script>),
    ) -> Self {
        let base = if cfg!(unix) {
            PathBuf::from("/tmp/opencode")
        } else {
            std::env::temp_dir()
        };
        let root = base.join(format!("exm-rolling-history-{}", new_id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        let mut cfg = ExmConfig::load(&root);
        cfg.use_mock = true;
        cfg.memory_enabled = false;
        cfg.data_dir = root.join("data");
        cfg.agents_dir = root.join("registry");
        cfg.workspace_root = root.join("project");
        cfg.memory_md_path = root.join("project/MEMORY.md");
        cfg.nexus.links.clear();
        cfg.nexus.devices.clear();
        cfg.mcp_servers.clear();
        cfg.llm.api_key.clear();
        cfg.llm.api_keys.clear();
        cfg.llm.base_url.clear();
        cfg.experiments = Default::default();
        cfg.experiments.dynamic_compaction = dynamic;
        cfg.security.context_budget_ratio = 0.8;
        cfg.llm_profiles = vec![LlmProfile {
            id: "fixture".into(),
            model: "fixed".into(),
            ..Default::default()
        }];
        cfg.active_profile = "fixture".into();
        let core = crate::Core::with_config(cfg.clone()).unwrap();
        core.registry
            .create_group(Some("rolling-fixture".into()), "Rolling fixture", "fixture")
            .unwrap();
        let mut primary: AgentDefinition = serde_json::from_value(serde_json::json!({
            "identifier":"fixture-primary","name":"Fixture","description":"isolated fixture","tier":"orchestrator","domain":"fixture"
        })).unwrap();
        let mut routing = ModelRouting::default();
        routing.set_default_model("fixture/fixed");
        primary.model_routing = Some(routing);
        core.registry
            .upsert_agent("rolling-fixture", primary, None)
            .unwrap();
        core.registry
            .set_primary("rolling-fixture", "fixture-primary")
            .unwrap();
        core.registry.set_active_group("rolling-fixture").unwrap();
        core.registry.set_active_single(None).unwrap();
        let session = core.create_session("isolated rolling history").unwrap().id;
        for i in 0..count {
            let role = if i % 2 == 0 {
                MessageRole::User
            } else {
                MessageRole::Orchestrator
            };
            let prefix = if i == 6 {
                "长".repeat(old_chars)
            } else {
                String::new()
            };
            let row = core
                .store
                .add_message(
                    &session,
                    role,
                    None,
                    vec![Statement::report(format!("{prefix}[fixture-{i:02}]"))],
                )
                .unwrap();
            if i == 3 {
                core.store
                    .update_compaction_cursor(&session, "OLD-SUMMARY", 4, Some(&row.id))
                    .unwrap();
            }
        }
        let script = Arc::new(Script {
            reply,
            session,
            summaries: Mutex::default(),
            business: Mutex::default(),
        });
        let mut pool = ModelPool::new();
        pool.insert("fixture", script.clone(), "fixed");
        // 仅脚本池携带候选，避免给未开放的网关策略写入或绕过启动检查。
        if let Some(model) = model {
            pool.set_models("fixture", vec![model]);
        }
        pool.set_active("fixture");
        configure(&mut pool, &script);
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
        orchestrator.orch_provider = script.clone();
        let orchestrator = Arc::new(orchestrator);
        orchestrator
            .tools
            .set_model_router(Arc::downgrade(&orchestrator));
        Self {
            orchestrator,
            script,
            _core: core,
            _root: Root(root),
        }
    }

    async fn run(&self, route: Route) -> anyhow::Result<()> {
        let _round = crate::round_trace::RoundGuard::begin(&self.script.session);
        self.run_in_round(route).await
    }

    async fn run_in_round(&self, route: Route) -> anyhow::Result<()> {
        let session = &self.script.session;
        let o = &self.orchestrator;
        let input = "CURRENT-INPUT";
        if matches!(route, Route::Directed) {
            return o.unit_direct_round(session, "fixture-primary", input).await;
        }
        o.ingest_user_message(session, input, None).await?;
        if matches!(route, Route::Planning) {
            o.plan(session, input).await?;
        } else {
            o.single_direct_round(session, input, ToolScope::Chat)
                .await?;
        }
        Ok(())
    }

    fn assert_history(&self, start: usize, end: usize, summary: &str) {
        let business = self.script.business.lock();
        assert_eq!(business.len(), 1);
        let sent = &business[0];
        assert_eq!(sent.matches(summary).count(), 1);
        assert_eq!(sent.matches("CURRENT-INPUT").count(), 1);
        for i in 0..end {
            let marker = format!("[fixture-{i:02}]");
            assert_eq!(
                sent.matches(&marker).count(),
                usize::from(i >= start),
                "{marker}"
            );
        }
        let state = self
            .orchestrator
            .store
            .get_session(&self.script.session)
            .unwrap()
            .unwrap();
        assert_eq!(state.summary_upto, Some(start));
        assert_eq!(state.rolling_summary.as_deref(), Some(summary));
    }
}

mod candidate_tests;
mod tool_gates;

#[tokio::test]
async fn explicit_context_keeps_every_uncovered_message_until_business_threshold() {
    for route in [Route::Single, Route::Directed, Route::Planning] {
        let rig = Rig::with_model(
            Reply::UnknownAndStop,
            52,
            false,
            Some(ModelEntry {
                model: "fixed".into(),
                context_window: 100_000,
                compaction_trigger: Some(CompactionTrigger::Context { ratio: 0.5 }),
                ..Default::default()
            }),
            360,
        );
        rig.run(route).await.unwrap();
        rig.assert_history(4, 52, "OLD-SUMMARY");
        assert!(rig.script.summaries.lock().is_empty());
    }
}

#[tokio::test]
async fn explicit_context_records_effective_threshold_and_only_published_rows() {
    for route in [Route::Single, Route::Directed, Route::Planning] {
        let rig = Rig::with_model(
            Reply::Summary,
            36,
            false,
            Some(ModelEntry {
                model: "fixed".into(),
                context_window: 10_000,
                compaction_trigger: Some(CompactionTrigger::Context { ratio: 0.5 }),
                ..Default::default()
            }),
            16_000,
        );
        rig.run(route).await.unwrap();
        let events = rig
            .orchestrator
            .store
            .list_events(&rig.script.session)
            .unwrap();
        let mut compact = events.iter().filter(|e| e["type"] == "context.compact");
        let event = &compact.next().unwrap()["payload"];
        assert!(compact.next().is_none());
        assert_eq!(event["profile"], "fixture");
        assert_eq!(event["model"], "fixed");
        assert_eq!(event["strategySource"], "model");
        assert_eq!(event["strategy"], "context");
        assert_eq!(event["threshold"]["budgetTokens"], 8_000);
        assert_eq!(event["threshold"]["atTokens"], 4_000);
        assert_eq!(event["trigger"], "token-ratio");
        assert_eq!(event["result"], "published");
        assert!(event["beforeTokens"].as_u64().unwrap() >= 4_000);
        assert!(event["afterTokens"].as_u64().unwrap() < 4_000);
        for private in [
            "CURRENT-INPUT",
            "[fixture-",
            "OLD-SUMMARY",
            "NEW-SUMMARY",
            "长",
        ] {
            assert!(!event.to_string().contains(private));
        }
        let split = 4 + event["compactedMessages"].as_u64().unwrap() as usize;
        assert!(split > 6);
        rig.assert_history(split, 36, "NEW-SUMMARY");
        assert_eq!(rig.script.summaries.lock().len(), 1);
    }
}

#[tokio::test]
async fn explicit_turns_never_substitutes_row_count_for_missing_cycle() {
    for route in [Route::Single, Route::Directed, Route::Planning] {
        let rig = Rig::with_model(
            Reply::UnknownAndStop,
            52,
            false,
            Some(ModelEntry {
                model: "fixed".into(),
                context_window: 100_000,
                compaction_trigger: Some(CompactionTrigger::Turns { every: 3 }),
                ..Default::default()
            }),
            360,
        );
        let error = rig.run(route).await.unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<crate::compaction::trigger::TriggerError>(),
                Some(crate::compaction::trigger::TriggerError::ProgressUnverified)
            ),
            "{error:#}"
        );
        assert!(rig.script.summaries.lock().is_empty());
        assert!(rig.script.business.lock().is_empty());
    }
}

#[tokio::test]
async fn failed_or_empty_summary_keeps_all_48_uncovered_rows_on_business_requests() {
    for (route, reply) in [
        (Route::Single, Reply::KnownFailure),
        (Route::Directed, Reply::Empty),
        (Route::Planning, Reply::KnownFailure),
    ] {
        let rig = Rig::new(reply, 52);
        rig.run(route).await.unwrap();
        rig.assert_history(4, 52, "OLD-SUMMARY");
        assert_eq!(rig.script.summaries.lock().len(), 1);
    }
}

#[tokio::test]
async fn larger_threshold_preserves_all_48_uncovered_rows_in_both_views() {
    let rig = Rig::new(Reply::UnknownAndStop, 52);
    let o = &rig.orchestrator;
    let def = o.registry.primary().unwrap();
    let (_, target) = o
        .resolve_business_chain(
            &def,
            ModelPurpose::Chat,
            "fixture",
            &rig.script.session,
            None,
        )
        .await
        .unwrap();
    for base in [CompactParams::direct(), CompactParams::default()] {
        let history = o
            .compact_for_agent(
                &def,
                &rig.script.session,
                CompactParams {
                    trigger: 80,
                    ..base
                },
                false,
                &target,
            )
            .await
            .unwrap();
        let history = history.current();
        assert_eq!(history.summary.as_deref(), Some("OLD-SUMMARY"));
        let direct = crate::orchestrator::history_with_ambient(&history.rows);
        assert_eq!(direct.len(), 48);
        let group = history.render();
        assert_eq!(group.recent.lines().count(), 48);
        for (index, (row, line)) in direct.iter().zip(group.recent.lines()).enumerate() {
            let marker = format!("[fixture-{:02}]", index + 4);
            assert!(row.content.ends_with(&marker) && line.ends_with(&marker));
        }
    }
    assert!(rig.script.summaries.lock().is_empty());
}

#[tokio::test]
async fn disabled_summary_source_replays_visible_rows_without_model_or_shared_summary() {
    let rig = Rig::new(Reply::UnknownAndStop, 52);
    rig.orchestrator
        .store
        .set_disabled_context_sources(&rig.script.session, &["retrieval".to_owned()])
        .unwrap();
    rig.run(Route::Planning).await.unwrap();
    assert!(rig.script.summaries.lock().is_empty());
    let business = rig.script.business.lock();
    assert_eq!(business.len(), 1);
    assert!(!business[0].contains("OLD-SUMMARY"));
    for i in 0..52 {
        assert_eq!(business[0].matches(&format!("[fixture-{i:02}]")).count(), 1);
    }
}

#[tokio::test]
async fn not_due_keeps_prior_summary_and_never_invokes_summary_route() {
    for route in [Route::Single, Route::Planning] {
        let rig = Rig::new(Reply::UnknownAndStop, 14);
        rig.run(route).await.unwrap();
        rig.assert_history(4, 14, "OLD-SUMMARY");
        assert!(rig.script.summaries.lock().is_empty());
    }
}

#[tokio::test]
async fn published_summary_removes_only_covered_rows_from_each_request() {
    for route in [Route::Single, Route::Planning] {
        let rig = Rig::new(Reply::Summary, 52);
        rig.run(route).await.unwrap();
        let split = rig
            .orchestrator
            .store
            .get_session(&rig.script.session)
            .unwrap()
            .unwrap()
            .summary_upto
            .unwrap();
        assert!(
            split > 4
                && split
                    <= 53
                        - if matches!(route, Route::Planning) {
                            12
                        } else {
                            20
                        }
        );
        rig.assert_history(split, 52, "NEW-SUMMARY");
        let summaries = rig.script.summaries.lock();
        assert_eq!(summaries.len(), 1);
        assert!(summaries[0].contains("OLD-SUMMARY"));
        assert!(!summaries[0].contains("CURRENT-INPUT"));
        for i in 0..52 {
            let marker = format!("[fixture-{i:02}]");
            assert_eq!(
                summaries[0].matches(&marker).count(),
                usize::from((4..split).contains(&i)),
                "{marker}"
            );
        }
    }
}

#[tokio::test]
async fn unknown_summary_usage_wins_over_same_poll_stop_and_blocks_business_call() {
    let rig = Rig::new(Reply::UnknownAndStop, 52);
    let error = rig.run(Route::Planning).await.unwrap_err();
    assert!(
        error.is::<crate::tools::ModelUsageCommitUnconfirmed>(),
        "{error:#}"
    );
    assert_eq!(rig.script.summaries.lock().len(), 1);
    assert!(rig.script.business.lock().is_empty());
}

#[tokio::test]
async fn known_summary_failure_is_retried_on_new_input_without_losing_old_history() {
    for route in [Route::Single, Route::Directed, Route::Planning] {
        let rig = Rig::with_model(
            Reply::KnownFailure,
            52,
            false,
            Some(ModelEntry {
                model: "fixed".into(),
                context_window: 100_000,
                ..Default::default()
            }),
            360,
        );
        for attempt in 1..=2 {
            rig.run(route).await.unwrap();
            assert_eq!(rig.script.summaries.lock().len(), attempt);
            let business = rig.script.business.lock();
            assert_eq!(business.len(), attempt);
            let sent = business.last().unwrap();
            assert_eq!(sent.matches("OLD-SUMMARY").count(), 1);
            for index in 0..52 {
                assert_eq!(
                    sent.matches(&format!("[fixture-{index:02}]")).count(),
                    usize::from(index >= 4),
                );
            }
        }
        let state = rig
            .orchestrator
            .store
            .get_session(&rig.script.session)
            .unwrap()
            .unwrap();
        assert_eq!(state.rolling_summary.as_deref(), Some("OLD-SUMMARY"));
        assert_eq!(state.summary_upto, Some(4));
        assert!(!rig
            .orchestrator
            .store
            .list_events(&rig.script.session)
            .unwrap()
            .iter()
            .any(|event| event["type"] == "context.compact"));
    }
}

#[tokio::test]
async fn unconfirmed_summary_usage_finalizes_as_failed_even_when_the_round_was_stopped() {
    for route in [Route::Single, Route::Directed, Route::Planning] {
        let rig = Rig::new(Reply::UnknownAndStop, 52);
        let session = &rig.script.session;
        let _round = crate::round_trace::RoundGuard::begin(session);
        let result = rig
            .run_in_round(route)
            .await
            .map(|()| crate::types::CompletionReason::Completed);
        assert!(crate::round_trace::is_cancelled(session));
        let error = rig
            .orchestrator
            .finalize_round(session, result, ToolScope::Chat)
            .await
            .unwrap_err();
        assert!(error.is::<crate::tools::ModelUsageCommitUnconfirmed>());
        assert_eq!(rig.script.summaries.lock().len(), 1);
        assert!(rig.script.business.lock().is_empty());
        let events = rig.orchestrator.store.list_events(session).unwrap();
        let failures = events
            .iter()
            .filter(|event| {
                event["type"] == "event"
                    && event["sessionId"] == *session
                    && event["payload"]["type"] == "run.error"
            })
            .map(|event| &event["payload"]["payload"])
            .collect::<Vec<_>>();
        assert_eq!(failures.len(), 1);
        let failure = failures[0];
        assert_eq!(failure["completionReason"], "failed");
        assert_eq!(failure["code"], "model_usage_commit_unconfirmed");
        assert_eq!(failure["usageCommitUnconfirmed"], true);
        assert_eq!(failure["actionMayHaveCompleted"], true);
        assert_eq!(failure["replayAllowed"], false);
        assert!(!events
            .iter()
            .any(|event| event["type"] == "context.compact"));
        let snapshots = rig.orchestrator.store.list_turn_snapshots(session).unwrap();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].status, "failed");
        let state = rig
            .orchestrator
            .store
            .get_session(session)
            .unwrap()
            .unwrap();
        assert_eq!(state.rolling_summary.as_deref(), Some("OLD-SUMMARY"));
        assert_eq!(state.summary_upto, Some(4));
    }
}

#[tokio::test]
async fn directed_history_does_not_disclose_another_members_rows_or_shared_summary() {
    let rig = Rig::new(Reply::UnknownAndStop, 52);
    rig.orchestrator
        .store
        .add_message(
            &rig.script.session,
            MessageRole::Unit,
            Some("other-member"),
            vec![Statement::report("OTHER-PRIVATE")],
        )
        .unwrap();
    rig.run(Route::Directed).await.unwrap();
    assert!(rig.script.summaries.lock().is_empty());
    let business = rig.script.business.lock();
    assert_eq!(business.len(), 1);
    assert!(business[0].contains("[fixture-00]"));
    assert!(!business[0].contains("OTHER-PRIVATE"));
    assert!(!business[0].contains("OLD-SUMMARY"));
}

#[tokio::test]
async fn manual_summary_requires_scope_and_bills_one_incremental_publication() {
    let rig = Rig::configured(Reply::Metered, 10, true);
    let session = &rig.script.session;
    let _round = crate::round_trace::RoundGuard::begin(session);
    let o = &rig.orchestrator;
    let allow = [ToolName::ContextCompact];
    let args = serde_json::json!({"keepRecent":2,"note":"retain decisions"});
    for (scope, invalid) in [
        (&[][..], args.clone()),
        (&allow[..], serde_json::json!({"sessionId":"other"})),
        (&allow[..], serde_json::json!({"path":"other"})),
    ] {
        let result = o
            .tools
            .execute(
                "fixture-primary",
                session,
                scope,
                ToolName::ContextCompact,
                &invalid,
            )
            .await;
        assert!(!result.ok);
    }
    assert!(rig.script.summaries.lock().is_empty());
    for index in 0..2 {
        let result = o
            .tools
            .execute_named_checked(
                "fixture-primary",
                session,
                &allow,
                "context_compact",
                &args,
                Some(&format!("call-{index}")),
            )
            .await
            .unwrap();
        assert!(result.ok, "{:?}", result.error);
        assert!(result.output.contains(if index == 0 {
            "已压缩 4 条"
        } else {
            "无需压缩"
        }));
    }
    let summaries = rig.script.summaries.lock();
    assert_eq!(summaries.len(), 1);
    assert!(summaries[0].contains("retain decisions"));
    assert!(summaries[0].contains("OLD-SUMMARY"));
    for i in 0..10 {
        assert_eq!(
            summaries[0].contains(&format!("[fixture-{i:02}]")),
            (4..8).contains(&i)
        );
    }
    assert_eq!(o.store.usage_total_checked(session).unwrap(), (17, 9, 1));
    assert_eq!(
        o.store.usage_recent(session, 1)[0]["model"],
        "fixture/fixed"
    );
    let state = o.store.get_session(session).unwrap().unwrap();
    assert_eq!(state.summary_upto, Some(8));
    assert_eq!(state.rolling_summary.as_deref(), Some("NEW-SUMMARY"));
    let events = o.store.list_events(session).unwrap();
    let mut events = events
        .iter()
        .filter(|event| event["type"] == "context.compact");
    let publication = events.next().unwrap();
    assert_eq!(publication["payload"]["trigger"], "manual");
    assert_eq!(publication["payload"]["compactedMessages"], 4);
    assert!(events.next().is_none());
}

#[tokio::test]
async fn manual_summary_cannot_bypass_experiments_disabled_source_or_directed_history() {
    for mode in ["off", "disabled", "directed", "short"] {
        let rig = Rig::configured(
            Reply::UnknownAndStop,
            if mode == "short" { 6 } else { 10 },
            mode != "off",
        );
        let session = &rig.script.session;
        let _round = crate::round_trace::RoundGuard::begin(session);
        let o = &rig.orchestrator;
        if mode == "disabled" {
            o.store
                .set_disabled_context_sources(session, &["retrieval".to_owned()])
                .unwrap();
        } else if mode == "directed" {
            o.store
                .add_message(
                    session,
                    MessageRole::Unit,
                    Some("other"),
                    vec![Statement::report("PRIVATE")],
                )
                .unwrap();
        }
        let result = o
            .tools
            .execute_named_checked(
                "fixture-primary",
                session,
                &[ToolName::ContextCompact],
                "context_compact",
                &serde_json::json!({"keepRecent":2}),
                None,
            )
            .await
            .unwrap();
        assert_eq!(result.ok, matches!(mode, "directed" | "short"));
        assert!(!result.output.contains("PRIVATE"));
        assert!(rig.script.summaries.lock().is_empty());
        assert_eq!(
            o.store.get_session(session).unwrap().unwrap().summary_upto,
            Some(4)
        );
    }
}

#[tokio::test]
async fn manual_summary_failure_or_unconfirmed_usage_never_reports_publication() {
    for (reply, nested) in [
        (Reply::KnownFailure, false),
        (Reply::Empty, false),
        (Reply::UnknownAndStop, false),
        (Reply::UnknownAndStop, true),
    ] {
        let rig = Rig::configured(reply, 10, true);
        let session = &rig.script.session;
        let _round = crate::round_trace::RoundGuard::begin(session);
        let o = &rig.orchestrator;
        let args = serde_json::json!({"keepRecent": 2});
        let (name, args) = if nested {
            (
                "programmatic",
                serde_json::json!({"steps":[{"tool":"context_compact", "args":args}]}),
            )
        } else {
            ("context_compact", args)
        };
        let result = o
            .tools
            .execute_named_checked(
                "fixture-primary",
                session,
                &[ToolName::ContextCompact, ToolName::Programmatic],
                name,
                &args,
                Some("manual-call"),
            )
            .await;
        if matches!(reply, Reply::UnknownAndStop) {
            let err = result.err().expect("费用未确认必须终止运行");
            assert!(
                err.is::<crate::tools::ModelUsageCommitUnconfirmed>(),
                "{err:#}"
            );
        } else {
            assert!(!result.unwrap().ok);
        }
        assert_eq!(rig.script.summaries.lock().len(), 1);
        assert!(rig.script.business.lock().is_empty());
        assert_eq!(
            o.store.get_session(session).unwrap().unwrap().summary_upto,
            Some(4)
        );
        assert!(!o
            .store
            .list_events(session)
            .unwrap()
            .iter()
            .any(|e| e["type"] == "context.compact"));
    }
}
