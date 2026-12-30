//! 仅编写、未运行：用户控制须当前admin，停止事实与交付撤权分别保留。
use super::*;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

struct Rig {
    root: PathBuf,
    store: Arc<Store>,
    session: Session,
    context: CommandTransportContext,
    handler: Arc<PeerHandler>,
    service: Arc<PeerStore>,
    run: PeerRun,
    lease: Option<super::super::store::PeerLiveLease>,
    _rounds: Vec<crate::round_trace::RoundGuard>,
}
impl Rig {
    fn new() -> Self {
        let root =
            PathBuf::from("/tmp/opencode").join(format!("peer-command-authority-{}", new_id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        let project = root
            .join("project")
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let store = Arc::new(Store::open(root.join("store")).unwrap());
        let meta: GroupMeta = serde_json::from_value(
            json!({"id":"peer-fixture","name":"fixture","groupType":"peer","createdAt":now_iso()}),
        )
        .unwrap();
        let session = store
            .create_typed_session(
                "authority fixture",
                "peer-fixture",
                Some(project.clone()),
                None,
                Some(meta),
            )
            .unwrap();
        let context = CommandTransportContext {
            entry: CommandEntry::Chat,
            actor: CommandActor {
                id: "still-member".into(),
                kind: CommandActorKind::User,
                roles: vec!["admin".into()],
            },
            authenticated: true,
            session: Some(session.id.clone()),
            project: Some(project.clone()),
            flow: Some("same-flow".into()),
            capabilities: vec![],
        };
        let mut rounds = vec![crate::round_trace::RoundGuard::begin(&session.id)];
        let members = (0..2).map(|index| {
            let evidence = store.create_child_session(&session.id, "member evidence").unwrap();
            rounds.push(crate::round_trace::RoundGuard::begin(&evidence.id));
            let definition: AgentDefinition = serde_json::from_value(json!({"identifier":"fixture","name":"fixture","domain":"review","tier":"unit","description":"fixture","tools":["read"]})).unwrap();
            PeerInstance { id: format!("instance-{index}"), definition_id: "fixture".into(), execution_id: new_id(), evidence_session: evidence.id,
                definition, prompt: "PRIVATE-MEMBER-PROMPT".into(), tool_names: vec!["read".into()], status: PeerInstanceStatus::Idle,
                wake_sequence: 1, delivered_sequence: 0, model_calls: 0 }
        }).collect();
        let service = PeerStore::open(store.clone()).unwrap();
        let (run, lease) = service
            .create(
                &session,
                "PRIVATE-PEER-BODY：原用户目标",
                ToolScope::Computer,
                members,
                None,
            )
            .unwrap();
        let registry =
            Arc::new(crate::registry::LocalRegistry::new(root.join("entities")).unwrap());
        let (events, _) = tokio::sync::broadcast::channel(16);
        let tools = Arc::new(ToolGateway::new(
            &project,
            store.clone(),
            registry,
            events,
            Default::default(),
        ));
        let frozen_source = crate::skill_selection::freeze_source(&store, &session).unwrap();
        let handler = Arc::new(PeerHandler {
            store: store.clone(),
            tools,
            session: session.id.clone(),
            workspace: project,
            frozen_source,
            instruction_authority: None,
        });
        Self {
            root,
            store,
            session,
            context,
            handler,
            service,
            run,
            lease: Some(lease),
            _rounds: rounds,
        }
    }
    fn read(&self) -> PeerRun {
        self.service.read(&self.session.id, &self.run.id).unwrap()
    }
    fn control_request(&self) -> CommandRequest {
        command_request(
            &self.context,
            "peer.control",
            json!({"runId":self.run.id,"expectedRevision":self.read().revision,"command":{"action":"stop_run"}}),
        )
    }
    fn command_service(&self, audit: Arc<dyn CommandAuditSink>) -> CommandService {
        let mut service = CommandService::builtin(audit).unwrap();
        for name in COMMANDS {
            service
                .register_handler(name, self.handler.clone())
                .unwrap();
        }
        service
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        self.lease.take();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
struct RevokeAudit {
    store: Arc<Store>,
    admin: Arc<AtomicBool>,
    phase: CommandAuditPhase,
    fail_completion: bool,
}
#[async_trait::async_trait]
impl CommandAuditSink for RevokeAudit {
    async fn record(&self, record: CommandAuditRecord) -> Result<()> {
        PeerAudit {
            store: self.store.clone(),
        }
        .record(record.clone())
        .await?;
        if record.phase == self.phase {
            self.admin.store(false, Ordering::SeqCst);
        }
        if self.fail_completion && record.phase == CommandAuditPhase::Completed {
            anyhow::bail!("fixture：完成审计回执未知");
        }
        Ok(())
    }
}
fn current(admin: &AtomicBool) -> std::result::Result<(), CommandError> {
    if admin.load(Ordering::SeqCst) {
        Ok(())
    } else {
        Err(authority_error())
    }
}

struct AbaAudit {
    store: Arc<Store>,
    session: String,
    phase: CommandAuditPhase,
}
#[async_trait::async_trait]
impl CommandAuditSink for AbaAudit {
    async fn record(&self, record: CommandAuditRecord) -> Result<()> {
        PeerAudit {
            store: self.store.clone(),
        }
        .record(record.clone())
        .await?;
        if record.phase == self.phase {
            let original = self.store.get_session(&self.session)?.unwrap();
            let mut changed = original.clone();
            changed.memory_partition = Some("transient-private-domain".into());
            self.store
                .put_session_with_source_generation(&changed, false)?;
            self.store
                .put_session_with_source_generation(&original, false)?;
        }
        Ok(())
    }
}

#[tokio::test]
async fn started审计只撤admin仍member_same_flow_不能停止平级根() {
    let rig = Rig::new();
    let before = rig.read().revision;
    let request = rig.control_request();
    let admin = Arc::new(AtomicBool::new(true));
    let service = rig.command_service(Arc::new(RevokeAudit {
        store: rig.store.clone(),
        admin: admin.clone(),
        phase: CommandAuditPhase::Started,
        fail_completion: false,
    }));
    let result = dispatch_guarded(service, rig.handler.clone(), request, &rig.context, &|| {
        current(&admin)
    })
    .await;
    assert_eq!(
        result.error.unwrap().category,
        CommandErrorCategory::Forbidden
    );
    assert_eq!(rig.read().revision, before);
    assert_eq!(rig.read().status, PeerRunStatus::Active);
    assert!(!crate::round_trace::is_cancelled(&rig.session.id));
    assert_eq!(rig.context.flow.as_deref(), Some("same-flow"));
    user_session(
        &rig.store,
        rig.context.project.as_deref().unwrap(),
        &rig.session.id,
    )
    .unwrap();
}

#[test]
fn 等协调锁后及最终rename前都重验角色_拒绝不传播cancel或误关未知闩() {
    let rig = Rig::new();
    let before = rig.read().revision;
    let request = PeerControlRequest {
        expected_revision: before,
        command: PeerControlCommand::StopRun,
    };
    let admin = Arc::new(AtomicBool::new(true));
    let (ready, observed) = std::sync::mpsc::channel();
    let worker = rig.service.with_command_lock_for_test(|| {
        let service = rig.service.clone();
        let session = rig.session.id.clone();
        let run = rig.run.id.clone();
        let request = request.clone();
        let worker_admin = admin.clone();
        let worker = std::thread::spawn(move || {
            let precheck = current(&worker_admin);
            ready.send(()).unwrap();
            precheck.map_err(|_| anyhow::anyhow!(AuthorityRevoked))?;
            service.control_checked(&session, &run, &request, &|| {
                current_authority(&|| current(&worker_admin))
            })
        });
        observed.recv().unwrap();
        admin.store(false, Ordering::SeqCst);
        worker
    });
    assert!(worker.join().unwrap().unwrap_err().is::<AuthorityRevoked>());
    let calls = AtomicUsize::new(0);
    let error = rig
        .service
        .control_checked(&rig.session.id, &rig.run.id, &request, &|| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(())
            } else {
                Err(AuthorityRevoked.into())
            }
        })
        .unwrap_err();
    assert!(error.is::<AuthorityRevoked>() && !error.is::<PeerCommitUnconfirmed>());
    assert_eq!(rig.read().revision, before);
    assert_eq!(rig.read().status, PeerRunStatus::Active);
    assert!(!crate::round_trace::is_cancelled(&rig.session.id));
    rig.service
        .control_checked(&rig.session.id, &rig.run.id, &request, &|| Ok(()))
        .unwrap();
}

#[tokio::test]
async fn completed审计后撤权只能阻止正文_耐久stop及所有取消保持_审计未知仍优先() {
    for fail_completion in [false, true] {
        let rig = Rig::new();
        let request = rig.control_request();
        let admin = Arc::new(AtomicBool::new(true));
        let service = rig.command_service(Arc::new(RevokeAudit {
            store: rig.store.clone(),
            admin: admin.clone(),
            phase: CommandAuditPhase::Completed,
            fail_completion,
        }));
        let result = dispatch_guarded(service, rig.handler.clone(), request, &rig.context, &|| {
            current(&admin)
        })
        .await;
        assert!(result.data.is_null() && result.next_action.is_none());
        assert!(!serde_json::to_string(&result)
            .unwrap()
            .contains("PRIVATE-PEER-BODY"));
        let run = rig.read();
        assert_eq!(run.status, PeerRunStatus::Cancelled);
        assert!(crate::round_trace::is_cancelled(&rig.session.id));
        assert!(run
            .instances
            .values()
            .all(|member| member.status == PeerInstanceStatus::Stopped
                && crate::round_trace::is_cancelled(&member.evidence_session)));
        assert_eq!(
            result
                .events
                .iter()
                .any(|event| event.kind == "command.audit_completion_pending"),
            fail_completion
        );
        if fail_completion {
            let code = result
                .error
                .as_ref()
                .and_then(|error| error.details.as_ref())
                .and_then(|details| details.get("code"))
                .and_then(Value::as_str);
            assert!(
                !code.is_some_and(|code| code.ends_with("delivery_unconfirmed")),
                "完成审计未知优先，不能改作撤权交付错误"
            );
        } else {
            let details = result.error.unwrap().details.unwrap();
            assert_eq!(details["deliveryUnconfirmed"], true);
            assert_eq!(details["actionMayHaveCompleted"], true);
            assert_eq!(details["replayAllowed"], false);
        }
    }
}

#[test]
fn recover和项目写核验均在最终发布前重验_不清真实未决写屏障() {
    let mut rig = Rig::new();
    rig.service.start_turn(&rig.run.id, "instance-0").unwrap();
    rig.service
        .start_project_write(&rig.run.id, "instance-0", 0)
        .unwrap();
    let stopped = rig
        .service
        .control(
            &rig.session.id,
            &rig.run.id,
            &PeerControlRequest {
                expected_revision: rig.read().revision,
                command: PeerControlCommand::StopRun,
            },
        )
        .unwrap();
    rig.lease.take();
    let view = rig
        .service
        .view(&rig.session.id, &rig.run.id)
        .unwrap()
        .project_write
        .unwrap();
    let body = PeerControlRequest {
        expected_revision: stopped.revision,
        command: PeerControlCommand::VerifyProjectWrite {
            expected_epoch: view.epoch,
            action_digest: view.action_digest.clone(),
            writer_quiescent: true,
            resolution: PeerWriteResolution::ConfirmedNotApplied,
            evidence: "fixture：只读核验，不清未知工具事实".into(),
        },
    };
    let calls = AtomicUsize::new(0);
    let error = rig
        .service
        .verify_project_write_checked(&rig.session.id, &rig.run.id, &body, "still-member", &|| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(())
            } else {
                Err(AuthorityRevoked.into())
            }
        })
        .unwrap_err();
    assert!(error.is::<AuthorityRevoked>() && !error.is::<PeerCommitUnconfirmed>());
    let after = rig
        .service
        .view(&rig.session.id, &rig.run.id)
        .unwrap()
        .project_write
        .unwrap();
    assert_eq!(after.epoch, view.epoch);
    assert_eq!(after.pending_instance, view.pending_instance);
    assert_eq!(after.action_digest, view.action_digest);
    let before = rig.read().revision;
    let calls = AtomicUsize::new(0);
    assert!(rig
        .service
        .recover_checked(&rig.session.id, &rig.run.id, before, &|| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(())
            } else {
                Err(AuthorityRevoked.into())
            }
        })
        .unwrap_err()
        .is::<AuthorityRevoked>());
    assert_eq!(rig.read().revision, before);
    assert_eq!(rig.read().status, PeerRunStatus::Cancelled);
}

