use super::*;
use crate::context_pruning::{
    digest as projection_digest, now_ms, request::source_version, Catalog, ProjectionAction,
    ProjectionPublication, ProjectionStore, Proposal, ProtectionSnapshot, UserControl,
};

async fn prepared() -> (Rig, Catalog, ProjectionStore, Proposal) {
    let rig = Rig::new();
    let id = &rig.session.id;
    rig.initialize();
    for _ in 0..8 {
        answer(&rig.store, id).await;
    }
    let rows = rig.store.context_source_messages(id).unwrap();
    let mut catalog = Catalog::history(id, &rows, None).unwrap();
    ProtectionSnapshot::read(&rig.store, id)
        .apply(&mut catalog)
        .unwrap();
    let service = ProjectionStore::open(&rig.store).unwrap();
    let state = service.read(id).unwrap();
    let fragment = &catalog.candidates(&state, 8, 8192)[0].info;
    let proposal = Proposal {
        fragment_id: fragment.fragment_id.clone(),
        source_version: fragment.source_version.clone(),
        action: ProjectionAction::Exclude,
        reason: "duplicate fixture".into(),
    };
    (rig, catalog, service, proposal)
}

#[tokio::test]
async fn only_a_confirmed_new_history_change_advances_the_cycle_and_keeps_the_wire_source() {
    for case in [
        "automatic",
        "candidate",
        "keep",
        "unconfirmed",
        "manual_won",
        "stale_source",
    ] {
        let (rig, catalog, service, mut proposal) = prepared().await;
        let session = &rig.session.id;
        let before = rig.progress();
        let (original, rows, target) = rig.store.summary_input(session).unwrap();
        let token = source_version(&rig.store, session).unwrap();
        let publication = ProjectionPublication {
            store: &rig.store,
            target: &target,
            current: &|| Ok(()),
        };
        if case == "keep" {
            proposal.action = ProjectionAction::Keep;
        }
        let proposals = [proposal];
        let result = if case == "candidate" {
            service.apply_candidate(&catalog, 0, &proposals, Some(publication), &|| Ok(()))
        } else {
            let claim = service
                .claim(
                    session,
                    0,
                    "root",
                    &catalog.version().unwrap(),
                    "fixture/model",
                    600,
                    &Default::default(),
                    session,
                    1000,
                    0,
                    now_ms(),
                )
                .unwrap()
                .unwrap();
            if case == "manual_won" {
                service
                    .control(
                        &catalog,
                        claim.revision,
                        &UserControl::Pin {
                            fragment_id: proposals[0].fragment_id.clone(),
                        },
                    )
                    .unwrap();
            }
            if case == "stale_source" {
                rig.store
                    .add_message(
                        session,
                        MessageRole::User,
                        None,
                        vec![Statement::report("later")],
                    )
                    .unwrap();
            }
            if case != "unconfirmed" {
                rig.store
                    .add_governance_usage(session, &claim.id, 10, 20, "fixture/model")
                    .unwrap();
            }
            service.finish_checked(
                &catalog,
                &claim,
                Some(&proposals),
                Some(30),
                true,
                Some(publication),
            )
        };
        if case == "stale_source" {
            assert!(result.is_err());
            assert_eq!(rig.progress(), before);
            assert!(service.read(session).unwrap().decisions.is_empty());
            continue;
        }
        let state = result.unwrap();
        let changed = matches!(case, "automatic" | "candidate");
        assert_eq!(
            catalog.project(&state).unwrap().applied,
            usize::from(changed)
        );
        assert_eq!(source_version(&rig.store, session).unwrap(), token);
        let reopened = Store::open(&rig.root).unwrap();
        let progress = reopened.compaction_cycle_progress(session).unwrap();
        assert_eq!(progress.completed_turns(), if changed { 0 } else { 8 });
        assert_eq!(progress.revision(), before.revision() + u64::from(changed));
        assert_eq!(
            projection_digest(&rows).unwrap(),
            projection_digest(&reopened.context_source_messages(session).unwrap()).unwrap()
        );
        assert_eq!(
            reopened
                .get_session(session)
                .unwrap()
                .unwrap()
                .rolling_summary,
            original.rolling_summary
        );
        if changed {
            assert_eq!(progress.source(), CycleBaselineSource::Governance);
            assert!(service
                .apply_candidate(
                    &catalog,
                    state.revision,
                    &proposals,
                    Some(ProjectionPublication {
                        store: &reopened,
                        target: &target,
                        current: &|| Ok(())
                    }),
                    &|| Ok(())
                )
                .is_err());
            answer(&reopened, session).await;
            assert_eq!(
                reopened
                    .compaction_cycle_progress(session)
                    .unwrap()
                    .completed_turns(),
                1
            );
            rig.restore(8);
            assert_eq!(rig.progress().completed_turns(), 8);
            assert_eq!(
                catalog
                    .project(&service.read(session).unwrap())
                    .unwrap()
                    .applied,
                0
            );
        } else {
            assert_eq!(progress, before);
        }
    }
}

#[tokio::test]
async fn interrupted_projection_publication_blocks_cycle_and_projection_after_reopen() {
    let (rig, catalog, service, proposal) = prepared().await;
    let id = &rig.session.id;
    let (_, _, target) = rig.store.summary_input(id).unwrap();
    let source = &catalog
        .fragments
        .iter()
        .find(|f| f.info.fragment_id == proposal.fragment_id)
        .unwrap()
        .info;
    let affected = BTreeMap::from([(source.source_ref.as_str(), source.source_version.as_str())]);
    let error = rig
        .store
        .publish_projection_change(id, &target, &affected, || anyhow::bail!("interrupted"))
        .unwrap_err();
    assert!(error.is::<crate::store::TurnCommitUnconfirmed>());
    let reopened = Store::open(&rig.root).unwrap();
    assert!(reopened.compaction_cycle_progress(id).is_err());
    assert!(service.read(id).is_err());
    assert!(source_version(&reopened, id).is_err());
}
