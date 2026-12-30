//! Ordinary single-agent governance requests use only the fixed Summary model.
use super::group_request_tests::{disable_optional_sources, scripted_host};
use super::*;
use crate::context_pruning::{digest, ProjectionStore};
use crate::types::ToolScope;

#[derive(Clone, Copy)]
enum PruneReply {
    Exclude,
    Malformed,
    Keep,
    MissingUsage,
    Timeout,
    ForeignProposal,
}
struct PruningScript {
    requests: Mutex<Vec<ChatRequest>>,
    reply: PruneReply,
}
#[async_trait::async_trait]
impl LlmProvider for PruningScript {
    fn name(&self) -> &'static str {
        "isolated-ordinary-pruning"
    }
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse> {
        self.requests.lock().push(request.clone());
        if request.model == "summary-model" && matches!(self.reply, PruneReply::Timeout) {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
        let content = if request.model == "summary-model" {
            let candidates: serde_json::Value =
                serde_json::from_str(&request.messages.last().unwrap().content)?;
            let candidates = candidates.as_array().unwrap();
            anyhow::ensure!(
                candidates.len() == 1,
                "only the host-proven old duplicate is eligible"
            );
            let source = &candidates[0]["fragment"];
            anyhow::ensure!(source["protection"] == json!([]));
            anyhow::ensure!(source["supersededBy"].is_string());
            match self.reply {
                PruneReply::Exclude | PruneReply::MissingUsage | PruneReply::Timeout => json!([{"fragmentId":source["fragmentId"],
                    "sourceVersion":source["sourceVersion"],"reason":"identical retained replacement",
                    "action":{"action":"exclude"}}]).to_string(),
                PruneReply::Keep => json!([{"fragmentId":source["fragmentId"],
                    "sourceVersion":source["sourceVersion"],"reason":"retain the source",
                    "action":{"action":"keep"}}]).to_string(),
                PruneReply::ForeignProposal => json!([{"fragmentId":"invented-source",
                    "sourceVersion":source["sourceVersion"],"reason":"unapproved source",
                    "action":{"action":"exclude"}}]).to_string(),
                PruneReply::Malformed => "{broken-proposal".into(),
            }
        } else {
            anyhow::ensure!(request.model == "business-model");
            "Bounded fixture response with no external effects.".into()
        };
        let unknown =
            request.model == "summary-model" && matches!(self.reply, PruneReply::MissingUsage);
        Ok(ChatResponse {
            content,
            prompt_tokens: if unknown { 0 } else { 4 },
            completion_tokens: if unknown { 0 } else { 2 },
            ..Default::default()
        })
    }
    async fn stream(
        &self,
        request: ChatRequest,
        tx: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> Result<ChatResponse> {
        let response = self.chat(request).await?;
        let _ = tx.send(StreamDelta::Text(response.content.clone()));
        Ok(response)
    }
}

#[tokio::test]
#[cfg_attr(not(unix), ignore = "requires Unix durable governance publication")]
async fn ordinary_count_and_token_triggers_send_only_approved_candidates_and_keep_full_sources() {
    for (trigger, count, copies) in [("count-fallback", 45, 40), ("token-ratio", 15, 400)] {
        for reply in [PruneReply::Exclude, PruneReply::Malformed] {
            let mut rig = Rig::new(false, Reply::Valid, AssignmentMode::Fixed);
            let mut config = (*rig.core.config()).clone();
            config.experiments.context_pruning = true;
            config.compaction.trigger_ratio = if trigger == "token-ratio" { 0.1 } else { 0.0 };
            rig.core.apply_config(config.clone()).unwrap();
            disable_optional_sources(&rig.core, &rig.session.id);
            let constraint = "Never publish. PRIVATE_ORDINARY_USER_REQUIREMENT";
            rig.input(constraint);
            let duplicate = "bounded duplicate observation ".repeat(copies);
            for index in 0..count {
                let body = if index == 0 || index == count - 1 {
                    duplicate.clone()
                } else {
                    format!("distinct retained observation {index}")
                };
                rig.core
                    .store
                    .add_message(
                        &rig.session.id,
                        MessageRole::Orchestrator,
                        None,
                        vec![Statement::report(body)],
                    )
                    .unwrap();
            }
            let originals = rig
                .core
                .store
                .context_source_messages(&rig.session.id)
                .unwrap();
            let duplicate_wire =
                crate::context_pruning::Catalog::history(&rig.session.id, &originals, None)
                    .unwrap()
                    .fragments[1]
                    .messages[0]
                    .content
                    .clone();
            assert!(duplicate_wire.ends_with(&duplicate));
            let script = Arc::new(PruningScript {
                requests: Mutex::new(Vec::new()),
                reply,
            });
            rig.orchestrator = scripted_host(&rig.core, script.clone());
            for round in 0..3 {
                rig.orchestrator
                    .handle_user_message_scoped(
                        &rig.session.id,
                        &format!("Inspect the local fixture in bounded round {round}."),
                        ToolScope::Chat,
                        None,
                    )
                    .await
                    .unwrap();
            }
            let requests = script.requests.lock();
            let governance: Vec<_> = requests
                .iter()
                .filter(|request| request.model == "summary-model")
                .collect();
            assert_eq!(
                governance.len(),
                1,
                "unchanged/no-progress candidates must not be retried"
            );
            assert!(governance[0].tools.is_empty());
            assert_eq!(
                governance[0].max_tokens,
                Some(config.experiments.context_pruning_limits.max_output_tokens)
            );
            assert!(!governance[0]
                .messages
                .iter()
                .any(|message| message.content.contains(constraint)));
            let business: Vec<_> = requests
                .iter()
                .filter(|request| request.model == "business-model")
                .collect();
            assert_eq!(business.len(), 3);
            for request in &business {
                assert_eq!(request.max_tokens, Some(2048));
                assert!(request
                    .messages
                    .iter()
                    .any(|message| message.content.contains(constraint)));
                assert_eq!(
                    request
                        .messages
                        .iter()
                        .filter(|message| message.content == duplicate_wire)
                        .count(),
                    if matches!(reply, PruneReply::Exclude) {
                        1
                    } else {
                        2
                    }
                );
                let limit = rig.orchestrator.pruning_budget(&rig.chain).unwrap();
                assert!(
                    crate::runtime::context::request_chars(&request.messages, &request.tools)
                        .unwrap()
                        <= limit
                );
            }
            assert_eq!(
                requests.len(),
                4,
                "no full-history summary, selector, or fallback model call"
            );
            drop(requests);
            let state = ProjectionStore::open(&rig.core.store)
                .unwrap()
                .read(&rig.session.id)
                .unwrap();
            assert_eq!(state.attempts.len(), 1);
            assert_eq!(state.attempts[0].model, "fixture-summary/summary-model");
            assert_eq!(state.attempts[0].actual_tokens, Some(6));
            assert_eq!(
                state.history.len(),
                usize::from(matches!(reply, PruneReply::Exclude))
            );
            let after = rig
                .core
                .store
                .context_source_messages(&rig.session.id)
                .unwrap();
            assert_eq!(
                digest(&&after[..originals.len()]).unwrap(),
                digest(&originals).unwrap()
            );
            assert_eq!(
                rig.core.store.usage_total_checked(&rig.session.id).unwrap(),
                (16, 8, 4)
            );
            let events = rig.events();
            let checked: Vec<_> = events
                .iter()
                .filter(|event| event.kind == "context.prune.checked")
                .collect();
            assert_eq!(checked.len(), 1);
            assert_eq!(checked[0].payload["trigger"], trigger);
            assert_eq!(checked[0].payload["candidateCount"], 1);
            assert!(!serde_json::to_string(checked[0])
                .unwrap()
                .contains(&duplicate));
            assert!(!events.iter().any(|event| event.kind == "context.compact"));
        }
    }
}

#[tokio::test]
#[cfg_attr(not(unix), ignore = "requires Unix durable source storage")]
async fn ordinary_history_without_candidates_or_without_fixed_summary_never_calls_governance() {
    for fixed_summary in [false, true] {
        let mut rig = Rig::new(
            false,
            Reply::Valid,
            if fixed_summary {
                AssignmentMode::Fixed
            } else {
                AssignmentMode::Auto
            },
        );
        let mut config = (*rig.core.config()).clone();
        config.experiments.context_pruning = true;
        config.compaction.trigger_ratio = 0.0;
        rig.core.apply_config(config).unwrap();
        disable_optional_sources(&rig.core, &rig.session.id);
        for index in 0..45 {
            let body = if !fixed_summary && (index == 0 || index == 44) {
                "identical old observation ".repeat(40)
            } else {
                format!("unique original observation {index}")
            };
            rig.core
                .store
                .add_message(
                    &rig.session.id,
                    MessageRole::Orchestrator,
                    None,
                    vec![Statement::report(body)],
                )
                .unwrap();
        }
        let script = Arc::new(PruningScript {
            requests: Mutex::new(Vec::new()),
            reply: PruneReply::Exclude,
        });
        rig.orchestrator = scripted_host(&rig.core, script.clone());
        for index in 0..3 {
            rig.orchestrator
                .handle_user_message_scoped(
                    &rig.session.id,
                    &format!("Inspect the retained fixture {index}."),
                    ToolScope::Chat,
                    None,
                )
                .await
                .unwrap();
        }
        let requests = script.requests.lock();
        assert_eq!(requests.len(), 3);
        assert!(requests
            .iter()
            .all(|request| request.model == "business-model"));
        let state = ProjectionStore::open(&rig.core.store)
            .unwrap()
            .read(&rig.session.id)
            .unwrap();
        assert!(state.history.is_empty());
        assert!(state.attempts.is_empty());
        assert_eq!(
            rig.core.store.usage_total_checked(&rig.session.id).unwrap(),
            (12, 6, 3)
        );
        let expected = if fixed_summary {
            "no_eligible_fragment"
        } else {
            "summary_not_fixed"
        };
        let events = rig.events();
        assert!(
            events
                .iter()
                .any(|event| event.kind == "context.prune.deferred"
                    && event.payload["reason"] == expected),
            "{events:?}"
        );
    }
}

#[tokio::test]
#[cfg_attr(not(unix), ignore = "requires Unix durable governance publication")]
async fn ordinary_failed_and_no_progress_governance_preserves_sources_and_never_retries_the_same_candidates(
) {
    for reply in [
        PruneReply::Keep,
        PruneReply::MissingUsage,
        PruneReply::Timeout,
        PruneReply::ForeignProposal,
    ] {
        let mut rig = Rig::new(false, Reply::Valid, AssignmentMode::Fixed);
        let mut config = (*rig.core.config()).clone();
        config.experiments.context_pruning = true;
        config.compaction.trigger_ratio = 0.0;
        config.experiments.context_pruning_limits.max_calls = 1;
        config.experiments.context_pruning_limits.max_output_tokens = 64;
        if matches!(reply, PruneReply::Timeout) {
            config.experiments.context_pruning_limits.timeout_ms = 500;
        }
        rig.core.apply_config(config).unwrap();
        disable_optional_sources(&rig.core, &rig.session.id);
        let constraint = "Never publish. PRIVATE_FAILED_GOVERNANCE_REQUIREMENT";
        rig.input(constraint);
        let duplicate = "bounded retained duplicate ".repeat(40);
        for index in 0..45 {
            rig.core
                .store
                .add_message(
                    &rig.session.id,
                    MessageRole::Orchestrator,
                    None,
                    vec![Statement::report(if index == 0 || index == 44 {
                        duplicate.clone()
                    } else {
                        format!("unique retained observation {index}")
                    })],
                )
                .unwrap();
        }
        let originals = rig
            .core
            .store
            .context_source_messages(&rig.session.id)
            .unwrap();
        let duplicate_wire =
            crate::context_pruning::Catalog::history(&rig.session.id, &originals, None)
                .unwrap()
                .fragments[1]
                .messages[0]
                .content
                .clone();
        assert!(duplicate_wire.ends_with(&duplicate));
        let script = Arc::new(PruningScript {
            requests: Mutex::new(Vec::new()),
            reply,
        });
        rig.orchestrator = scripted_host(&rig.core, script.clone());
        for round in 0..2 {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                rig.orchestrator.handle_user_message_scoped(
                    &rig.session.id,
                    &format!("Inspect the retained fixture in bounded round {round}."),
                    ToolScope::Chat,
                    None,
                ),
            )
            .await
            .unwrap()
            .unwrap();
        }
        let requests = script.requests.lock();
        let governance: Vec<_> = requests
            .iter()
            .filter(|request| request.model == "summary-model")
            .collect();
        assert_eq!(
            governance.len(),
            1,
            "unchanged failed/keep candidates cannot be retried"
        );
        assert_eq!(governance[0].max_tokens, Some(64));
        assert!(governance[0].tools.is_empty());
        assert!(governance[0]
            .messages
            .iter()
            .all(|message| !message.content.contains(constraint)));
        let business: Vec<_> = requests
            .iter()
            .filter(|request| request.model == "business-model")
            .collect();
        assert_eq!(business.len(), 2);
        assert_eq!(
            requests.len(),
            3,
            "no selector, fallback, or full-history summary"
        );
        for request in business {
            assert_eq!(
                request
                    .messages
                    .iter()
                    .filter(|message| message.content == duplicate_wire)
                    .count(),
                2
            );
            assert!(request
                .messages
                .iter()
                .any(|message| message.content.contains(constraint)));
            assert!(
                crate::runtime::context::request_chars(&request.messages, &request.tools).unwrap()
                    <= rig.orchestrator.pruning_budget(&rig.chain).unwrap()
            );
        }
        drop(requests);
        let state = ProjectionStore::open(&rig.core.store)
            .unwrap()
            .read(&rig.session.id)
            .unwrap();
        if matches!(reply, PruneReply::Keep) {
            assert_eq!(state.history.len(), 1);
            assert_eq!(state.history[0].before_chars, state.history[0].after_chars);
            assert_eq!(state.history[0].changes.len(), 1);
            assert!(matches!(
                state.history[0].changes[0]
                    .after
                    .decision
                    .as_ref()
                    .unwrap()
                    .action,
                crate::context_pruning::ProjectionAction::Keep
            ));
        } else {
            assert!(state.history.is_empty());
        }
        assert_eq!(state.attempts.len(), 1);
        let unknown = matches!(reply, PruneReply::MissingUsage | PruneReply::Timeout);
        assert_eq!(
            state.attempts[0].actual_tokens,
            if unknown { None } else { Some(6) }
        );
        assert_eq!(
            rig.core.store.usage_total_checked(&rig.session.id).unwrap(),
            if unknown { (8, 4, 2) } else { (12, 6, 3) }
        );
        let after = rig
            .core
            .store
            .context_source_messages(&rig.session.id)
            .unwrap();
        assert_eq!(
            digest(&&after[..originals.len()]).unwrap(),
            digest(&originals).unwrap()
        );
        let events = rig.events();
        assert!(!events.iter().any(|event| event.kind == "context.compact"));
        assert_eq!(
            events
                .iter()
                .filter(|event| event.kind == "context.prune.checked")
                .count(),
            1
        );
        assert!(events
            .iter()
            .filter(|event| event.kind.starts_with("context.prune."))
            .all(|event| !event.payload.to_string().contains(constraint)));
    }
}
