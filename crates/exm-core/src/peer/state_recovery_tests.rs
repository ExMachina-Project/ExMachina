//! Reopen production snapshots in a process with no live coordinator.
use super::*;

const COLD_SNAPSHOT: &str = "EXM_PEER_STATE_COLD_SNAPSHOT";

#[test]
fn cold_reader() {
    let Some(file) = std::env::var_os(COLD_SNAPSHOT) else {
        return;
    };
    let file = PathBuf::from(file);
    let expected: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let store = Arc::new(Store::open(expected["root"].as_str().unwrap()).unwrap());
    let service = PeerStore::open(store.clone()).unwrap();
    let run = service
        .read(
            expected["run"]["sessionId"].as_str().unwrap(),
            expected["run"]["id"].as_str().unwrap(),
        )
        .unwrap();
    assert_eq!(serde_json::to_value(&run).unwrap(), expected["run"]);
    assert_eq!(
        serde_json::to_value(store.list_tool_actions(&run.session_id).unwrap()).unwrap(),
        expected["actions"]
    );
    assert_eq!(
        store.usage_total_checked(&run.session_id).unwrap(),
        (0, 0, 0)
    );
    assert!(service.start_turn(&run.id, "instance-0").is_err());
    assert_eq!(
        serde_json::to_value(service.read(&run.session_id, &run.id).unwrap()).unwrap(),
        expected["run"]
    );
    std::fs::write(
        file.with_extension("checked"),
        serde_json::to_vec(&run).unwrap(),
    )
    .unwrap();
}

fn assert_cold_snapshot(rig: &Rig, task: &str, status: PeerTaskStatus) {
    let run = rig.read();
    assert_eq!(run.tasks[task].status, status);
    let snapshot = json!({"root":rig.store.root(),"run":run,"actions":rig.store.list_tool_actions(&rig.session.id).unwrap()});
    let expected = rig.root.join(format!("peer-state-{}.json", new_id()));
    std::fs::write(&expected, serde_json::to_vec(&snapshot).unwrap()).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "peer::tests::state_recovery_tests::cold_reader",
            "--nocapture",
        ])
        .env(COLD_SNAPSHOT, &expected)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "cold read of {status:?} failed: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(
            &std::fs::read(expected.with_extension("checked")).unwrap()
        )
        .unwrap(),
        snapshot["run"]
    );
    assert_eq!(serde_json::to_value(rig.read()).unwrap(), snapshot["run"]);
}

fn unchanged_after_rejection(rig: &Rig, action: impl FnOnce() -> anyhow::Result<()>) {
    let before = serde_json::to_value(rig.read()).unwrap();
    assert!(action().is_err());
    assert_eq!(serde_json::to_value(rig.read()).unwrap(), before);
}

#[tokio::test]
async fn every_task_state_and_evidence_survives_a_cold_reader_without_illegal_transitions() {
    let rig = Rig::new();
    let task = rig.read().tasks.keys().next().unwrap().clone();
    assert_cold_snapshot(&rig, &task, PeerTaskStatus::Ready);
    rig.start("instance-0");
    rig.start("instance-1");
    let dependent = rig
        .member(
            "instance-1",
            PeerMemberCommand::Propose {
                objective: "Check the accepted predecessor".into(),
                acceptance: vec!["predecessor explicitly accepted".into()],
                dependencies: vec![task.clone()],
                suggested_owner: Some("instance-1".into()),
            },
        )
        .unwrap()
        .task_id
        .unwrap();
    assert_cold_snapshot(&rig, &dependent, PeerTaskStatus::Proposed);
    unchanged_after_rejection(&rig, || {
        rig.member(
            "instance-1",
            PeerMemberCommand::Claim {
                task_id: dependent.clone(),
                expected_task_revision: rig.read().tasks[&dependent].revision,
            },
        )
        .map(|_| ())
    });
    assert_eq!(rig.claim("instance-0"), task);
    assert_cold_snapshot(&rig, &task, PeerTaskStatus::Claimed);
    unchanged_after_rejection(&rig, || {
        rig.control(PeerControlCommand::AcceptTask {
            task_id: task.clone(),
            expected_task_revision: rig.read().tasks[&task].revision,
        })
        .map(|_| ())
    });
    unchanged_after_rejection(&rig, || {
        rig.member(
            "instance-1",
            PeerMemberCommand::Block {
                task_id: task.clone(),
                expected_task_revision: rig.read().tasks[&task].revision,
                reason: "non-owner cannot change this task".into(),
            },
        )
        .map(|_| ())
    });
    let run = rig.read();
    let member = &run.instances["instance-0"];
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
    assert_cold_snapshot(&rig, &task, PeerTaskStatus::Running);
    let artifact = rig.root.join("project").join("state-evidence.txt");
    std::fs::write(&artifact, "bounded persisted evidence").unwrap();
    CURRENT_NODE
        .scope(binding, async {
            let mut action = ActionGuard::begin(
                rig.store.clone(),
                &member.evidence_session,
                "cold-state-read",
                "read",
                ActionEffect::ReadOnly,
            )
            .unwrap();
            assert_eq!(
                std::fs::read_to_string(&artifact).unwrap(),
                "bounded persisted evidence"
            );
            action.finish(true).unwrap();
        })
        .await;
    rig.member(
        "instance-0",
        PeerMemberCommand::Submit {
            task_id: task.clone(),
            expected_task_revision: rig.read().tasks[&task].revision,
            evidence: vec!["cold-state-read".into()],
            result: "read the isolated fixture".into(),
        },
    )
    .unwrap();
    assert_cold_snapshot(&rig, &task, PeerTaskStatus::Review);
    unchanged_after_rejection(&rig, || {
        rig.control(PeerControlCommand::AcceptTask {
            task_id: task.clone(),
            expected_task_revision: rig.read().tasks[&task].revision,
        })
        .map(|_| ())
    });
    rig.service
        .finish_turn(&run.id, "instance-0", CompletionReason::Completed)
        .unwrap();
    rig.control(PeerControlCommand::AcceptTask {
        task_id: task.clone(),
        expected_task_revision: rig.read().tasks[&task].revision,
    })
    .unwrap();
    assert_cold_snapshot(&rig, &task, PeerTaskStatus::Done);
    assert_eq!(rig.read().tasks[&dependent].status, PeerTaskStatus::Ready);
    rig.control(PeerControlCommand::DisputeTask {
        task_id: task.clone(),
        expected_task_revision: rig.read().tasks[&task].revision,
        reason: "new independent observation requires review".into(),
    })
    .unwrap();
    assert_cold_snapshot(&rig, &task, PeerTaskStatus::Blocked);
    assert_eq!(rig.read().tasks[&dependent].status, PeerTaskStatus::Blocked);
    assert_eq!(rig.read().tasks[&task].evidence, ["cold-state-read"]);
    assert!(!rig.read().tasks[&task].user_accepted);
}

