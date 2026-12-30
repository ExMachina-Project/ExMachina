use super::*;
use crate::context_pruning::model::{Decision, ProjectionAction, ProjectionState, Proposal};
use crate::provider::ChatMessage as Wire;
use serde_json::json;
use std::{path::PathBuf, sync::Arc};

mod instructions;
mod tools;

struct Fixture {
    root: PathBuf,
    store: Arc<Store>,
    session: crate::types::Session,
}

impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("exm-protection-fixture-{}", crate::types::new_id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        let project = root.join("project").canonicalize().unwrap();
        let store = Arc::new(Store::open(root.join("store")).unwrap());
        let session = store
            .create_session_in(
                "isolated protection fixture",
                "fixture",
                Some(project.to_string_lossy().into_owned()),
            )
            .unwrap();
        Self {
            root,
            store,
            session,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

const OLD_OBSERVATION: usize = 2;

fn catalog(reference: &str) -> Catalog {
    let observation = format!(
        "Local observation {reference}. {}",
        "Retained text. ".repeat(300)
    );
    let mut messages = vec![
        Wire::system("Keep the active constraints."),
        Wire::user("Preserve my current request."),
        Wire::assistant(observation.clone()),
    ];
    messages.extend((0..20).map(|index| Wire::assistant(format!("Distinct text {index}"))));
    messages.push(Wire::assistant(observation));
    Catalog::wire("protected-session", "protected-execution", &messages).unwrap()
}

fn suggestion(catalog: &Catalog, index: usize, action: ProjectionAction) -> Proposal {
    let source = &catalog.fragments[index].info;
    Proposal {
        fragment_id: source.fragment_id.clone(),
        source_version: source.source_version.clone(),
        reason: "The exact replacement remains present.".into(),
        action,
    }
}

fn assert_protected(catalog: &Catalog, state: &ProjectionState, index: usize) {
    for action in [
        ProjectionAction::Exclude,
        ProjectionAction::Summarize {
            summary: "A retained duplicate.".into(),
        },
    ] {
        let error = catalog
            .validate_proposals(state, &[suggestion(catalog, index, action)])
            .unwrap_err();
        assert!(error.to_string().contains("受保护片段"), "{error:#}");
    }
    let mut stale_decision = state.clone();
    let source = &catalog.fragments[index].info;
    stale_decision.decisions.insert(
        source.fragment_id.clone(),
        Decision {
            source_version: source.source_version.clone(),
            reason: "An older automatic result.".into(),
            action: ProjectionAction::Exclude,
        },
    );
    let projected = catalog.project(&stale_decision).unwrap();
    assert_eq!(projected.applied, 0);
    let original: Vec<_> = catalog
        .fragments
        .iter()
        .flat_map(|fragment| fragment.messages.iter())
        .collect();
    assert_eq!(
        serde_json::to_value(&projected.messages).unwrap(),
        serde_json::to_value(original).unwrap()
    );
}

#[test]
fn current_input_framing_and_unconfirmed_expiry_cannot_be_excluded_or_summarized() {
    let catalog = catalog("r-original");
    let state = ProjectionState::empty(&catalog.session);
    assert!(catalog.fragments[OLD_OBSERVATION]
        .info
        .protection
        .is_empty());
    catalog
        .validate_proposals(
            &state,
            &[suggestion(
                &catalog,
                OLD_OBSERVATION,
                ProjectionAction::Exclude,
            )],
        )
        .unwrap();
    for (index, fragment) in catalog.fragments.iter().enumerate() {
        if index != OLD_OBSERVATION {
            assert!(!fragment.info.protection.is_empty());
            assert_protected(&catalog, &state, index);
        }
    }
}

#[test]
fn host_task_approval_job_and_evidence_references_protect_even_a_duplicate() {
    for reason in [
        "unresolved_task",
        "pending_peer_acceptance",
        "pending_approval",
        "background_or_unknown_effect",
        "pending_child_acceptance",
        "required_evidence",
        "instruction_memory",
    ] {
        let mut catalog = catalog("r-original");
        let snapshot = ProtectionSnapshot {
            references: BTreeMap::from([("r-original".into(), reason.into())]),
            ..Default::default()
        };
        snapshot.apply(&mut catalog).unwrap();
        let source = &catalog.fragments[OLD_OBSERVATION].info;
        assert!(source.protection.iter().any(|value| value == reason));
        assert_eq!(source.task_refs, ["r-original"]);
        assert_eq!(
            source.protection_version.as_deref(),
            Some(digest(&snapshot).unwrap().as_str())
        );
        let state = ProjectionState::empty(&catalog.session);
        assert!(catalog.candidates(&state, 32, 100_000).is_empty());
        assert_protected(&catalog, &state, OLD_OBSERVATION);
    }
}

#[test]
fn unknown_host_state_and_stale_metadata_cannot_release_protection() {
    let mut catalog = catalog("r-original");
    ProtectionSnapshot {
        unconfirmed: true,
        ..Default::default()
    }
    .apply(&mut catalog)
    .unwrap();
    let state = ProjectionState::empty(&catalog.session);
    for (index, fragment) in catalog.fragments.iter().enumerate() {
        assert!(fragment
            .info
            .protection
            .contains(&"host_protection_unconfirmed".into()));
        assert_protected(&catalog, &state, index);
    }
    let mut metadata = self::catalog("r-original");
    metadata.fragments[OLD_OBSERVATION].messages.clear();
    ProtectionSnapshot::default().apply(&mut metadata).unwrap();
    assert!(metadata.fragments[OLD_OBSERVATION]
        .info
        .protection
        .contains(&"host_protection_unconfirmed".into()));
    assert!(metadata.candidates(&state, 32, 100_000).is_empty());
}

#[test]
fn a_stable_source_reference_is_protected_without_quoting_its_id_in_the_body() {
    let mut catalog = catalog("r-original");
    let id = catalog.fragments[OLD_OBSERVATION].info.source_ref.clone();
    assert!(catalog.fragments[OLD_OBSERVATION]
        .messages
        .iter()
        .all(|message| !message.content.contains(&id)));
    let snapshot = ProtectionSnapshot {
        references: BTreeMap::from([(id.clone(), "unresolved_task".into())]),
        ..Default::default()
    };
    snapshot.apply(&mut catalog).unwrap();
    assert_eq!(catalog.fragments[OLD_OBSERVATION].info.task_refs, [id]);
    assert_protected(
        &catalog,
        &ProjectionState::empty(&catalog.session),
        OLD_OBSERVATION,
    );
}

#[test]
fn manual_pin_and_restore_override_a_late_automatic_decision() {
    let catalog = catalog("r-original");
    let id = &catalog.fragments[OLD_OBSERVATION].info.fragment_id;
    for pin in [true, false] {
        let mut state = ProjectionState::empty(&catalog.session);
        if pin {
            state.pins.insert(id.clone());
        } else {
            state.restored.insert(id.clone());
        }
        assert!(catalog.candidates(&state, 32, 100_000).is_empty());
        assert_protected(&catalog, &state, OLD_OBSERVATION);
    }
}

#[test]
fn nested_evidence_references_are_collected_without_promoting_quoted_text() {
    let mut references = BTreeMap::new();
    collect_references(
        &json!({
            "id":"r-root",
            "items":[{"callId":"r-call"},{"task_id":"r-task"},
                {"nested":{"artifactId":"r-artifact","job_id":"r-job"}}],
            "empty":{"id":""},
            "text":"{\"id\":\"quoted-value\"}"
        }),
        &mut references,
    );
    assert_eq!(
        references,
        ["r-root", "r-call", "r-task", "r-artifact", "r-job"]
            .into_iter()
            .map(|id| (id.into(), "required_evidence".into()))
            .collect()
    );
}
