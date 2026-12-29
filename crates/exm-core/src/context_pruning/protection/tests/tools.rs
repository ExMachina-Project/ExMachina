use super::*;
use crate::{
    execution_actions::{ActionEffect, ActionGuard},
    provider::ToolCall,
};

fn batch(prefix: &str, body: &str) -> Vec<Wire> {
    let mut assistant = Wire::assistant("Inspect the retained local sources.");
    assistant.tool_calls = vec![
        ToolCall {
            id: format!("{prefix}-read"),
            name: "read".into(),
            arguments: json!({"path":"fixture.txt","offset":12,"limit":500}),
        },
        ToolCall {
            id: format!("{prefix}-grep"),
            name: "grep".into(),
            arguments: json!({"path":"fixture.txt","pattern":"retained"}),
        },
    ];
    // Results may arrive in a different order from the original calls.
    let results: Vec<_> = assistant
        .tool_calls
        .iter()
        .rev()
        .map(|call| {
            let mut result = Wire::tool_result(
                &call.id,
                format!(
                    "【报告】工具 {} 执行结果：\n{body}\n〔回执 {}〕",
                    call.name, call.id
                ),
            );
            result.name = Some(call.name.clone());
            result
        })
        .collect();
    let mut messages = vec![assistant];
    messages.extend(results);
    messages
}

fn messages(body: &str) -> Vec<Wire> {
    let mut messages = vec![Wire::user("Preserve the current request.")];
    messages.extend(batch("old", body));
    messages.extend((0..20).map(|index| Wire::assistant(format!("Retained separator {index}"))));
    messages.extend(batch("new", body));
    messages
}

fn receipt(fixture: &Fixture, id: &str, name: &str, effect: ActionEffect, ok: Option<bool>) {
    let mut action =
        ActionGuard::begin(fixture.store.clone(), &fixture.session.id, id, name, effect).unwrap();
    if let Some(ok) = ok {
        action.finish(ok).unwrap();
    }
}

fn confirm_batch(fixture: &Fixture, prefix: &str) {
    for name in ["read", "grep"] {
        receipt(
            fixture,
            &format!("{prefix}-{name}"),
            name,
            ActionEffect::ReadOnly,
            Some(true),
        );
    }
}

fn protected_catalog(fixture: &Fixture, messages: &[Wire]) -> Catalog {
    let snapshot = ProtectionSnapshot::read(&fixture.store, &fixture.session.id);
    assert!(!snapshot.unconfirmed);
    let mut catalog = Catalog::wire(&fixture.session.id, "tool-fixture", messages).unwrap();
    snapshot.apply(&mut catalog).unwrap();
    catalog
}

#[test]
fn multi_call_duplicates_keep_large_results_and_complete_envelopes_in_result_order() {
    let fixture = Fixture::new();
    let messages = messages(&"Retained local source line.\n".repeat(5000));
    let source_hash = digest(&messages).unwrap();
    confirm_batch(&fixture, "old");
    confirm_batch(&fixture, "new");
    let catalog = protected_catalog(&fixture, &messages);
    let source = &catalog.fragments[1].info;
    let empty = ProjectionState::empty(&fixture.session.id);
    let candidates = catalog.candidates(&empty, 32, 1_000_000);
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].info.fragment_id, source.fragment_id);
    for action in [
        ProjectionAction::Exclude,
        ProjectionAction::Summarize {
            summary: "Repeated local observations, with a complete later copy retained.".into(),
        },
    ] {
        catalog
            .validate_proposals(&empty, &[suggestion(&catalog, 1, action.clone())])
            .unwrap();
        let mut state = empty.clone();
        state.decisions.insert(
            source.fragment_id.clone(),
            Decision {
                source_version: source.source_version.clone(),
                reason: "A complete later group remains.".into(),
                action,
            },
        );
        let projected = catalog.project(&state).unwrap();
        assert_eq!(projected.applied, 1);
        assert!(projected.after_chars < projected.before_chars);
        assert_eq!(projected.messages.len(), messages.len());
        for index in [0, 1] {
            assert_eq!(
                serde_json::to_value(&projected.messages[index]).unwrap(),
                serde_json::to_value(&messages[index]).unwrap()
            );
        }
        for index in [2, 3] {
            let original = &messages[index];
            let result = &projected.messages[index];
            let name = original.name.as_deref().unwrap();
            let id = original.tool_call_id.as_deref().unwrap();
            assert!(result
                .content
                .starts_with(&format!("【报告】工具 {name} 执行结果：\n")));
            assert!(result.content.ends_with(&format!("\n〔回执 {id}〕")));
            assert!(result.content.contains(&source.source_version));
            assert!(result
                .content
                .contains(source.superseded_by.as_deref().unwrap()));
            let mut restored = result.clone();
            restored.content = original.content.clone();
            assert_eq!(
                serde_json::to_value(restored).unwrap(),
                serde_json::to_value(original).unwrap()
            );
        }
        assert_eq!(
            serde_json::to_value(&projected.messages[4..]).unwrap(),
            serde_json::to_value(&messages[4..]).unwrap()
        );
        // Rebuilding the projected request must still validate every call/result pair.
        let rebuilt = Catalog::wire(&fixture.session.id, "projected", &projected.messages).unwrap();
        assert_eq!(rebuilt.fragments.len(), catalog.fragments.len());
    }
    assert_eq!(digest(&messages).unwrap(), source_hash);
}

