//! These checks exercise the real proposal filter and event contract before
//! any filesystem publication. Durable publication is exercised separately.
use super::*;
use crate::provider::ChatMessage;

fn catalog() -> Catalog {
    let long = "private-body".repeat(128);
    let mut messages = vec![
        ChatMessage::assistant(&long),
        ChatMessage::assistant(&long),
        ChatMessage::assistant(&long),
    ];
    messages.extend((0..20).map(|n| ChatMessage::assistant(format!("separate {n}"))));
    messages.push(ChatMessage::assistant(long));
    Catalog::wire("projection-test", "private-execution", &messages).unwrap()
}

fn apply(catalog: &Catalog, state: &mut ProjectionState, index: usize, action: ProjectionAction) {
    let info = &catalog.fragments[index].info;
    let proposal = Proposal {
        fragment_id: info.fragment_id.clone(),
        source_version: info.source_version.clone(),
        reason: "private-model-reason".into(),
        action,
    };
    let attempt = Attempt {
        id: format!("claim-{index}"),
        root_execution: "root".into(),
        candidate_digest: digest(&proposal).unwrap(),
        model: "fixed/model".into(),
        started_at_ms: 1,
        reserved_tokens: 100,
        actual_tokens: Some(20),
        status: "returned".into(),
    };
    state.attempts.push(attempt);
    ProjectionStore::next_revision(state).unwrap();
    ProjectionStore::proposals(state, catalog, &[proposal], "automatic").unwrap();
    ProjectionStore::next_revision(state).unwrap();
}

#[test]
fn reports_only_the_newly_shortened_batch_and_never_quotes_a_proposal() {
    let catalog = catalog();
    let mut state = ProjectionState::empty(&catalog.session);
    apply(&catalog, &mut state, 0, ProjectionAction::Exclude);
    let initial = catalog.project(&state).unwrap();
    let event = initial.checked_event(&state, 1, "claim-0", true, true);
    assert_eq!(event["affected"][0]["action"], "exclude");
    assert_eq!(event["beforeChars"], initial.before_chars);
    assert_eq!(event["afterChars"], initial.after_chars);
    apply(
        &catalog,
        &mut state,
        1,
        ProjectionAction::Summarize {
            summary: "private-summary".into(),
        },
    );
    let current = catalog.project(&state).unwrap();
    assert_eq!(current.applied, 2);
    let event = current.checked_event(&state, 3, "claim-1", true, true);
    assert_eq!(event["result"], "projected");
    assert_eq!(event["applied"], 1);
    assert_eq!(event["affected"][0]["action"], "summarize");
    assert_eq!(
        event["affected"][0]["fragmentId"],
        catalog.fragments[1].info.fragment_id
    );
    assert_eq!(
        event["affected"][0]["sourceVersion"],
        catalog.fragments[1].info.source_version
    );
    assert_eq!(event["beforeChars"], initial.after_chars);
    assert_eq!(event["afterChars"], current.after_chars);
    assert!(!event.to_string().contains("private-"));
    assert!(current.changes(&state, 1).is_empty());
    apply(&catalog, &mut state, 2, ProjectionAction::Keep);
    let unchanged = catalog
        .project(&state)
        .unwrap()
        .checked_event(&state, 5, "claim-2", true, true);
    assert_eq!(unchanged["result"], "unchanged");
    assert_eq!(unchanged["reason"], "kept_or_no_savings");
    assert_eq!(unchanged["applied"], 0);
    assert_eq!(unchanged["beforeChars"], unchanged["afterChars"]);
    assert_eq!(unchanged["affected"], serde_json::json!([]));
}

#[test]
fn manual_changes_stale_claims_and_unconfirmed_usage_cannot_be_auto_success() {
    let catalog = catalog();
    let mut state = ProjectionState::empty(&catalog.session);
    apply(&catalog, &mut state, 0, ProjectionAction::Exclude);
    let projection = catalog.project(&state).unwrap();
    for reason in [
        "source_or_owner_changed",
        "usage_unconfirmed",
        "revision_changed",
        "no_valid_proposals",
        "rejected_proposals",
    ] {
        let mut state = state.clone();
        match reason {
            "usage_unconfirmed" => state.attempts[0].actual_tokens = None,
            "revision_changed" => state.attempts[0].status = "stale".into(),
            "rejected_proposals" => state.history[0].origin = "model_candidate".into(),
            _ => (),
        }
        let event = projection.checked_event(
            &state,
            1,
            "claim-0",
            reason != "source_or_owner_changed",
            reason != "no_valid_proposals",
        );
        assert_eq!(event["reason"], reason);
        assert_eq!(event["applied"], 0);
        assert_eq!(event["beforeTokens"], event["afterTokens"]);
        assert!(event["batchId"].is_null());
    }
    state.history[0].origin = "pin".into();
    assert!(projection.changes(&state, 1).is_empty());
    state.history[0].origin = "automatic".into();
    state.revision += 1;
    assert!(projection.changes(&state, 1).is_empty());
}

#[test]
fn wire_savings_cannot_reset_the_cycle_for_unchanged_or_longer_history() {
    let mut catalog = catalog();
    let source = &mut catalog.fragments[0].info;
    source.source_ref = "persistent-message".into();
    source.fragment_id = format!("h-{}", digest(&source.source_ref).unwrap());
    let mut state = ProjectionState::empty(&catalog.session);
    apply(&catalog, &mut state, 0, ProjectionAction::Exclude);
    let first = catalog.shortened_history(&state).unwrap();
    assert_eq!(
        first.get("persistent-message"),
        Some(&catalog.fragments[0].info.source_version.as_str())
    );
    let proposal = |index: usize, action| Proposal {
        fragment_id: catalog.fragments[index].info.fragment_id.clone(),
        source_version: catalog.fragments[index].info.source_version.clone(),
        action,
        reason: "local".into(),
    };
    for action in [
        ProjectionAction::Exclude,
        ProjectionAction::Summarize {
            summary: "longer".into(),
        },
    ] {
        let mut candidate = state.clone();
        ProjectionStore::proposals(
            &mut candidate,
            &catalog,
            &[proposal(0, action), proposal(1, ProjectionAction::Exclude)],
            "model_candidate",
        )
        .unwrap();
        ProjectionStore::next_revision(&mut candidate).unwrap();
        assert!(
            catalog.project(&candidate).unwrap().after_chars
                < catalog.project(&state).unwrap().after_chars
        );
        assert!(catalog.shortened_history(&candidate).unwrap().is_empty());
    }
}
