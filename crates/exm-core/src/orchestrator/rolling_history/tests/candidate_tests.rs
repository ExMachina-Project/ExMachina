use super::*;
use crate::orchestrator::request_context::{
    input_chars, HistoryMode, OptionalBlock, RequestContext,
};
use crate::provider::{ChatMessage, ToolCall, ToolSpec};
use crate::runtime::context::request_chars;

mod evidence_tests;

#[derive(Clone, Copy)]
enum Action {
    Fail,
    FailAfterText,
    FailAfterThinking,
    EmptyStream,
    Answer,
}

struct Capture {
    action: Action,
    seen: Arc<Mutex<Vec<ChatRequest>>>,
    script: Arc<Script>,
}

#[async_trait::async_trait]
impl LlmProvider for Capture {
    fn name(&self) -> &'static str {
        "local-window-test"
    }
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<ChatResponse> {
        if request
            .messages
            .first()
            .is_none_or(|m| m.content != crate::compaction::COMPACTER_SYSTEM)
        {
            self.seen.lock().push(request.clone());
        }
        self.script.chat(request).await
    }
    async fn stream(
        &self,
        request: ChatRequest,
        tx: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> anyhow::Result<ChatResponse> {
        self.seen.lock().push(request.clone());
        match self.action {
            Action::Fail => anyhow::bail!("first endpoint unavailable"),
            Action::FailAfterText | Action::FailAfterThinking => {
                let delta = if matches!(self.action, Action::FailAfterThinking) {
                    StreamDelta::Thinking("already observed".into())
                } else {
                    StreamDelta::Text("already delivered".into())
                };
                let _ = tx.send(delta);
                tokio::task::yield_now().await;
                anyhow::bail!("stream interrupted")
            }
            Action::EmptyStream => Ok(ChatResponse {
                prompt_tokens: 5,
                completion_tokens: 1,
                ..Default::default()
            }),
            Action::Answer => self.script.stream(request, tx).await,
        }
    }
}

fn entry(window: u64, ratio: f64) -> ModelEntry {
    ModelEntry {
        model: "fixed".into(),
        context_window: window,
        compaction_trigger: Some(CompactionTrigger::Context { ratio }),
        ..Default::default()
    }
}

fn routed(
    first: Action,
    second: Action,
    primary_window: Option<u64>,
    backup_window: u64,
    chars: usize,
) -> (Rig, Arc<Mutex<Vec<ChatRequest>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let rig = Rig::with_pool(
        Reply::Metered,
        36,
        false,
        primary_window.map(|window| entry(window, 0.9)),
        chars,
        |pool, script| {
            for (id, action) in [("fixture", first), ("backup", second)] {
                let capture = Capture {
                    action,
                    script: script.clone(),
                    seen: seen.clone(),
                };
                pool.insert(id, Arc::new(capture), "fixed");
            }
            pool.set_fallback("fixture", "backup");
            pool.set_models("backup", vec![entry(backup_window, 0.5)]);
        },
    );
    (rig, seen)
}

fn prompt(req: &ChatRequest) -> String {
    req.messages
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

// ToolGateway stores the CoreEvent in an event envelope. Rolling summaries
// use a dedicated envelope whose outer type is already context.compact.
fn trim_events<'a>(
    events: &'a [serde_json::Value],
    session: &'a str,
) -> impl DoubleEndedIterator<Item = &'a serde_json::Value> + 'a {
    events
        .iter()
        .filter(move |event| {
            event["type"] == "event"
                && event["from"] == "tools"
                && event["sessionId"] == session
                && event["payload"]["type"] == "context.trim"
                && event["payload"]["sessionId"] == session
        })
        .map(|event| &event["payload"]["payload"])
}

fn assert_fits(req: &ChatRequest, window: u64) {
    let chars = request_chars(&req.messages, &req.tools).unwrap();
    assert!(chars <= input_chars(window, 0.8));
    let output = req
        .max_tokens
        .expect("known window must include response allowance");
    assert!(
        output > 0
            && chars.div_ceil(crate::budget::CHARS_PER_TOKEN) as u64 + u64::from(output) <= window
    );
}