#[test]
fn one_unproven_receipt_protects_the_entire_multi_call_group() {
    for case in [
        "missing",
        "failed",
        "interrupted-read",
        "returned-write",
        "interrupted-write",
        "wrong-tool",
        "duplicate-receipt",
    ] {
        let fixture = Fixture::new();
        let messages = messages(&"Retained local source. ".repeat(300));
        receipt(
            &fixture,
            "old-read",
            "read",
            ActionEffect::ReadOnly,
            Some(true),
        );
        confirm_batch(&fixture, "new");
        match case {
            "missing" => {}
            "failed" => receipt(
                &fixture,
                "old-grep",
                "grep",
                ActionEffect::ReadOnly,
                Some(false),
            ),
            "interrupted-read" => {
                receipt(&fixture, "old-grep", "grep", ActionEffect::ReadOnly, None)
            }
            "returned-write" => receipt(
                &fixture,
                "old-grep",
                "grep",
                ActionEffect::MayWrite,
                Some(true),
            ),
            "interrupted-write" => {
                receipt(&fixture, "old-grep", "grep", ActionEffect::MayWrite, None)
            }
            "wrong-tool" => receipt(
                &fixture,
                "old-grep",
                "read",
                ActionEffect::ReadOnly,
                Some(true),
            ),
            "duplicate-receipt" => {
                for _ in 0..2 {
                    receipt(
                        &fixture,
                        "old-grep",
                        "grep",
                        ActionEffect::ReadOnly,
                        Some(true),
                    );
                }
            }
            _ => unreachable!(),
        }
        let catalog = protected_catalog(&fixture, &messages);
        assert!(
            catalog.fragments[1]
                .info
                .protection
                .contains(&"readonly_receipt_not_proven".into()),
            "{case}"
        );
        let state = ProjectionState::empty(&fixture.session.id);
        assert!(catalog.candidates(&state, 32, 100_000).is_empty(), "{case}");
        assert_protected(&catalog, &state, 1);
    }
}

#[test]
fn tool_status_exit_codes_and_artifact_references_remain_original() {
    for marker in [
        "exit_code=23",
        "exitCode=23",
        "exit code 23",
        "退出码 23",
        "error=unavailable",
        "failure=timeout",
        "unconfirmed write",
        "task_id=task-required",
        "job_id=job-required",
        "call_id=call-required",
        "callId=call-required",
        "call id call-required",
        "task id task-required",
        "job id job-required",
        "test_result=not-run",
        "blocker=missing-input",
        "未验证",
        "未收束",
        "待处理",
        "artifactId=artifact-required",
        "failed",
        "unknown",
        "产物 artifact-required",
    ] {
        let messages = messages(&format!("{marker}\n{}", "Local source line. ".repeat(300)));
        let catalog = Catalog::wire("evidence-session", "evidence-execution", &messages).unwrap();
        let state = ProjectionState::empty(&catalog.session);
        assert!(
            catalog.candidates(&state, 32, 100_000).is_empty(),
            "{marker}"
        );
        assert!(
            catalog.fragments[1]
                .info
                .protection
                .contains(&"evidence_or_resource".into()),
            "{marker}"
        );
        assert_protected(&catalog, &state, 1);
    }
}

#[test]
fn incomplete_mixed_and_reused_multi_call_groups_are_rejected() {
    let original = batch("original", "Complete local source.");
    for case in [
        "missing-result",
        "unknown-result",
        "duplicate-result",
        "duplicate-call",
        "empty-call-id",
        "interrupted-batch",
        "foreign-batch",
        "result-with-calls",
        "wrong-result-name",
        "reused-call-ids",
    ] {
        let mut messages = original.clone();
        match case {
            "missing-result" => {
                messages.pop();
            }
            "unknown-result" => messages[1].tool_call_id = Some("foreign-call".into()),
            "duplicate-result" => messages[2] = messages[1].clone(),
            "duplicate-call" => messages[0].tool_calls[1] = messages[0].tool_calls[0].clone(),
            "empty-call-id" => messages[0].tool_calls[1].id.clear(),
            "interrupted-batch" => messages.insert(2, Wire::user("Current input.")),
            "foreign-batch" => messages[1] = batch("foreign", "Another source.")[1].clone(),
            "result-with-calls" => messages[1].tool_calls = messages[0].tool_calls.clone(),
            "wrong-result-name" => messages[1].name = Some("edit".into()),
            "reused-call-ids" => messages.extend(original.clone()),
            _ => unreachable!(),
        }
        assert!(
            Catalog::wire("session", "execution", &messages).is_err(),
            "{case}"
        );
    }
}
