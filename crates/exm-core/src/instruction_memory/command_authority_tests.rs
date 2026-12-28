//! 仅编写、未运行：撤管理员不等于退出成员；指令控制和正文交付各自重验。
use super::*;
use crate::types::{new_id, MessageRole, Session, SpeechTag, Statement};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

struct Rig {
    root: PathBuf,
    store: Arc<Store>,
    session: Session,
    context: CommandTransportContext,
    handler: Arc<Handler>,
    entry: String,
}
impl Rig {
    fn new() -> Self {
        let root = PathBuf::from("/tmp/opencode")
            .join(format!("instruction-command-authority-{}", new_id()));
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
        let ledger = InstructionStore::open(&store).unwrap();
        ledger.configure(true).unwrap();
        let authority = super::super::authority::Authority::from_context(&store, &context).unwrap();
        let text = "PRIVATE-INSTRUCTION-BODY：不得发布";
        let message = super::super::authority::with_sync_authority(&store, &context, text, || {
            store.add_message(
                &session.id,
                MessageRole::User,
                None,
                vec![Statement::new(SpeechTag::要求, text)],
            )
        })
        .unwrap()
        .unwrap();
        let attempt = new_id();
        let state = ledger.read(&session.id, &project).unwrap();
        let state = ledger
            .mark_attempt(&session.id, &project, state.revision, &message.id, &attempt)
            .unwrap();
        let input = &state.inputs[&message.id];
        let state = ledger
            .finish(
                &session.id,
                &project,
                state.revision,
                &message.id,
                &attempt,
                &[Suggestion {
                    message_id: message.id.clone(),
                    source_version: input.source_version.clone(),
                    start: 0,
                    end: text.chars().count(),
                    kind: InstructionKind::Prohibition,
                }],
                &Default::default(),
            )
            .unwrap();
        let entry = state.entries.keys().next().unwrap().clone();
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
        let handler = Arc::new(Handler {
            store: store.clone(),
            tools,
            authority,
            limits: Default::default(),
            frozen_source,
            delivery: Default::default(),
        });
        Self {
            root,
            store,
            session,
            context,
            handler,
            entry,
        }
    }
    fn ledger(&self) -> InstructionStore {
        InstructionStore::open(&self.store).unwrap()
    }
    fn state(&self) -> InstructionState {
        self.ledger()
            .read(&self.session.id, self.context.project.as_deref().unwrap())
            .unwrap()
    }
    fn control_request(&self) -> CommandRequest {
        command_request(
            &self.context,
            "instructions.control",
            json!({"expectedRevision":self.state().revision,"command":{"action":"pin","id":self.entry}}),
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

#[tokio::test]
async fn started审计后仅撤admin_同member同flow不能固定本人旧指令() {
    let rig = Rig::new();
    let before = rig.state().revision;
    let request = rig.control_request();
    let admin = Arc::new(AtomicBool::new(true));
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
    assert_eq!(
        result.error.unwrap().category,
        CommandErrorCategory::Forbidden
    );
    assert_eq!(rig.state().revision, before);
    assert!(!rig.state().entries[&rig.entry].pinned);
    rig.handler
        .authority
        .check_current_session(
            &service::user_session(
                &rig.store,
                rig.context.project.as_deref().unwrap(),
                &rig.session.id,
            )
            .unwrap(),
        )
        .unwrap();
    assert_eq!(rig.context.flow.as_deref(), Some("same-flow"));
}

#[test]
fn 指令协调锁等待后必须在既有head_source回调再验角色() {
    let rig = Rig::new();
    let before = rig.state().revision;
    let request = rig.control_request();
    let admin = Arc::new(AtomicBool::new(true));
    let (held, holding) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let store = rig.store.clone();
    let authority = rig.handler.authority.clone();
    let holder = std::thread::spawn(move || {
        InstructionStore::open(&store).unwrap().control(
            &authority,
            &ControlRequest {
                expected_revision: before,
                command: InstructionControl::BeginTask {
                    task_ref: "unused-lock-holder".into(),
                },
            },
            |_| {
                held.send(()).unwrap();
                released.recv().unwrap();
                anyhow::bail!("fixture：只持锁，不提交新版本")
            },
            None,
            &Default::default(),
            |_| anyhow::bail!("不允许写人工原文"),
        )
    });
    holding.recv().unwrap();
    let (ready, observed) = std::sync::mpsc::channel();
    let handler = rig.handler.clone();
    let worker_admin = admin.clone();
    let worker = std::thread::spawn(move || {
        let first = AtomicBool::new(true);
        handler.run(&request, &|| {
            let result = current(&worker_admin);
            if first.swap(false, Ordering::SeqCst) {
                ready.send(()).unwrap();
            }
            result
        })
    });
    observed.recv().unwrap();
    admin.store(false, Ordering::SeqCst);
    release.send(()).unwrap();
    assert!(holder.join().unwrap().is_err());
    assert!(worker.join().unwrap().unwrap_err().is::<AuthorityRevoked>());
    assert_eq!(rig.state().revision, before);
    assert!(!rig.state().entries[&rig.entry].pinned);
}

#[tokio::test]
async fn completed审计撤权不返回旧正文_耐久固定保留_完成审计未知事件优先() {
    for fail_completion in [false, true] {
        let rig = Rig::new();
        let before = rig.state().revision;
        let request = rig.control_request();
        let admin = Arc::new(AtomicBool::new(true));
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
            .contains("PRIVATE-INSTRUCTION-BODY"));
        assert_eq!(rig.state().revision, before + 1);
        assert!(rig.state().entries[&rig.entry].pinned);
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

#[tokio::test]
async fn 人工修订admission后撤权仍是提交未知_不伪装无副作用拒绝或自动replay() {
    let rig = Rig::new();
    let before = rig.state().revision;
    let request = command_request(
        &rig.context,
        "instructions.control",
        json!({"expectedRevision":before,"command":{"action":"revise","id":rig.entry,"text":"新的用户原文：不得发布"}}),
    );
    let path = PathBuf::from(rig.store.root())
        .join("instruction_admissions")
        .join(format!("{}.json", rig.session.id));
    let original_admission = std::fs::read(&path).unwrap();
    let admin = Arc::new(AtomicBool::new(true));
    let service = rig.service(Arc::new(RevokeAudit {
        store: rig.store.clone(),
        admin: admin.clone(),
        phase: CommandAuditPhase::Completed,
        fail_completion: false,
    }));
    let result = dispatch_guarded(service, rig.handler.clone(), request, &rig.context, &|| {
        if std::fs::read(&path).unwrap() != original_admission {
            admin.store(false, Ordering::SeqCst);
        }
        current(&admin)
    })
    .await;
    assert!(result.data.is_null() && result.next_action.is_none());
    let error = result.error.unwrap();
    assert_eq!(error.category, CommandErrorCategory::Unavailable);
    let details = error.details.unwrap();
    assert_eq!(details["code"], "instruction_commit_unconfirmed");
    assert_eq!(details["actionMayHaveCompleted"], true);
    assert_eq!(details["replayAllowed"], false);
    assert!(!admin.load(Ordering::SeqCst));
    assert!(
        rig.ledger()
            .read(&rig.session.id, rig.context.project.as_deref().unwrap())
            .is_err(),
        "admission保留关闭闩，不能把失权当从未写入"
    );
}

#[tokio::test]
async fn 只读及preview不交旧正文_无guard聊天与跨上下文和旧_cas都拒绝() {
    let rig = Rig::new();
    let before = rig.state().revision;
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
    let mut stale = rig.control_request();
    stale.args["expectedRevision"] = json!(before + 1);
    let result = dispatch_guarded(
        rig.service(Arc::new(MemoryCommandAuditSink::default())),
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
    let service = rig.service(Arc::new(RevokeAudit {
        store: rig.store.clone(),
        admin: admin.clone(),
        phase: CommandAuditPhase::Completed,
        fail_completion: false,
    }));
    let result = dispatch_guarded(
        service,
        rig.handler.clone(),
        command_request(&rig.context, "instructions.history", json!({})),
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
    let result = dispatch_guarded(
        rig.service(Arc::new(MemoryCommandAuditSink::default())),
        rig.handler.clone(),
        preview,
        &rig.context,
        &|| current(&admin),
    )
    .await;
    assert!(result.data.is_null());
    assert_eq!(rig.state().revision, before);
}

#[tokio::test]
async fn 未观察分区_a到_b到_a不能续签入口source_控制只读及preview均拒绝旧派发() {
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
            "history",
            CommandExecutionMode::Execute,
        ),
    ] {
        let rig = Rig::new();
        let before = rig.state().revision;
        let frozen = rig.handler.frozen_source.clone();
        let mut request = if action == "control" {
            rig.control_request()
        } else {
            command_request(&rig.context, "instructions.history", json!({}))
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
        assert_eq!(rig.state().revision, before + u64::from(committed));
        assert_eq!(rig.state().entries[&rig.entry].pinned, committed);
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
            .contains("PRIVATE-INSTRUCTION-BODY"));
        if phase == CommandAuditPhase::Completed {
            let details = result.error.unwrap().details.unwrap();
            assert_eq!(details["deliveryUnconfirmed"], true);
            assert_eq!(details["actionMayHaveCompleted"], committed);
            assert_eq!(details["replayAllowed"], false);
        }
    }
}

fn has_pending_file(store: &Store, collection: &str) -> bool {
    let path = PathBuf::from(store.root()).join(collection);
    match std::fs::read_dir(path) {
        Ok(entries) => entries
            .map(|entry| entry.unwrap().path())
            .any(|path| path.extension().is_some_and(|extension| extension == "tmp")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => panic!("隔离夹具无法读取暂存目录：{error}"),
    }
}

#[test]
fn 最终指令文件已同步但发布前撤权_旧状态原字节保留且不伪报提交未知() {
    let rig = Rig::new();
    let before = rig.state();
    let request = rig.control_request();
    let path = PathBuf::from(rig.store.root())
        .join("instruction_memories")
        .join(format!("{}.json", rig.session.id));
    let bytes = std::fs::read(&path).unwrap();
    let admin = AtomicBool::new(true);
    let error = rig
        .handler
        .run(&request, &|| {
            if has_pending_file(&rig.store, "instruction_memories") {
                admin.store(false, Ordering::SeqCst);
            }
            current(&admin)
        })
        .unwrap_err();
    assert!(error.is::<AuthorityRevoked>() && error.is::<crate::fsdb::DurableWriteRejected>());
    assert!(!error.is::<InstructionCommitUnconfirmed>());
    assert!(!admin.load(Ordering::SeqCst));
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert_eq!(rig.state().revision, before.revision);
    assert!(!rig.state().entries[&rig.entry].pinned);
}

#[test]
fn 原文或最终发布前撤权_已存admission或原文保留而不开放重放() {
    for phase in ["messages", "instruction_memories"] {
        let rig = Rig::new();
        let before = rig.state();
        let admin = AtomicBool::new(true);
        let messages_before = rig.store.instruction_messages(&rig.session.id).unwrap();
        let state_path = PathBuf::from(rig.store.root())
            .join("instruction_memories")
            .join(format!("{}.json", rig.session.id));
        let state_bytes = std::fs::read(&state_path).unwrap();
        let request = command_request(
            &rig.context,
            "instructions.control",
            json!({"expectedRevision":before.revision,
            "command":{"action":"revise","id":rig.entry,"text":"PRIVATE-NEW-USER-TEXT：不得发布"}}),
        );
        let error = rig
            .handler
            .run(&request, &|| {
                if has_pending_file(&rig.store, phase) {
                    admin.store(false, Ordering::SeqCst);
                }
                current(&admin)
            })
            .unwrap_err();
        assert!(
            error.is::<InstructionCommitUnconfirmed>(),
            "{phase}: 原接纳已发生，不能降格普通失权拒绝"
        );
        assert!(!admin.load(Ordering::SeqCst));
        assert_eq!(std::fs::read(&state_path).unwrap(), state_bytes);
        let messages = rig.store.instruction_messages(&rig.session.id).unwrap();
        assert_eq!(
            messages.len(),
            messages_before.len() + usize::from(phase == "instruction_memories")
        );
        if phase == "instruction_memories" {
            assert!(messages.last().unwrap().statements[0]
                .text
                .contains("PRIVATE-NEW-USER-TEXT"));
        }
        assert!(PathBuf::from(rig.store.root())
            .join("instruction_admissions")
            .join(format!("{}.json", rig.session.id))
            .exists());
        assert!(rig
            .ledger()
            .read(&rig.session.id, rig.context.project.as_deref().unwrap())
            .is_err());
        assert!(
            InstructionStore::open(&Store::open(rig.store.root()).unwrap())
                .unwrap()
                .read(&rig.session.id, rig.context.project.as_deref().unwrap())
                .is_err(),
            "新句柄不解除部分提交的关闭闩"
        );
    }
}