#[tokio::test]
async fn fallback_rechecks_the_actual_model_in_directed_single_and_planning() {
    for route in [Route::Single, Route::Directed, Route::Planning] {
        let (rig, seen) = routed(Action::Fail, Action::Answer, Some(100_000), 10_000, 35_000);
        rig.run(route).await.unwrap();
        let sent = seen.lock();
        assert_eq!(sent.len(), 2);
        assert_fits(&sent[0], 100_000);
        assert_fits(&sent[1], 10_000);
        assert!(prompt(&sent[0]).contains("[fixture-06]"));
        assert!(prompt(&sent[0]).contains("OLD-SUMMARY"));
        assert!(!prompt(&sent[1]).contains("[fixture-06]"));
        assert_eq!(prompt(&sent[1]).matches("NEW-SUMMARY").count(), 1);
        for request in sent.iter() {
            assert_eq!(prompt(request).matches("CURRENT-INPUT").count(), 1);
        }
        let events = rig
            .orchestrator
            .store
            .list_events(&rig.script.session)
            .unwrap();
        let event = events
            .iter()
            .find(|event| event["type"] == "context.compact")
            .unwrap();
        assert_eq!(event["payload"]["profile"], "backup");
        assert_eq!(event["payload"]["trigger"], "token-ratio");
        assert_eq!(rig.script.summaries.lock().len(), 1);
        assert_eq!(
            rig.orchestrator
                .store
                .usage_total_checked(&rig.script.session)
                .unwrap(),
            (34, 18, 2)
        );
    }
}

#[tokio::test]
async fn successful_primary_and_partial_text_never_prepare_abackup() {
    for (route, action) in [
        (Route::Single, Action::Answer),
        (Route::Single, Action::FailAfterText),
        (Route::Planning, Action::FailAfterText),
        (Route::Planning, Action::FailAfterThinking),
    ] {
        let (rig, seen) = routed(action, Action::Answer, Some(100_000), 10_000, 35_000);
        let result = rig.run(route).await;
        assert_eq!(result.is_ok(), matches!(action, Action::Answer));
        assert_eq!(seen.lock().len(), 1);
        assert!(rig.script.summaries.lock().is_empty());
    }
}

#[tokio::test]
async fn empty_stream_uses_the_same_budget_and_only_charges_actual_receipts() {
    for route in [Route::Single, Route::Planning] {
        let (rig, seen) = routed(
            Action::EmptyStream,
            Action::Fail,
            Some(10_000),
            1000,
            35_000,
        );
        rig.run(route).await.unwrap();
        let sent = seen.lock();
        assert_eq!(sent.len(), 2);
        assert_fits(&sent[0], 10_000);
        assert_eq!(prompt(&sent[0]), prompt(&sent[1]));
        assert_eq!(sent[0].max_tokens, sent[1].max_tokens);
        assert_eq!(sent[0].key_hint, sent[1].key_hint);
        assert_eq!(rig.script.summaries.lock().len(), 1);
        assert_eq!(
            rig.orchestrator
                .store
                .usage_total_checked(&rig.script.session)
                .unwrap(),
            (39, 19, 3)
        );
    }
}

#[tokio::test]
async fn unknown_primary_window_does_not_disable_atiny_backup_guard() {
    let (rig, seen) = routed(Action::Fail, Action::Answer, None, 32, 1000);
    let err = rig.run(Route::Single).await.unwrap_err();
    assert!(
        err.is::<crate::orchestrator::request_context::BudgetBlocked>(),
        "{err:#}"
    );
    assert_eq!(seen.lock().len(), 1);
    assert_eq!(seen.lock()[0].max_tokens, None);
    assert!(rig.script.summaries.lock().len() <= 1);
    let events = rig
        .orchestrator
        .store
        .list_events(&rig.script.session)
        .unwrap();
    let mut trims = trim_events(&events, &rig.script.session);
    let trim = trims
        .next()
        .expect("missing budget guard event for the backup");
    assert_eq!(trim["profile"], "backup");
    assert_eq!(trim["trigger"], "budget-guard");
    assert_eq!(trim["result"], "blocked");
    assert_eq!(trim["maxChars"], input_chars(32, 0.8));
    assert!(trims.next().is_none());
}

