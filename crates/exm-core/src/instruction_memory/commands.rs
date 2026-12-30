use super::*;
use crate::{
    command::*, command_service::*, fsdb::FsDb, store::Store, tools::ToolGateway, types::ToolScope,
    Core,
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::sync::Arc;

const COMMANDS: [&str; 3] = [
    "instructions.list",
    "instructions.history",
    "instructions.control",
];
#[derive(Debug, thiserror::Error)]
#[error("指令命令原操作者已失去当前管理权；不能沿用入站admin快照")]
struct AuthorityRevoked;
#[derive(Debug, thiserror::Error)]
#[error("指令领域结果已准备或控制已耐久，后续正文交付未确认")]
struct DeliveryUnconfirmed;
fn authority_error() -> CommandError {
    CommandError {
        category: CommandErrorCategory::Forbidden,
        message: AuthorityRevoked.to_string(),
        details: Some(
            json!({"code":"command_authority_revoked","replayAllowed":false,"retryAutomatically":false}),
        ),
    }
}
fn current_authority(current: &CommandCurrentCheck<'_>) -> Result<()> {
    current().map_err(|_| AuthorityRevoked.into())
}
fn delivery_error(mutation: bool) -> CommandError {
    CommandError { category: CommandErrorCategory::Unavailable,
        message: "instruction_delivery_unconfirmed：无法核验原来源或响应状态，正文未交付；请显式重读，不重放原操作".into(),
        details: Some(json!({"code":"instruction_delivery_unconfirmed","deliveryUnconfirmed":true,
            "actionMayHaveCompleted":mutation,"retryAutomatically":false,"replayAllowed":false})) }
}
fn command_request(
    context: &CommandTransportContext,
    command: &str,
    args: Value,
) -> CommandRequest {
    CommandRequest {
        protocol_version: COMMAND_PROTOCOL_VERSION,
        request_id: crate::types::new_id(),
        command: command.into(),
        command_version: 1,
        args,
        session: context.session.clone(),
        project: context.project.clone(),
        flow: context.flow.clone(),
        actor: context.actor.clone(),
        entry: context.entry,
        mode: CommandExecutionMode::Execute,
        output_format: CommandOutputFormat::Json,
    }
}
struct Audit {
    store: Arc<Store>,
}
#[async_trait::async_trait]
impl CommandAuditSink for Audit {
    async fn record(&self, record: CommandAuditRecord) -> Result<()> {
        FsDb::open(self.store.root())?.put_durable("instruction_audit", &record.event_id, &record)
    }
}
struct Handler {
    store: Arc<Store>,
    tools: Arc<ToolGateway>,
    authority: super::authority::Authority,
    limits: crate::config::InstructionMemoryLimits,
    frozen_source: crate::types::LearningSourceScope,
    delivery: parking_lot::Mutex<Option<service::ViewDelivery>>,
}
impl Handler {
    fn source_current(&self) -> Result<()> {
        // 只比较入口冻结证明；A->B->A也不能给旧派发补签新代际。
        let original = crate::skill_selection::check_source(&self.store, &self.frozen_source)?;
        self.authority.check_current_source(&self.store, &original)
    }
    fn check_current(&self, current: &CommandCurrentCheck<'_>) -> Result<()> {
        current_authority(current)?;
        self.source_current()
    }
    fn run(&self, request: &CommandRequest, current: &CommandCurrentCheck<'_>) -> Result<Value> {
        self.check_current(current)?;
        let authority = &self.authority;
        let value = match request.command.as_str() {
            "instructions.list" | "instructions.history" => service::view(
                &self.store,
                &authority.session,
                &authority.project,
                request.command == "instructions.history",
            ),
            "instructions.control" => {
                let body: ControlRequest = serde_json::from_value(request.args.clone())?;
                let store = InstructionStore::open(&self.store)?;
                ensure!(
                    store.read(&authority.session, &authority.project)?.revision
                        == body.expected_revision,
                    InstructionConflict
                );
                let manual = if let InstructionControl::Revise { text, .. } = &body.command {
                    ensure!(
                        !text.trim().is_empty()
                            && text.chars().count() <= self.limits.max_entry_chars,
                        "修订文本超限"
                    );
                    Some(super::model::revision_source(&authority.session, text))
                } else {
                    None
                };
                let state = store.control_checked(
                    authority,
                    &body,
                    |state| {
                        self.check_current(current)?;
                        state.verify_sources(
                            &self.store.instruction_messages(&authority.session)?,
                        )?;
                        let head = service::input_head(&self.store, &authority.session)?;
                        self.check_current(current)?;
                        Ok(head)
                    },
                    manual.as_ref(),
                    &self.limits,
                    |message| {
                        // 此回调之前若已写admission，失败由store保留commit_unconfirmed；
                        // 不把部分耐久操作改称“管理员撤权所以什么都没发生”。
                        self.check_current(current)?;
                        self.store.append_instruction_revision_checked(
                            message,
                            authority,
                            &|| self.check_current(current),
                        )?;
                        self.check_current(current)
                    },
                    &|| self.check_current(current),
                )?;
                self.tools.emit_and_persist(crate::types::CoreEvent {
                    kind: "instructions.updated".into(),
                    session_id: authority.session.clone(),
                    payload: json!({"revision":state.revision,"action":"user_control"}),
                });
                service::view(&self.store, &authority.session, &authority.project, true)
                    .context(DeliveryUnconfirmed)
            }
            _ => anyhow::bail!("不是会话指令命令"),
        }?;
        let proof = service::ViewDelivery::capture(
            &self.store,
            &authority.session,
            &authority.project,
            &value,
            request.command != "instructions.list",
        )
        .context(DeliveryUnconfirmed)?;
        proof
            .check(&self.store, authority)
            .context(DeliveryUnconfirmed)?;
        *self.delivery.lock() = Some(proof);
        Ok(value)
    }
}
#[async_trait::async_trait]
impl CommandHandler for Handler {
    async fn execute(
        &self,
        request: &CommandRequest,
    ) -> std::result::Result<CommandExecution, CommandError> {
        if request.entry == CommandEntry::Chat {
            return Err(authority_error());
        }
        self.execute_checked(request, &|| Ok(())).await
    }
    async fn execute_checked(
        &self,
        request: &CommandRequest,
        current: &CommandCurrentCheck<'_>,
    ) -> std::result::Result<CommandExecution, CommandError> {
        current()?;
        self.run(request, current).map(CommandExecution::succeeded).map_err(|error| {
            if error.is::<InstructionCommitUnconfirmed>() {
                return CommandError { category: CommandErrorCategory::Unavailable, message: crate::tools::redact_str(&error.to_string()),
                    details: Some(json!({"code":"instruction_commit_unconfirmed","actionMayHaveCompleted":true,"replayAllowed":false,"retryAutomatically":false})) };
            }
            if error.is::<DeliveryUnconfirmed>() { return delivery_error(request.command == "instructions.control"); }
            if error.is::<AuthorityRevoked>() { return authority_error(); }
            CommandError { category: if error.is::<InstructionConflict>() { CommandErrorCategory::Conflict } else { CommandErrorCategory::InvalidArgs },
                message: crate::tools::redact_str(&error.to_string()), details: Some(json!({"retryAutomatically":false,"replayAllowed":false,
                    "code":if error.is::<InstructionConflict>() { "instruction_revision_conflict" } else { "instruction_invalid" }})) }
        })
    }
}
async fn dispatch_guarded(
    service: CommandService,
    handler: Arc<Handler>,
    request: CommandRequest,
    context: &CommandTransportContext,
    current: &CommandCurrentCheck<'_>,
) -> CommandResult {
    let preview =
        request.mode == CommandExecutionMode::Preview && request.command == "instructions.control";
    let mutation = request.command == "instructions.control" && !preview;
    let checked = || {
        current()?;
        handler.source_current().map_err(|_| CommandError { category: CommandErrorCategory::Forbidden,
            message: "指令命令原会话来源代际或私域变化，不能沿用旧派发".into(),
            details: Some(json!({"code":"command_source_changed","replayAllowed":false,"retryAutomatically":false})) })
    };
    let mut result = service.dispatch_checked(request, context, &checked).await;
    if result
        .events
        .iter()
        .any(|event| event.kind == "command.audit_completion_pending")
    {
        result.data = Value::Null;
        result.next_action = None;
        return result;
    }
    if result.ok {
        let valid = checked().is_ok()
            && (preview
                || (handler.tools.validate_context_policy_current().is_ok()
                    && handler.delivery.lock().as_ref().is_some_and(|proof| {
                        proof.check(&handler.store, &handler.authority).is_ok()
                    })));
        if !valid {
            result.ok = false;
            result.status = CommandStatus::Failed;
            result.data = Value::Null;
            result.next_action = None;
            result.error = Some(delivery_error(mutation));
        }
    }
    result
}
impl Core {
    fn instruction_commands(
        &self,
        context: &CommandTransportContext,
    ) -> Result<(CommandService, Arc<Handler>)> {
        let authority = super::authority::Authority::from_context(&self.store, context)?;
        let original = service::user_session(&self.store, &authority.project, &authority.session)?;
        let frozen_source = crate::skill_selection::freeze_source(&self.store, &original)?;
        authority.check_current_source(&self.store, &original)?;
        let mut service = CommandService::builtin(Arc::new(Audit {
            store: self.store.clone(),
        }))?;
        let handler = Arc::new(Handler {
            store: self.store.clone(),
            tools: self.orchestrator().tools.clone(),
            authority,
            limits: self.config().experiments.instruction_memory_limits.clone(),
            frozen_source,
            delivery: Default::default(),
        });
        for name in COMMANDS {
            service
                .register_handler(name, handler.clone())
                .map_err(|error| anyhow::anyhow!("{}", error.message))?;
        }
        Ok((service, handler))
    }
    pub fn instruction_memory_directory(
        &self,
        context: &CommandTransportContext,
    ) -> Result<CommandDirectorySnapshot> {
        let mut directory = self
            .instruction_commands(context)?
            .0
            .directory(context, None, false);
        directory
            .entries
            .retain(|entry| COMMANDS.contains(&entry.descriptor.name.as_str()));
        Ok(directory)
    }
    pub async fn execute_instruction_command(
        &self,
        request: CommandRequest,
        context: &CommandTransportContext,
    ) -> CommandResult {
        if context.entry == CommandEntry::Chat {
            let error = authority_error();
            return CommandResult::failure(&request, error.category, error.message, error.details);
        }
        self.execute_instruction_command_guarded(request, context, &|| Ok(()))
            .await
    }
    pub async fn execute_instruction_command_guarded(
        &self,
        request: CommandRequest,
        context: &CommandTransportContext,
        check: &(dyn Fn() -> Result<()> + Send + Sync),
    ) -> CommandResult {
        let current = || check().map_err(|_| authority_error());
        if let Err(error) = current() {
            return CommandResult::failure(&request, error.category, error.message, error.details);
        }
        if !COMMANDS.contains(&request.command.as_str()) {
            return CommandResult::failure(
                &request,
                CommandErrorCategory::Unsupported,
                "不是会话指令命令",
                None,
            );
        }
        match self.instruction_commands(context) {
            Ok((service, handler)) => {
                dispatch_guarded(service, handler, request, context, &current).await
            }
            Err(error) => CommandResult::failure(
                &request,
                CommandErrorCategory::Forbidden,
                crate::tools::redact_str(&error.to_string()),
                Some(json!({"retryAutomatically":false})),
            ),
        }
    }
    pub async fn dispatch_instruction(
        &self,
        context: &CommandTransportContext,
        command: &str,
        args: Value,
    ) -> CommandResult {
        self.execute_instruction_command(command_request(context, command, args), context)
            .await
    }
    pub async fn dispatch_instruction_guarded(
        &self,
        context: &CommandTransportContext,
        command: &str,
        args: Value,
        check: &(dyn Fn() -> Result<()> + Send + Sync),
    ) -> CommandResult {
        self.execute_instruction_command_guarded(
            command_request(context, command, args),
            context,
            check,
        )
        .await
    }
    pub async fn instruction_command(
        &self,
        context: &CommandTransportContext,
        input: &str,
    ) -> Result<String> {
        ensure!(
            context.entry != CommandEntry::Chat,
            "聊天指令命令必须使用本次派发的当前管理权回调"
        );
        self.instruction_command_guarded(context, input, &|| Ok(()))
            .await
    }
    pub async fn instruction_command_guarded(
        &self,
        context: &CommandTransportContext,
        input: &str,
        check: &(dyn Fn() -> Result<()> + Send + Sync),
    ) -> Result<String> {
        check()?;
        ensure!(input.len() <= 16 * 1024, "会话指令命令超限");
        let input = input.trim();
        if input.is_empty() || input == "help" {
            return Ok(HELP.into());
        }
        let (action, rest) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
        let rest = rest.trim();
        let args = match action {
            "list" | "history" => {
                ensure!(rest.is_empty(), "只读查询不接受附加参数");
                json!({})
            }
            "control" => serde_json::to_value(serde_json::from_str::<ControlRequest>(rest)?)?,
            _ => anyhow::bail!("{HELP}"),
        };
        let result = self
            .dispatch_instruction_guarded(context, &format!("instructions.{action}"), args, check)
            .await;
        ensure!(
            result.ok
                && !result
                    .events
                    .iter()
                    .any(|event| event.kind == "command.audit_completion_pending"),
            "{}；先显式重读核验，不重发",
            serde_json::to_string(&result)?
        );
        Ok(serde_json::to_string_pretty(&result)?)
    }
    /// 只供已认证宿主入口，不暴露给模型工具；scope仍由原入口决定。
    pub async fn chat_user_input(
        &self,
        context: &CommandTransportContext,
        text: &str,
        scope: ToolScope,
        agent: Option<&str>,
    ) -> Result<()> {
        if !self.config().experiments.instruction_memory {
            return match agent {
                Some(agent) => {
                    self.chat_with_agent(
                        context.session.as_deref().context("缺少原会话")?,
                        agent,
                        text,
                    )
                    .await
                }
                None => {
                    self.chat_scoped_origin(
                        context.session.as_deref().context("缺少原会话")?,
                        text,
                        scope,
                        None,
                    )
                    .await
                }
            };
        }
        let session = context.session.as_deref().context("缺少原会话")?;
        with_input_authority(&self.store, context, text, async {
            match agent {
                Some(agent) => self.chat_with_agent(session, agent, text).await,
                None => self.chat_scoped(session, text, scope).await,
            }
        })
        .await?
    }
    pub fn admit_user_steering(
        &self,
        context: &CommandTransportContext,
        text: &str,
        source: Option<&str>,
    ) -> Result<crate::SteeringAdmission> {
        let session = context.session.as_deref().context("缺少原会话")?;
        if !self.config().experiments.instruction_memory {
            return self.admit_steering(session, text, source);
        }
        super::authority::with_sync_authority(&self.store, context, text, || {
            self.admit_steering(session, text, source)
        })?
    }
    pub fn local_instruction_context(
        &self,
        session: &str,
        entry: CommandEntry,
    ) -> Result<CommandTransportContext> {
        ensure!(
            matches!(entry, CommandEntry::Cli | CommandEntry::Tui),
            "本地用户身份不能用于其他传输入口"
        );
        let project = self
            .store
            .get_session(session)?
            .context("原会话不存在")?
            .workspace
            .context("原会话缺少冻结项目")?;
        Ok(CommandTransportContext {
            entry,
            actor: CommandActor {
                id: "local-console".into(),
                kind: CommandActorKind::User,
                roles: vec!["owner".into(), "admin".into()],
            },
            authenticated: true,
            session: Some(session.into()),
            project: Some(project),
            flow: None,
            capabilities: Vec::new(),
        })
    }
    pub async fn chat_local_user(
        &self,
        session: &str,
        text: &str,
        entry: CommandEntry,
    ) -> Result<()> {
        if !self.config().experiments.instruction_memory {
            return self.chat(session, text).await;
        }
        self.chat_user_input(
            &self.local_instruction_context(session, entry)?,
            text,
            ToolScope::Computer,
            None,
        )
        .await
    }
    pub fn admit_local_user_steering(
        &self,
        session: &str,
        text: &str,
        entry: CommandEntry,
        source: Option<&str>,
    ) -> Result<crate::SteeringAdmission> {
        if !self.config().experiments.instruction_memory {
            return self.admit_steering(session, text, source);
        }
        self.admit_user_steering(
            &self.local_instruction_context(session, entry)?,
            text,
            source,
        )
    }
}

#[cfg(test)]
#[path = "command_authority_tests.rs"]
mod command_authority_tests;