#[test]
fn cancelled_and_interrupted_tasks_reopen_without_restoring_execution() {
    for cancelled in [true, false] {
        let mut rig = Rig::new();
        rig.start("instance-0");
        let task = rig.claim("instance-0");
        if cancelled {
            rig.control(PeerControlCommand::StopRun).unwrap();
        } else {
            drop(rig.lease.take());
        }
        assert_cold_snapshot(
            &rig,
            &task,
            if cancelled {
                PeerTaskStatus::Cancelled
            } else {
                PeerTaskStatus::Interrupted
            },
        );
        unchanged_after_rejection(&rig, || {
            rig.member(
                "instance-0",
                PeerMemberCommand::Claim {
                    task_id: task.clone(),
                    expected_task_revision: rig.read().tasks[&task].revision,
                },
            )
            .map(|_| ())
        });
        unchanged_after_rejection(&rig, || {
            rig.control(PeerControlCommand::AcceptTask {
                task_id: task.clone(),
                expected_task_revision: rig.read().tasks[&task].revision,
            })
            .map(|_| ())
        });
    }
}

#[test]
fn rejected_replaced_and_running_transfers_cannot_be_accepted_with_an_old_version() {
    let rig = Rig::new();
    rig.start("instance-0");
    rig.start("instance-1");
    let task = rig.claim("instance-0");
    let transfer = |owner: &str, receiver: &str| {
        rig.member(
            owner,
            PeerMemberCommand::Transfer {
                task_id: task.clone(),
                expected_task_revision: rig.read().tasks[&task].revision,
                to_instance: receiver.into(),
            },
        )
        .map(|_| ())
    };
    unchanged_after_rejection(&rig, || transfer("instance-1", "instance-0"));
    transfer("instance-0", "instance-1").unwrap();
    let first_version = rig.read().tasks[&task].revision;
    for instance in ["instance-0", "instance-1"] {
        unchanged_after_rejection(&rig, || {
            let run = rig.read();
            let member = &run.instances[instance];
            rig.service
                .begin_tool(
                    &run.id,
                    &member.evidence_session,
                    &member.definition_id,
                    false,
                )
                .map(|_| ())
        });
    }
    unchanged_after_rejection(&rig, || {
        rig.member(
            "instance-0",
            PeerMemberCommand::RejectTransfer {
                task_id: task.clone(),
                expected_task_revision: first_version,
            },
        )
        .map(|_| ())
    });
    rig.member(
        "instance-1",
        PeerMemberCommand::RejectTransfer {
            task_id: task.clone(),
            expected_task_revision: first_version,
        },
    )
    .unwrap();
    assert_eq!(rig.read().tasks[&task].owner.as_deref(), Some("instance-0"));
    assert!(rig.read().tasks[&task].transfer.is_none());
    transfer("instance-0", "instance-1").unwrap();
    for command in [
        PeerMemberCommand::AcceptTransfer {
            task_id: task.clone(),
            expected_task_revision: first_version,
        },
        PeerMemberCommand::RejectTransfer {
            task_id: task.clone(),
            expected_task_revision: first_version,
        },
    ] {
        unchanged_after_rejection(&rig, || rig.member("instance-1", command).map(|_| ()));
    }
    rig.member(
        "instance-1",
        PeerMemberCommand::AcceptTransfer {
            task_id: task.clone(),
            expected_task_revision: rig.read().tasks[&task].revision,
        },
    )
    .unwrap();
    assert_eq!(rig.read().tasks[&task].owner.as_deref(), Some("instance-1"));
    assert_cold_snapshot(&rig, &task, PeerTaskStatus::Claimed);
    unchanged_after_rejection(&rig, || transfer("instance-0", "instance-1"));
    let run = rig.read();
    let member = &run.instances["instance-1"];
    rig.service
        .begin_tool(
            &run.id,
            &member.evidence_session,
            &member.definition_id,
            false,
        )
        .unwrap();
    unchanged_after_rejection(&rig, || transfer("instance-1", "instance-0"));
    assert_cold_snapshot(&rig, &task, PeerTaskStatus::Running);
    assert_eq!(rig.read().model_calls, 0);
}
