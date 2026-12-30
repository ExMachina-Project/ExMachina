//! Successful wording cannot promote unsuccessful or unfinished member turns.
use super::*;

async fn record_read(rig: &Rig, call_id: &str, ok: bool) {
    let run = rig.read();
    let member = &run.instances["instance-0"];
    let file = rig.root.join("project/acceptance.txt");
    std::fs::write(&file, "isolated acceptance evidence").unwrap();
    let binding = rig
        .service
        .begin_tool(
            &run.id,
            &member.evidence_session,
            &member.definition_id,
            false,
        )
        .unwrap()
        .unwrap();
    CURRENT_NODE
        .scope(binding, async {
            let mut action = ActionGuard::begin(
                rig.store.clone(),
                &member.evidence_session,
                call_id,
                "read",
                ActionEffect::ReadOnly,
            )
            .unwrap();
            assert_eq!(
                std::fs::read_to_string(&file).unwrap(),
                "isolated acceptance evidence"
            );
            action.finish(ok).unwrap();
        })
        .await;
}

#[tokio::test]
async fn every_noncompleted_member_turn_keeps_successful_receipts_without_accepting_done() {
    for reason in [
        CompletionReason::InProgress,
        CompletionReason::Blocked,
        CompletionReason::AwaitingDecision,
        CompletionReason::Cancelled,
        CompletionReason::TimedOut,
        CompletionReason::Failed,
    ] {
        let rig = Rig::new();
        rig.start("instance-0");
        let task = rig.claim("instance-0");
        record_read(&rig, "checked-source", true).await;
        rig.member(
            "instance-0",
            PeerMemberCommand::Submit {
                task_id: task.clone(),
                expected_task_revision: rig.read().tasks[&task].revision,
                evidence: vec!["checked-source".into()],
                result: "success wording cannot replace completed execution".into(),
            },
        )
        .unwrap();
        assert_eq!(rig.read().tasks[&task].status, PeerTaskStatus::Review);
        let actions =
            serde_json::to_value(rig.store.list_tool_actions(&rig.session.id).unwrap()).unwrap();
        rig.service
            .finish_turn(&rig.run.id, "instance-0", reason)
            .unwrap();
        let after = rig.read();
        assert_eq!(
            after.tasks[&task].status,
            PeerTaskStatus::Blocked,
            "{reason:?}"
        );
        assert_eq!(after.tasks[&task].completion_reason, Some(reason));
        assert_eq!(after.tasks[&task].evidence, vec!["checked-source"]);
        assert!(!after.tasks[&task].user_accepted);
        assert!(rig
            .control(PeerControlCommand::AcceptTask {
                task_id: task.clone(),
                expected_task_revision: after.tasks[&task].revision,
            })
            .is_err());
        assert_eq!(
            serde_json::to_value(rig.store.list_tool_actions(&rig.session.id).unwrap()).unwrap(),
            actions
        );
        let final_run = rig.service.conclude(&rig.run.id, None).unwrap();
        assert_eq!(final_run.status, PeerRunStatus::Blocked);
        assert_eq!(final_run.tasks[&task].completion_reason, Some(reason));
        assert_eq!(
            rig.store.usage_total_checked(&rig.session.id).unwrap(),
            (0, 0, 0)
        );
    }
}

#[tokio::test]
async fn failed_host_receipt_cannot_be_submitted_as_a_successful_result_or_accepted() {
    let rig = Rig::new();
    rig.start("instance-0");
    let task = rig.claim("instance-0");
    record_read(&rig, "failed-check", false).await;
    let before = serde_json::to_value(rig.read()).unwrap();
    assert!(rig
        .member(
            "instance-0",
            PeerMemberCommand::Submit {
                task_id: task.clone(),
                expected_task_revision: rig.read().tasks[&task].revision,
                evidence: vec!["failed-check".into()],
                result: "all acceptance checks passed".into(),
            }
        )
        .is_err());
    assert_eq!(serde_json::to_value(rig.read()).unwrap(), before);
    rig.service
        .finish_turn(&rig.run.id, "instance-0", CompletionReason::Completed)
        .unwrap();
    let after = rig.read();
    assert_eq!(after.tasks[&task].status, PeerTaskStatus::Blocked);
    assert!(rig
        .control(PeerControlCommand::AcceptTask {
            task_id: task.clone(),
            expected_task_revision: after.tasks[&task].revision,
        })
        .is_err());
    assert!(rig
        .store
        .list_tool_actions(&rig.session.id)
        .unwrap()
        .iter()
        .any(|action| action.call_id == "failed-check" && action.result_ok == Some(false)));
    assert_eq!(
        rig.store.usage_total_checked(&rig.session.id).unwrap(),
        (0, 0, 0)
    );
}
