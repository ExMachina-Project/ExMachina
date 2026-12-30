use super::*;
use crate::{command::*, command_service::*, fsdb::FsDb, store::Store, tools::ToolGateway, Core};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::sync::Arc;

const COMMANDS: [&str; 3] = [
    "context.prune.list",
    "context.prune.show",
    "context.prune.control",
];
#[derive(Debug, thiserror::Error)]
#[error("片段命令原操作者已失去当前管理权；未新增授权或自动重放")]
struct AuthorityRevoked;
#[derive(Debug, thiserror::Error)]
#[error("片段领域结果已准备或控制已耐久，后续正文交付未确认")]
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
        message: "context_prune_delivery_unconfirmed：无法核验原来源或响应状态，正文未交付；请显式重读，不重放原操作".into(),
        details: Some(json!({"code":"context_prune_delivery_unconfirmed","deliveryUnconfirmed":true,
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
        FsDb::open(self.store.root())?.put_durable("context_prune_audit", &record.event_id, &record)
    }
}
struct Handler {
    store: Arc<Store>,
    tools: Arc<ToolGateway>,
    session: String,
    workspace: String,
    enabled: bool,
    source_version: String,
    delivery: parking_lot::Mutex<Option<service::ViewDelivery>>,
}
impl Handler {
    fn source_current(&self) -> Result<()> {
        service::user_session(&self.store, &self.workspace, &self.session)?;
        ensure!(
            super::request::source_version(&self.store, &self.session)? == self.source_version,
            "片段命令原来源代际或正文变化，不复用旧派发"
        );
        Ok(())
    }
    fn execute_sync(
        &self,
        request: &CommandRequest,
        current: &CommandCurrentCheck<'_>,
    ) -> Result<Value> {
        current_authority(current)?;
        self.source_current()?;
        let value = match request.command.as_str() {
            "context.prune.list" => service::view(&self.store, &self.session, self.enabled, None),
            "context.prune.show" => service::view(
                &self.store,
                &self.session,
                self.enabled,
                Some(
                    request
                        .args
                        .get("fragmentId")
                        .and_then(Value::as_str)
                        .context("缺少原片段ID")?,
                ),
            ),
            "context.prune.control" => {
                ensure!(self.enabled, "片段投影实验已关闭，仅允许查看原文和审计");
                let body: ControlRequest = serde_json::from_value(request.args.clone())?;
                let catalog = service::catalog(&self.store, &self.session, false)?;
                let check = || {
                    current_authority(current)?;
                    self.tools.validate_context_policy_current()?;
                    self.source_current()
                };
                let state = ProjectionStore::open(&self.store)?.control_checked(
                    &catalog,
                    body.expected_revision,
                    &body.command,
                    &check,
                )?;
                self.tools.emit_and_persist(crate::types::CoreEvent { kind: "context.prune.updated".into(), session_id: self.session.clone(),
                    payload: json!({"revision":state.revision,"action":"user_control","enabled":self.enabled}) });
                service::view(&self.store, &self.session, self.enabled, None)
                    .context(DeliveryUnconfirmed)
            }
            _ => anyhow::bail!("不是片段用户命令"),
        }?;
        let proof = service::ViewDelivery::capture(&self.store, &self.session, &value)
            .context(DeliveryUnconfirmed)?;
        self.source_current().context(DeliveryUnconfirmed)?;
        proof
            .check(&self.store, &self.workspace, &self.session)
            .context(DeliveryUnconfirmed)?;
        *self.delivery.lock() = Some(proof);
        Ok(value)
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
        request.mode == CommandExecutionMode::Preview && request.command == "context.prune.control";
    let mutation = request.command == "context.prune.control" && !preview;
    let checked = || {
        current()?;
        handler.source_current().map_err(|_| CommandError { category: CommandErrorCategory::Forbidden,
            message: "片段命令原会话来源代际或正文变化，不能沿用旧派发".into(),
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
                        proof
                            .check(&handler.store, &handler.workspace, &handler.session)
                            .is_ok()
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
        self.execute_sync(request, current).map(CommandExecution::succeeded).map_err(|error| {
            if error.is::<PruneCommitUnconfirmed>() {
                return CommandError { category: CommandErrorCategory::Unavailable, message: crate::tools::redact_str(&error.to_string()),
                    details: Some(json!({"code":"context_prune_commit_unconfirmed","actionMayHaveCompleted":true,"replayAllowed":false,"retryAutomatically":false})) };
            }
            if error.is::<DeliveryUnconfirmed>() { return delivery_error(request.command == "context.prune.control"); }
            if error.is::<AuthorityRevoked>() { return authority_error(); }
            CommandError { category: if error.is::<PruneConflict>() { CommandErrorCategory::Conflict } else { CommandErrorCategory::InvalidArgs },
                message: crate::tools::redact_str(&error.to_string()), details: Some(json!({"retryAutomatically":false,"replayAllowed":false})) }
        })
    }
}
impl Core {
    fn context_pruning_commands(
        &self,
        context: &CommandTransportContext,
    ) -> Result<(CommandService, Arc<Handler>)> {
        ensure!(
            context.authenticated
                && context.actor.kind == CommandActorKind::User
                && context
                    .actor
                    .roles
                    .iter()
                    .any(|role| matches!(role.as_str(), "owner" | "admin")),
            "片段管理需要可信管理员身份"
        );
        let session = context.session.clone().context("缺少原会话")?;
        let workspace = context.project.clone().context("缺少原项目")?;
        service::user_session(&self.store, &workspace, &session)?;
        let mut service = CommandService::builtin(Arc::new(Audit {
            store: self.store.clone(),
        }))?;
        let source_version = super::request::source_version(&self.store, &session)?;
        let handler = Arc::new(Handler {
            store: self.store.clone(),
            tools: self.orchestrator().tools.clone(),
            session,
            workspace,
            enabled: self.config().experiments.context_pruning,
            source_version,
            delivery: Default::default(),
        });
        for command in COMMANDS {
            service
                .register_handler(command, handler.clone())
                .map_err(|error| anyhow::anyhow!("{}", error.message))?;
        }
        Ok((service, handler))
    }
    pub fn context_pruning_directory(
        &self,
        context: &CommandTransportContext,
    ) -> Result<CommandDirectorySnapshot> {
        let mut directory = self
            .context_pruning_commands(context)?
            .0
            .directory(context, None, false);
        directory
            .entries
            .retain(|entry| COMMANDS.contains(&entry.descriptor.name.as_str()));
        Ok(directory)
    }
    pub async fn execute_context_pruning_command(
        &self,
        request: CommandRequest,
        context: &CommandTransportContext,
    ) -> CommandResult {
        if context.entry == CommandEntry::Chat {
            let error = authority_error();
            return CommandResult::failure(&request, error.category, error.message, error.details);
        }
        self.execute_context_pruning_command_guarded(request, context, &|| Ok(()))
            .await
    }
    pub async fn execute_context_pruning_command_guarded(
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
                "不是片段命令",
                None,
            );
        }
        match self.context_pruning_commands(context) {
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
    pub async fn dispatch_context_pruning(
        &self,
        context: &CommandTransportContext,
        command: &str,
        args: Value,
    ) -> CommandResult {
        self.execute_context_pruning_command(command_request(context, command, args), context)
            .await
    }
    pub async fn dispatch_context_pruning_guarded(
        &self,
        context: &CommandTransportContext,
        command: &str,
        args: Value,
        check: &(dyn Fn() -> Result<()> + Send + Sync),
    ) -> CommandResult {
        self.execute_context_pruning_command_guarded(
            command_request(context, command, args),
            context,
            check,
        )
        .await
    }
    pub async fn context_pruning_command(
        &self,
        context: &CommandTransportContext,
        input: &str,
    ) -> Result<String> {
        ensure!(
            context.entry != CommandEntry::Chat,
            "聊天片段命令必须使用本次派发的当前管理权回调"
        );
        self.context_pruning_command_guarded(context, input, &|| Ok(()))
            .await
    }
    pub async fn context_pruning_command_guarded(
        &self,
        context: &CommandTransportContext,
        input: &str,
        check: &(dyn Fn() -> Result<()> + Send + Sync),
    ) -> Result<String> {
        check()?;
        ensure!(input.len() <= 16 * 1024, "片段命令超限");
        let input = input.trim();
        if input.is_empty() || input == "help" {
            return Ok(HELP.into());
        }
        let (action, rest) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
        let rest = rest.trim();
        let args = match action {
            "list" => {
                ensure!(rest.is_empty(), "list不接受附加参数");
                json!({})
            }
            "show" => json!({"fragmentId":rest}),
            "control" => serde_json::to_value(serde_json::from_str::<ControlRequest>(rest)?)?,
            _ => anyhow::bail!("{HELP}"),
        };
        let result = self
            .dispatch_context_pruning_guarded(
                context,
                &format!("context.prune.{action}"),
                args,
                check,
            )
            .await;
        ensure!(
            result.ok
                && !result
                    .events
                    .iter()
                    .any(|event| event.kind == "command.audit_completion_pending"),
            "{}；请显式重读核验，不重发",
            serde_json::to_string(&result)?
        );
        Ok(serde_json::to_string_pretty(&result)?)
    }
}

#[cfg(test)]
#[path = "command_authority_tests.rs"]
mod command_authority_tests;
