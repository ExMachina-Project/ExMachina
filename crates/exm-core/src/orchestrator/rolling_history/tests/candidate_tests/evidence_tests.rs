use super::*;

#[tokio::test]
async fn oversized_status_evidence_blocks_every_business_route_before_sending() {
    for route in [Route::Single, Route::Directed, Route::Planning] {
        for marker in ["exit_code=23", "unconfirmed write", "call_id=required-call"] {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let rig = Rig::with_pool(
                Reply::Metered,
                0,
                false,
                Some(entry(10_000, 0.95)),
                0,
                |pool, script| {
                    pool.insert(
                        "fixture",
                        Arc::new(Capture {
                            action: Action::Answer,
                            script: script.clone(),
                            seen: seen.clone(),
                        }),
                        "fixed",
                    );
                },
            );
            let original = rig
                .orchestrator
                .store
                .add_message(
                    &rig.script.session,
                    MessageRole::Orchestrator,
                    None,
                    vec![Statement::report(format!(
                        "{marker} {} original-status-END",
                        "retained ".repeat(10_000)
                    ))],
                )
                .unwrap();
            let error = rig.run(route).await.unwrap_err();
            assert!(
                error.is::<crate::orchestrator::request_context::BudgetBlocked>(),
                "{marker}: {error:#}"
            );
            assert!(seen.lock().is_empty(), "{marker}");
            assert!(rig.script.business.lock().is_empty());
            assert!(rig.script.summaries.lock().is_empty());
            assert_eq!(
                rig.orchestrator
                    .store
                    .context_source_messages(&rig.script.session)
                    .unwrap()
                    .iter()
                    .find(|row| row.id == original.id)
                    .unwrap()
                    .statements[0]
                    .text,
                original.statements[0].text
            );
            let events = rig
                .orchestrator
                .store
                .list_events(&rig.script.session)
                .unwrap();
            let trims = trim_events(&events, &rig.script.session).collect::<Vec<_>>();
            assert_eq!(trims.len(), 1);
            assert_eq!(trims[0]["trigger"], "budget-guard");
            assert_eq!(trims[0]["result"], "blocked");
            assert_eq!(trims[0]["model"], "fixed");
            assert!(!events
                .iter()
                .any(|event| event["type"] == "context.compact"));
        }
    }
}