#[tokio::test]
async fn tool_step_checks_schemas_then_history_then_optional_blocks_and_preserves_the_batch() {
    let rig = Rig::with_model(Reply::Metered, 36, false, Some(entry(10_000, 0.95)), 10_000);
    let o = &rig.orchestrator;
    let session = &rig.script.session;
    let _round = crate::round_trace::RoundGuard::begin(session);
    let def = o.registry.primary().unwrap();
    let (chain, target) = o
        .resolve_business_chain(&def, ModelPurpose::Chat, "input", session, None)
        .await
        .unwrap();
    let candidate = &chain.candidates[0];
    let mut ctx = RequestContext::default();
    ctx.begin(o, &def, session, "input", HistoryMode::Single, &target)
        .await
        .unwrap();
    let mut system = "trusted rules\n".to_owned();
    ctx.append(&mut system, OptionalBlock::Stats, &"stats".repeat(400));
    ctx.append(&mut system, OptionalBlock::Skills, &"skill".repeat(400));
    ctx.append(&mut system, OptionalBlock::Memory, &"memory".repeat(400));
    system.push_str("\nmandatory system suffix");
    let mut messages = vec![
        ChatMessage::system(system),
        ChatMessage::user("new request"),
    ];
    let tools = vec![ToolSpec {
        name: "read".into(),
        description: "schema".repeat(500),
        parameters: serde_json::json!({"type":"object"}),
    }];
    let first = ctx
        .prepare(Some(o), &o.tools, session, candidate, &messages, &tools)
        .await
        .unwrap();
    assert!(first.messages[0].content.contains("memory"));
    assert!(rig.script.summaries.lock().is_empty());
    let mut call = ChatMessage::assistant("");
    call.tool_calls.push(ToolCall {
        id: "call-1".into(),
        name: "read".into(),
        arguments: serde_json::json!({"path":"fixture"}),
    });
    messages.push(call);
    let mut receipt = ChatMessage::tool_result("call-1", "\n验收未完成 receipt-42");
    receipt.name = Some("read".into());
    messages.push(receipt);
    // Cross the boundary only because the tools also occupy the window.
    // Removing the 10k old prefix must be enough without losing any block.
    let limit = input_chars(10_000, 0.8);
    let base = request_chars(&ctx.render(&messages).unwrap(), &tools).unwrap();
    let payload = limit.checked_sub(base).unwrap() + 1;
    messages
        .last_mut()
        .unwrap()
        .content
        .insert_str(0, &"z".repeat(payload));
    assert_eq!(
        request_chars(&ctx.render(&messages).unwrap(), &tools).unwrap(),
        limit + 1
    );
    assert!(request_chars(&ctx.render(&messages).unwrap(), &[]).unwrap() <= limit);
    let step = ctx
        .prepare(Some(o), &o.tools, session, candidate, &messages, &tools)
        .await
        .unwrap();
    assert_eq!(rig.script.summaries.lock().len(), 1);
    assert!(step.messages[0].content.contains("NEW-SUMMARY"));
    assert!(step.messages[0].content.contains("memory"));
    messages
        .last_mut()
        .unwrap()
        .content
        .push_str(&format!("\n{}", "z".repeat(27_000)));
    let bounded = ctx
        .prepare(Some(o), &o.tools, session, candidate, &messages, &tools)
        .await
        .unwrap();
    assert_eq!(rig.script.summaries.lock().len(), 1);
    assert!(request_chars(&bounded.messages, &tools).unwrap() <= input_chars(10_000, 0.8));
    assert!(bounded.messages[0]
        .content
        .contains("mandatory system suffix"));
    assert!(bounded.messages[0].content.contains("trusted rules"));
    let result = bounded.messages.last().unwrap();
    assert!(result.content.contains("验收未完成 receipt-42"));
    assert_eq!(result.tool_call_id.as_deref(), Some("call-1"));
    assert!(result.content.contains("历史内容已裁剪"));
    assert!(messages[0].content.contains("memory"));
    assert!(!messages.last().unwrap().content.contains("历史内容已裁剪"));
    let events = o.store.list_events(session).unwrap();
    let publication = events
        .iter()
        .find(|event| event["type"] == "context.compact")
        .unwrap();
    assert_eq!(publication["payload"]["trigger"], "budget-guard");
    let mut trims = trim_events(&events, session);
    let history = trims.next().expect("missing history-only budget guard");
    assert_eq!(history["result"], "history");
    assert_eq!(history["beforeChars"], limit + 1);
    assert_eq!(
        history["afterChars"],
        request_chars(&step.messages, &tools).unwrap()
    );
    let trimmed = trims.next().expect("missing tool result budget guard");
    assert_eq!(trimmed["result"], "trimmed");
    assert_eq!(
        trimmed["afterChars"],
        request_chars(&bounded.messages, &tools).unwrap()
    );
    assert_eq!(trimmed["shortenedMessages"], 1);
    assert!(trims.next().is_none());
    let kinds = trimmed["trims"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["block"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(kinds, ["memory", "skills", "stats"]);
}

#[tokio::test]
async fn manual_publication_refreshes_this_round_only_and_keeps_all_pending_inputs() {
    let rig = Rig::configured(Reply::Metered, 10, true);
    let o = &rig.orchestrator;
    let session = &rig.script.session;
    let _round = crate::round_trace::RoundGuard::begin(session);
    let def = o.registry.primary().unwrap();
    for i in 0..7 {
        o.ingest_user_message(session, &format!("MERGED-{i}"), None)
            .await
            .unwrap();
    }
    let (chain, target) = o
        .resolve_business_chain(&def, ModelPurpose::Chat, "input", session, None)
        .await
        .unwrap();
    let mut ctx = RequestContext::default();
    let inputs = ctx
        .begin(o, &def, session, "input", HistoryMode::Single, &target)
        .await
        .unwrap();
    let mut messages = vec![ChatMessage::system("rules")];
    messages.extend(inputs);
    assert!(ctx.render(&messages).unwrap()[0]
        .content
        .contains("OLD-SUMMARY"));
    crate::context_pruning::execution::scope(&def.identifier, session, session, async {
        let result = o
            .tools
            .execute_named_checked(
                &def.identifier,
                session,
                &[ToolName::ContextCompact],
                "context_compact",
                &serde_json::json!({"keepRecent":2}),
                Some("manual-current-round"),
            )
            .await
            .unwrap();
        assert!(result.ok, "{:?}", result.error);
        crate::context_pruning::execution::scope("child", "child", "child", async {
            assert!(!crate::context_pruning::execution::take_manual_summary(
                session
            ));
        })
        .await;
        ctx.refresh_manual(&o.store, session).unwrap();
        ctx.refresh_manual(&o.store, session).unwrap();
        let prepared = ctx
            .prepare(
                Some(o),
                &o.tools,
                session,
                &chain.candidates[0],
                &messages,
                &[],
            )
            .await
            .unwrap();
        let text = prepared
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(text.matches("NEW-SUMMARY").count(), 1);
        assert!(!text.contains("OLD-SUMMARY") && !text.contains("[fixture-"));
        for i in 0..7 {
            assert_eq!(text.matches(&format!("MERGED-{i}")).count(), 1);
        }
    })
    .await;
    let summaries = rig.script.summaries.lock();
    assert_eq!(summaries.len(), 1);
    assert!(summaries[0].contains("[fixture-09]"));
    assert!(!summaries[0].contains("MERGED-"));
    assert_eq!(
        o.store.get_session(session).unwrap().unwrap().summary_upto,
        Some(10)
    );
}

#[tokio::test]
async fn sliding_retarget_restores_unpublished_rows_for_alarger_window() {
    let rig = Rig::new(Reply::UnknownAndStop, 36);
    let o = &rig.orchestrator;
    let session = &rig.script.session;
    let def = o.registry.primary().unwrap();
    let (_, mut target) = o
        .resolve_business_chain(&def, ModelPurpose::Chat, "input", session, None)
        .await
        .unwrap();
    let params = CompactParams {
        sliding: true,
        trigger: 20,
        ..CompactParams::default()
    };
    let mut history = o
        .rolling_history(session, params, None, Some(&target))
        .unwrap();
    assert_eq!(history.uncovered().len(), 12);
    target.context_window = Some(100_000);
    target.compaction_trigger = Some(CompactionTrigger::Context { ratio: 0.95 });
    history
        .retarget(
            params,
            crate::compaction::trigger::BusinessPolicy {
                target: &target,
                budget_ratio: 0.8,
            },
        )
        .unwrap();
    assert_eq!(history.uncovered().len(), 32);
    assert_eq!(history.summary(), Some("OLD-SUMMARY"));
    assert!(!history.needs_summary());
    assert!(history.budget_guard());
    assert_eq!(history.uncovered().len(), 12);
    assert!(rig.script.summaries.lock().is_empty());
    assert_eq!(
        o.store.get_session(session).unwrap().unwrap().summary_upto,
        Some(4)
    );
}

#[tokio::test]
async fn managed_requests_bound_the_selected_model_and_keep_the_minimum_for_pruning() {
    let (rig, _) = routed(Action::Answer, Action::Answer, Some(10_000), 4_000, 128);
    let o = &rig.orchestrator;
    let session = &rig.script.session;
    let def = o.registry.primary().unwrap();
    let (mut chain, _) = o
        .resolve_business_chain(&def, ModelPurpose::Chat, "input", session, None)
        .await
        .unwrap();
    assert_eq!(chain.candidates.len(), 2);
    assert_eq!(
        o.pruning_budget(&chain),
        Some((4_000 - 2048) * crate::budget::CHARS_PER_TOKEN)
    );
    let policy = crate::config::ExperimentsConfig::default();
    let mut ctx = RequestContext::default();
    let mut system = "rules".to_owned();
    ctx.append(
        &mut system,
        OptionalBlock::Memory,
        &"optional".repeat(4_500),
    );
    let mut messages = vec![
        ChatMessage::system(system),
        ChatMessage::user("protected".repeat(2_000)),
    ];
    let prepared = ctx
        .prepare_managed(
            Some(o),
            &o.tools,
            Some(&def.identifier),
            session,
            &chain,
            &messages,
            &[],
            &policy,
        )
        .await
        .unwrap();
    assert_eq!(prepared.messages[0].content, "rules");
    assert_eq!(prepared.messages[1].content, messages[1].content);
    assert_eq!(prepared.output, 2048);
    assert!(request_chars(&prepared.messages, &[]).unwrap() > o.pruning_budget(&chain).unwrap());
    messages[1].content = "mandatory".repeat(5_000);
    let error = ctx
        .prepare_managed(
            Some(o),
            &o.tools,
            Some(&def.identifier),
            session,
            &chain,
            &messages,
            &[],
            &policy,
        )
        .await
        .err()
        .unwrap();
    assert!(error.is::<crate::orchestrator::request_context::BudgetBlocked>());
    chain.candidates[0].1 = chain.candidates[1].1.clone();
    assert!(o.pruning_budget(&chain).is_none());
    assert!(ctx
        .prepare_managed(
            Some(o),
            &o.tools,
            Some(&def.identifier),
            session,
            &chain,
            &messages,
            &[],
            &policy
        )
        .await
        .is_err());
    assert!(rig.script.business.lock().is_empty());
}

#[test]
fn spawn_only_uses_the_active_model_with_an_identical_channel() {
    let root = tempfile::tempdir().unwrap();
    let mut cfg = ExmConfig::load(root.path());
    cfg.active_profile = "fixture".into();
    cfg.llm.model = "team/chat".into();
    cfg.llm.base_url = "http://127.0.0.1/fixture".into();
    cfg.llm.api_key = "local-fixture".into();
    cfg.llm_profiles = vec![LlmProfile {
        id: cfg.active_profile.clone(),
        model: cfg.llm.model.clone(),
        base_url: cfg.llm.base_url.clone(),
        api_key: cfg.llm.api_key.clone(),
        api_keys: cfg.llm.api_keys.clone(),
        api_format: cfg.llm.api_format.clone(),
        client_identity: cfg.llm.client_identity.clone(),
        ..Default::default()
    }];
    let global: Arc<dyn LlmProvider> = Arc::new(crate::provider::MockLlmProvider);
    let pooled: Arc<dyn LlmProvider> = Arc::new(crate::provider::MockLlmProvider);
    let mut pool = ModelPool::new();
    pool.insert("fixture", pooled.clone(), "team/chat");
    pool.set_active("fixture");
    pool.set_models(
        "fixture",
        vec![ModelEntry {
            model: "team/chat".into(),
            ..entry(1024, 0.5)
        }],
    );
    pool.set_fallback("fixture", "unrelated");
    let candidate = pool.spawn_candidate(&cfg, global.clone());
    assert_eq!(candidate.0, "fixture");
    assert!(Arc::ptr_eq(&candidate.1, &pooled));
    assert_eq!(
        pool.compaction_candidate(&candidate)
            .unwrap()
            .context_window,
        Some(1024)
    );
    for mismatch in ["key", "endpoint", "model", "protocol", "profile"] {
        let mut changed = cfg.clone();
        match mismatch {
            "key" => changed.llm.api_key.push('x'),
            "endpoint" => changed.llm.base_url.push('x'),
            "model" => changed.llm.model.push('x'),
            "protocol" => changed.llm.api_format.push('x'),
            _ => changed.active_profile.push('x'),
        }
        let candidate = pool.spawn_candidate(&changed, global.clone());
        assert!(candidate.0.is_empty());
        assert!(Arc::ptr_eq(&candidate.1, &global));
        let target = pool.compaction_candidate(&candidate).unwrap();
        assert_eq!(target.context_window, None);
        assert_eq!(target.compaction_trigger, None);
    }
}