#[tokio::test]
async fn 无guard聊天拒绝_跨session_project_flow和exact_c_as不弱化_只读正文也须当前role() {
    let rig = Rig::new();
    let request = rig.control_request();
    assert_eq!(
        rig.handler.execute(&request).await.unwrap_err().category,
        CommandErrorCategory::Forbidden
    );
    for field in ["session", "project", "flow"] {
        let mut request = rig.control_request();
        match field {
            "session" => request.session = Some("other-session".into()),
            "project" => request.project = Some("other-project".into()),
            _ => request.flow = Some("other-flow".into()),
        }
        let result = dispatch_guarded(
            rig.command_service(Arc::new(MemoryCommandAuditSink::default())),
            rig.handler.clone(),
            request,
            &rig.context,
            &|| Ok(()),
        )
        .await;
        assert_eq!(
            result.error.unwrap().category,
            CommandErrorCategory::Forbidden
        );
    }
    let mut stale = rig.control_request();
    stale.args["expectedRevision"] = json!(rig.read().revision + 1);
    let result = dispatch_guarded(
        rig.command_service(Arc::new(MemoryCommandAuditSink::default())),
        rig.handler.clone(),
        stale,
        &rig.context,
        &|| Ok(()),
    )
    .await;
    assert_eq!(
        result.error.unwrap().category,
        CommandErrorCategory::Conflict
    );
    let admin = Arc::new(AtomicBool::new(true));
    let service = rig.command_service(Arc::new(RevokeAudit {
        store: rig.store.clone(),
        admin: admin.clone(),
        phase: CommandAuditPhase::Completed,
        fail_completion: false,
    }));
    let result = dispatch_guarded(
        service,
        rig.handler.clone(),
        command_request(&rig.context, "peer.show", json!({"runId":rig.run.id})),
        &rig.context,
        &|| current(&admin),
    )
    .await;
    assert!(result.data.is_null());
    assert_eq!(
        result.error.unwrap().details.unwrap()["actionMayHaveCompleted"],
        false
    );
    let mut preview = rig.control_request();
    preview.mode = CommandExecutionMode::Preview;
    assert!(dispatch_guarded(
        rig.command_service(Arc::new(MemoryCommandAuditSink::default())),
        rig.handler.clone(),
        preview,
        &rig.context,
        &|| current(&admin)
    )
    .await
    .data
    .is_null());
    assert_eq!(rig.read().status, PeerRunStatus::Active);
}

