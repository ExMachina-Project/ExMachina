//! Captures the final provider payload around a manual restore.
use super::*;
use crate::context_pruning::{digest, Catalog, ProjectionAction, ProjectionStore, Proposal};

#[tokio::test]
#[cfg_attr(
    not(unix),
    ignore = "requires Unix durable projection and source storage"
)]
async fn manual_restore_keeps_originals_and_blocks_the_next_over_budget_request_after_reopen() {
    let rig = Rig::new_with_model_window(false, Reply::Valid, AssignmentMode::Fixed, None, 4096);
    let session = &rig.session.id;
    let repeated = "bounded identical observation ".repeat(200);
    for index in 0..=crate::compaction::COMPACT_KEEP {
        let body = if index == 0 || index == crate::compaction::COMPACT_KEEP {
            repeated.clone()
        } else {
            format!("distinct original {index}")
        };
        rig.core
            .store
            .add_message(
                session,
                MessageRole::Orchestrator,
                None,
                vec![Statement::report(body)],
            )
            .unwrap();
    }
    rig.core
        .store
        .add_message(
            session,
            MessageRole::User,
            None,
            vec![Statement::new(
                SpeechTag::要求,
                "Inspect the retained local observations. Never publish.",
            )],
        )
        .unwrap();
    let rows = rig.core.store.context_source_messages(session).unwrap();
    let catalog = Catalog::history(session, &rows, None).unwrap();
    let source = &catalog.fragments[0].info;
    let repeated_wire = &catalog.fragments[0].messages[0].content;
    let messages: Vec<_> = catalog
        .fragments
        .iter()
        .flat_map(|fragment| fragment.messages.clone())
        .collect();
    let projection = ProjectionStore::open(&rig.core.store).unwrap();
    let excluded = projection
        .apply(
            &catalog,
            0,
            &[Proposal {
                fragment_id: source.fragment_id.clone(),
                source_version: source.source_version.clone(),
                reason: "identical replacement retained".into(),
                action: ProjectionAction::Exclude,
            }],
            "automatic",
        )
        .unwrap();
    let mut config = (*rig.core.config()).clone();
    config.experiments.context_pruning = true;
    let mut restored_revision = None;
    for reopen in 0..2 {
        let reopened = Core::with_config(config.clone()).unwrap();
        let mut host = crate::build_orchestrator(
            &config,
            &reopened.store,
            &reopened.registry,
            &reopened.events,
            &reopened.memory,
            &reopened.knowledge,
            None,
            None,
            None,
        )
        .unwrap();
        host.model_pool = rig.orchestrator.model_pool.clone();
        host.unit_runtime = Arc::new(
            AgentRuntime::new(
                reopened.registry.clone(),
                rig.capture.clone(),
                host.tools.clone(),
                "business-model",
            )
            .with_experiments(config.experiments.clone()),
        );
        let host = Arc::new(host);
        host.tools.set_model_router(Arc::downgrade(&host));
        let limit = host.pruning_budget(&rig.chain).unwrap();
        assert!(crate::runtime::context::request_chars(&messages, &[]).unwrap() > limit);
        let before = rig.capture.requests.lock().len();
        if reopen == 0 {
            host.unit_runtime
                .call_llm(
                    session,
                    &messages,
                    &Some(rig.agent.clone()),
                    &rig.chain,
                    &[],
                    None,
                    &mut |_| {},
                )
                .await
                .unwrap();
            {
                let requests = rig.capture.requests.lock();
                assert_eq!(requests.len(), before + 1);
                let sent = requests.last().unwrap();
                assert_eq!(sent.model, "business-model");
                assert!(
                    crate::runtime::context::request_chars(&sent.messages, &sent.tools).unwrap()
                        <= limit
                );
                assert_eq!(
                    sent.messages
                        .iter()
                        .filter(|message| message.content == *repeated_wire)
                        .count(),
                    1
                );
                assert!(sent
                    .messages
                    .last()
                    .unwrap()
                    .content
                    .contains("Never publish."));
            }
            let context = reopened
                .local_instruction_context(session, CommandEntry::Cli)
                .unwrap();
            let result = reopened
                .dispatch_context_pruning(
                    &context,
                    "context.prune.control",
                    json!({
                        "expectedRevision":excluded.revision,
                        "command":{"action":"restore","fragmentId":source.fragment_id},
                    }),
                )
                .await;
            assert!(result.ok, "{result:?}");
            restored_revision = result.data["revision"].as_u64();
            assert_eq!(restored_revision, Some(excluded.revision + 1));
        }
        let before_blocked = rig.capture.requests.lock().len();
        let error = host
            .unit_runtime
            .call_llm(
                session,
                &messages,
                &Some(rig.agent.clone()),
                &rig.chain,
                &[],
                None,
                &mut |_| {},
            )
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("受保护/无法确认过期的上下文仍超预算"),
            "{error:#}"
        );
        assert_eq!(
            rig.capture.requests.lock().len(),
            before_blocked,
            "over-budget restore must send neither a business request nor a governance request"
        );
        let state = ProjectionStore::open(&reopened.store)
            .unwrap()
            .read(session)
            .unwrap();
        assert_eq!(Some(state.revision), restored_revision);
        assert!(state.restored.contains(&source.fragment_id));
        assert!(state.attempts.is_empty());
        assert!(state.history.iter().any(|batch| batch.origin == "user"
            && batch
                .changes
                .iter()
                .any(|change| change.fragment_id == source.fragment_id && change.after.restored)));
        assert_eq!(
            digest(&reopened.store.context_source_messages(session).unwrap()).unwrap(),
            digest(&rows).unwrap()
        );
        assert_eq!(
            reopened.store.usage_total_checked(session).unwrap(),
            (4, 2, 1)
        );
        assert_eq!(before, usize::from(reopen != 0));
    }
    let requests = rig.capture.requests.lock();
    assert_eq!(requests.len(), 1);
}
