//! 仅编写：当前管理权在审计、协调锁与最终写入/交付边界重核；不运行模型。
use super::*;
use crate::types::{new_id, MessageRole, Session, SpeechTag, Statement};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

struct Rig {
    root: PathBuf,
    store: Arc<Store>,
    session: Session,
    context: CommandTransportContext,
    handler: Arc<Handler>,
}
impl Rig {
    fn new() -> Self {
        let root =
            PathBuf::from("/tmp/opencode").join(format!("prune-command-authority-{}", new_id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        let project = root
            .join("project")
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let store = Arc::new(Store::open(root.join("store")).unwrap());
        let session = store
            .create_session_in("authority fixture", "fixture", Some(project.clone()))
            .unwrap();
        store
            .add_message(
                &session.id,
                MessageRole::User,
                None,
                vec![Statement::new(
                    SpeechTag::要求,
                    "PRIVATE-PRUNE-BODY：不得发布",
                )],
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
        let handler = Arc::new(Handler {
            store: store.clone(),
            tools,
            session: session.id.clone(),
            workspace: project,
            enabled: true,
            source_version: super::super::request::source_version(&store, &session.id).unwrap(),
            delivery: Default::default(),
        });
        Self {
            root,
            store,
            session,
            context,
            handler,
        }
    }
    fn projection(&self) -> ProjectionStore {
        ProjectionStore::open(&self.store).unwrap()
    }
    fn control_request(&self, expected: u64) -> CommandRequest {
        let catalog = service::catalog(&self.store, &self.session.id, false).unwrap();
        command_request(
            &self.context,
            "context.prune.control",
            json!({"expectedRevision":expected,"command":{"action":"pin","fragmentId":catalog.fragments[0].info.fragment_id}}),
        )
    }
    fn service(&self, audit: Arc<dyn CommandAuditSink>) -> CommandService {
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
        Audit {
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
        Audit {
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

#[test]
fn 关闭后允许核验清单和原文但不接纳旧的控制请求() {
    let mut rig = Rig::new();
    let control = rig.control_request(0);
    Arc::get_mut(&mut rig.handler).unwrap().enabled = false;
    let list = command_request(&rig.context, "context.prune.list", json!({}));
    let value = rig.handler.execute_sync(&list, &|| Ok(())).unwrap();
    assert_eq!(value["enabled"], false);
    assert_eq!(value["fragments"][0]["originalAvailable"], true);
    let show = command_request(
        &rig.context,
        "context.prune.show",
        json!({"fragmentId":value["fragments"][0]["source"]["fragmentId"]}),
    );
    assert!(
        rig.handler.execute_sync(&show, &|| Ok(())).unwrap()["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("PRIVATE-PRUNE-BODY")
    );
    assert!(rig.handler.execute_sync(&control, &|| Ok(())).is_err());
    assert_eq!(rig.handler.execute_sync(&list, &|| Ok(())).unwrap(), value);
    assert_eq!(rig.projection().read(&rig.session.id).unwrap().revision, 0);
}

#[tokio::test]
async fn started审计撤admin但保留member及same_flow_不能固定片段() {
    let rig = Rig::new();
    let admin = Arc::new(AtomicBool::new(true));
    let request = rig.control_request(0);
    let service = rig.service(Arc::new(RevokeAudit {
        store: rig.store.clone(),
        admin: admin.clone(),
        phase: CommandAuditPhase::Started,
        fail_completion: false,
    }));
    let result = dispatch_guarded(service, rig.handler.clone(), request, &rig.context, &|| {
        current(&admin)
    })
    .await;
    assert!(!result.ok);
    assert_eq!(
        result.error.unwrap().category,
        CommandErrorCategory::Forbidden
    );
    assert_eq!(rig.projection().read(&rig.session.id).unwrap().revision, 0);
    assert_eq!(rig.context.flow.as_deref(), Some("same-flow"));
    service::user_session(
        &rig.store,
        rig.context.project.as_deref().unwrap(),
        &rig.session.id,
    )
    .unwrap();
}

#[test]
fn 协调锁等待后重验当前角色_最终rename前再撤权也不发布或关未知闩() {
    let rig = Rig::new();
    let catalog = service::catalog(&rig.store, &rig.session.id, false).unwrap();
    let control = UserControl::Pin {
        fragment_id: catalog.fragments[0].info.fragment_id.clone(),
    };
    let admin = Arc::new(AtomicBool::new(true));
    let (ready, observed) = std::sync::mpsc::channel();
    let worker = rig.projection().with_command_lock_for_test(|| {
        let store = rig.store.clone();
        let worker_admin = admin.clone();
        let catalog = catalog.clone();
        let control = control.clone();
        let worker = std::thread::spawn(move || {
            let precheck = current(&worker_admin);
            ready.send(()).unwrap();
            precheck.map_err(|_| anyhow::anyhow!(AuthorityRevoked))?;
            ProjectionStore::open(&store)?.control_checked(&catalog, 0, &control, &|| {
                current_authority(&|| current(&worker_admin))
            })
        });
        observed.recv().unwrap();
        admin.store(false, Ordering::SeqCst);
        worker
    });
    assert!(worker.join().unwrap().unwrap_err().is::<AuthorityRevoked>());
    assert_eq!(rig.projection().read(&rig.session.id).unwrap().revision, 0);
    let calls = AtomicUsize::new(0);
    let result = rig
        .projection()
        .control_checked(&catalog, 0, &control, &|| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(())
            } else {
                Err(AuthorityRevoked.into())
            }
        });
    let error = result.unwrap_err();
    assert!(error.is::<AuthorityRevoked>());
    assert!(!error.is::<PruneCommitUnconfirmed>());
    assert_eq!(rig.projection().read(&rig.session.id).unwrap().revision, 0);
    assert!(!rig.projection().is_closed(&rig.session.id));
}

#[tokio::test]
async fn completed审计撤权只撤正文交付_已耐久固定不反转_完成审计未知优先() {
    for fail_completion in [false, true] {
        let rig = Rig::new();
        let admin = Arc::new(AtomicBool::new(true));
        let request = rig.control_request(0);
        let service = rig.service(Arc::new(RevokeAudit {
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
            .contains("PRIVATE-PRUNE-BODY"));
        assert_eq!(rig.projection().read(&rig.session.id).unwrap().revision, 1);
        assert_eq!(
            result
                .events
                .iter()
                .any(|e| e.kind == "command.audit_completion_pending"),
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

#[tokio::test]
async fn 只读正文及preview也重验角色_旧无guard聊天不能固化admin() {
    let rig = Rig::new();
    let request = rig.control_request(0);
    assert_eq!(
        rig.handler.execute(&request).await.unwrap_err().category,
        CommandErrorCategory::Forbidden
    );
    let admin = Arc::new(AtomicBool::new(true));
    let catalog = service::catalog(&rig.store, &rig.session.id, false).unwrap();
    let request = command_request(
        &rig.context,
        "context.prune.show",
        json!({"fragmentId":catalog.fragments[0].info.fragment_id}),
    );
    let service = rig.service(Arc::new(RevokeAudit {
        store: rig.store.clone(),
        admin: admin.clone(),
        phase: CommandAuditPhase::Completed,
        fail_completion: false,
    }));
    let result = dispatch_guarded(service, rig.handler.clone(), request, &rig.context, &|| {
        current(&admin)
    })
    .await;
    assert!(result.data.is_null());
    assert_eq!(
        result.error.unwrap().details.unwrap()["actionMayHaveCompleted"],
        false
    );
    let mut preview = rig.control_request(0);
    preview.mode = CommandExecutionMode::Preview;
    let service = rig.service(Arc::new(MemoryCommandAuditSink::default()));
    assert!(
        dispatch_guarded(service, rig.handler.clone(), preview, &rig.context, &|| {
            current(&admin)
        })
        .await
        .data
        .is_null()
    );
    assert_eq!(rig.projection().read(&rig.session.id).unwrap().revision, 0);
}

#[tokio::test]
async fn 跨会话项目flow与旧_cas继续拒绝_耐久发布失败保留提交未知() {
    let rig = Rig::new();
    for field in ["session", "project", "flow"] {
        let mut request = rig.control_request(0);
        match field {
            "session" => request.session = Some("other-session".into()),
            "project" => request.project = Some("other-project".into()),
            _ => request.flow = Some("other-flow".into()),
        }
        let result = dispatch_guarded(
            rig.service(Arc::new(MemoryCommandAuditSink::default())),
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
    let stale = dispatch_guarded(
        rig.service(Arc::new(MemoryCommandAuditSink::default())),
        rig.handler.clone(),
        rig.control_request(9),
        &rig.context,
        &|| Ok(()),
    )
    .await;
    assert_eq!(
        stale.error.unwrap().category,
        CommandErrorCategory::Conflict
    );
    std::fs::create_dir_all(PathBuf::from(rig.store.root()).join("context_projections")).unwrap();
    let path = PathBuf::from(rig.store.root())
        .join("context_projections")
        .join(format!("{}.json", rig.session.id));
    // 只在最终写之前制造故障，读取仍须正常：令目录发布失败而不伪造成功。
    let request = rig.control_request(0);
    let admin = Arc::new(AtomicBool::new(true));
    let writes = AtomicUsize::new(0);
    let result = rig
        .handler
        .execute_checked(&request, &|| {
            if writes.fetch_add(1, Ordering::SeqCst) == 3 {
                std::fs::create_dir(&path).unwrap();
            }
            current(&admin)
        })
        .await;
    assert_eq!(
        result.unwrap_err().details.unwrap()["code"],
        "context_prune_commit_unconfirmed"
    );
}

#[tokio::test]
async fn source_version含代际_未观察分区_aba不续签旧控制只读或preview() {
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
        let frozen = rig.handler.source_version.clone();
        let catalog = service::catalog(&rig.store, &rig.session.id, false).unwrap();
        let mut request = if action == "control" {
            rig.control_request(0)
        } else {
            command_request(
                &rig.context,
                "context.prune.show",
                json!({"fragmentId":catalog.fragments[0].info.fragment_id}),
            )
        };
        request.mode = mode;
        let service = rig.service(Arc::new(AbaAudit {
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
        assert_eq!(
            rig.projection().read(&rig.session.id).unwrap().revision,
            u64::from(committed)
        );
        assert_eq!(
            rig.handler.source_version, frozen,
            "交付末尾不得重签source_version"
        );
        assert_ne!(
            super::super::request::source_version(&rig.store, &rig.session.id).unwrap(),
            frozen
        );
        assert_eq!(
            rig.store
                .get_session(&rig.session.id)
                .unwrap()
                .unwrap()
                .memory_partition,
            rig.session.memory_partition
        );
        assert!(!serde_json::to_string(&result)
            .unwrap()
            .contains("PRIVATE-PRUNE-BODY"));
        if phase == CommandAuditPhase::Completed {
            let details = result.error.unwrap().details.unwrap();
            assert_eq!(details["deliveryUnconfirmed"], true);
            assert_eq!(details["actionMayHaveCompleted"], committed);
            assert_eq!(details["replayAllowed"], false);
        }
    }
}