#[test]
fn unknown优先于嵌套撤权_不能误报肯定拒绝或可replay() {
    let error = failure(anyhow::Error::new(AuthorityRevoked).context(PeerCommitUnconfirmed));
    assert_eq!(error.category, CommandErrorCategory::Unavailable);
    let details = error.details.unwrap();
    assert_eq!(details["code"], "peer_commit_unconfirmed");
    assert_eq!(details["actionMayHaveCompleted"], true);
    assert_eq!(details["replayAllowed"], false);
}

#[tokio::test]
async fn 未启用指令记忆时原来源_aba也拒绝旧平级派发_耐久stop不反转或续签source() {
    for (phase, action, mode) in [
        (
            CommandAuditPhase::Started,
            "control",
            CommandExecutionMode::Execute,
        ),
        (
            CommandAuditPhase::Started,
            "control",
            CommandExecutionMode::Preview,
        ),
        (
            CommandAuditPhase::Completed,
            "control",
            CommandExecutionMode::Execute,
        ),
        (
            CommandAuditPhase::Completed,
            "show",
            CommandExecutionMode::Execute,
        ),
    ] {
        let rig = Rig::new();
        let before = rig.read().revision;
        let frozen = rig.handler.frozen_source.clone();
        assert!(rig.handler.instruction_authority.is_none());
        let mut request = if action == "control" {
            rig.control_request()
        } else {
            command_request(&rig.context, "peer.show", json!({"runId":rig.run.id}))
        };
        request.mode = mode;
        let service = rig.command_service(Arc::new(AbaAudit {
            store: rig.store.clone(),
            session: rig.session.id.clone(),
            phase,
        }));
        let result = dispatch_guarded(service, rig.handler.clone(), request, &rig.context, &|| {
            Ok(())
        })
        .await;
        let committed = phase == CommandAuditPhase::Completed && action == "control";
        assert!(!result.ok && result.data.is_null() && result.next_action.is_none());
        assert_eq!(rig.read().revision, before + u64::from(committed));
        assert_eq!(
            rig.read().status,
            if committed {
                PeerRunStatus::Cancelled
            } else {
                PeerRunStatus::Active
            }
        );
        assert_eq!(crate::round_trace::is_cancelled(&rig.session.id), committed);
        assert_eq!(
            rig.handler.frozen_source, frozen,
            "交付末尾不得替换入口证明"
        );
        let original = rig.store.get_session(&rig.session.id).unwrap().unwrap();
        assert_eq!(original.memory_partition, rig.session.memory_partition);
        assert_ne!(
            Some(rig.store.session_source_generation(&original).unwrap()),
            frozen.source_generation
        );
        assert!(!serde_json::to_string(&result)
            .unwrap()
            .contains("PRIVATE-PEER-BODY"));
        if phase == CommandAuditPhase::Completed {
            let details = result.error.unwrap().details.unwrap();
            assert_eq!(details["deliveryUnconfirmed"], true);
            assert_eq!(details["actionMayHaveCompleted"], committed);
            assert_eq!(details["replayAllowed"], false);
        }
    }
}
