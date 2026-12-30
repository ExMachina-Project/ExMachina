//! 所有用户入口共用CommandService：可信transport身份、scope、耐久审计和领域CAS。
use super::*;
use crate::{
    command::*, command_service::*, fsdb::FsDb, store::Store, tools::ToolGateway, types::*, Core,
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::sync::Arc;

const COMMANDS: [&str; 4] = ["peer.list", "peer.show", "peer.control", "peer.recover"];
#[derive(Debug, thiserror::Error)]
#[error("平级命令原操作者已失去当前管理权；成员资格或原admin快照不能代替控制权")]
struct AuthorityRevoked;
#[derive(Debug, thiserror::Error)]
#[error("平级控制已耐久且取消已传播，后续正文交付未确认")]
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
        message: "peer_delivery_unconfirmed：领域动作返回后原操作者失权或来源/响应变化，旧正文未交付；显式重读，不重放".into(),
        details: Some(json!({"code":"peer_delivery_unconfirmed","deliveryUnconfirmed":true,"actionMayHaveCompleted":mutation,
            "replayAllowed":false,"retryAutomatically":false})) }
}
fn command_request(
    context: &CommandTransportContext,
    command: &str,
    args: Value,
) -> CommandRequest {
    CommandRequest {
        protocol_version: COMMAND_PROTOCOL_VERSION,
        request_id: new_id(),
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
struct PeerAudit {
    store: Arc<Store>,
}
#[async_trait::async_trait]
impl CommandAuditSink for PeerAudit {
    async fn record(&self, record: CommandAuditRecord) -> Result<()> {
        FsDb::open(self.store.root())?.put_durable("peer_command_audit", &record.event_id, &record)
    }
}
struct PeerHandler {
    store: Arc<Store>,
    tools: Arc<ToolGateway>,
    session: String,
    workspace: String,
    frozen_source: LearningSourceScope,
    instruction_authority: Option<crate::instruction_memory::authority::Authority>,
}
fn failure(error: anyhow::Error) -> CommandError {
    let (category, code) = if error.is::<PeerCommitUnconfirmed>() {
        (CommandErrorCategory::Unavailable, "peer_commit_unconfirmed")
    } else if error.is::<DeliveryUnconfirmed>() {
        return delivery_error(true);
    } else if error.is::<PeerNotFound>() {
        (CommandErrorCategory::NotFound, "peer_not_found")
    } else if error.is::<PeerConflict>() {
        (CommandErrorCategory::Conflict, "peer_revision_conflict")
    } else if error.is::<AuthorityRevoked>() {
        return authority_error();
    } else {
        (CommandErrorCategory::InvalidArgs, "peer_invalid")
    };
    CommandError {
        category,
        message: crate::tools::redact_str(&error.to_string()),
        details: Some(json!({"code":code,"retryAutomatically":false,
        "replayAllowed":false,"actionMayHaveCompleted":error.is::<PeerCommitUnconfirmed>()})),
    }
}
pub(super) fn user_session(store: &Store, workspace: &str, session_id: &str) -> Result<Session> {
    ensure!(current().is_none(), "成员模型不能调用用户裁决服务");
    let project = crate::workspace::pinned(workspace)?;
    let session = store.get_session(session_id)?.ok_or(PeerNotFound)?;
    if session.group_type != GroupType::Peer
        || (session.parent_session.is_some() && session.parent_upto.is_none())
        || session.workspace.as_deref() != Some(project.to_string_lossy().as_ref())
    {
        return Err(PeerNotFound.into());
    }
    Ok(session)
}
impl PeerHandler {
    fn source_current(&self) -> Result<()> {
        let original = crate::skill_selection::check_source(&self.store, &self.frozen_source)?;
        user_session(&self.store, &self.workspace, &self.session)?;
        if let Some(authority) = &self.instruction_authority {
            authority.check_current_source(&self.store, &original)?;
        }
        Ok(())
    }
    fn execute_sync(
        &self,
        request: &CommandRequest,
        current: &CommandCurrentCheck<'_>,
    ) -> Result<Value> {
        let check = || {
            current_authority(current)?;
            self.source_current()
        };
        check()?;
        let service = PeerStore::open(self.store.clone())?;
        let run_id = || {
            request
                .args
                .get("runId")
                .and_then(Value::as_str)
                .context("必须明确runId")
        };
        let revision = || {
            request
                .args
                .get("expectedRevision")
                .and_then(Value::as_u64)
                .context("必须提供原revision安全整数")
        };
        let run = match request.command.as_str() {
            "peer.list" => {
                return Ok(serde_json::to_value(
                    service
                        .list(&self.session)?
                        .iter()
                        .map(PeerRun::summary)
                        .collect::<Vec<_>>(),
                )?)
            }
            "peer.show" => {
                return Ok(serde_json::to_value(
                    service.view(&self.session, run_id()?)?,
                )?)
            }
            "peer.control" => {
                let command = serde_json::from_value(
                    request
                        .args
                        .get("command")
                        .cloned()
                        .context("缺少command")?,
                )?;
                let request_body = PeerControlRequest {
                    expected_revision: revision()?,
                    command,
                };
                if matches!(
                    &request_body.command,
                    PeerControlCommand::VerifyProjectWrite { .. }
                ) {
                    service.verify_project_write_checked(
                        &self.session,
                        run_id()?,
                        &request_body,
                        &request.actor.id,
                        &check,
                    )?
                } else if let (
                    Some(authority),
                    PeerControlCommand::AcceptTask {
                        expected_task_revision,
                        ..
                    },
                ) = (&self.instruction_authority, &request_body.command)
                {
                    let ledger = crate::instruction_memory::InstructionStore::open(&self.store)?;
                    let mode = ledger.mode()?;
                    let (state, _) =
                        crate::instruction_memory::service::snapshot(&self.store, &self.session)?;
                    let receipt =
                        (mode.enabled && state.generation == mode.generation && !state.closed)
                            .then(|| PeerTaskAcceptance {
                                actor: authority.actor.clone(),
                                instruction_revision: state.revision,
                                task_revision: expected_task_revision.saturating_add(1),
                            });
                    service.control_with_instruction_acceptance_checked(
                        &self.session,
                        run_id()?,
                        &request_body,
                        receipt,
                        &check,
                    )?
                } else {
                    service.control_checked(&self.session, run_id()?, &request_body, &check)?
                }
            }
            "peer.recover" => {
                service.recover_checked(&self.session, run_id()?, revision()?, &check)?
            }
            _ => anyhow::bail!("不是平级用户命令"),
        };
        for member in run.instances.values().filter(|member| {
            request.command == "peer.recover"
                || matches!(
                    member.status,
                    PeerInstanceStatus::Stopped | PeerInstanceStatus::Interrupted
                )
        }) {
            crate::round_trace::request_cancel(&member.evidence_session);
            self.tools
                .cancel_pending_approvals_for_session(&member.evidence_session);
            self.tools
                .cancel_background_session(&member.evidence_session);
            self.tools.cancel_spawn_children(&member.evidence_session);
            self.tools.mcp().close_session(&member.evidence_session);
        }
        self.tools.emit_and_persist(CoreEvent {
            kind: "peer.updated".into(),
            session_id: self.session.clone(),
            payload: json!({"runId":run.id,"revision":run.revision,"action":request.command}),
        });
        serde_json::to_value(
            service
                .view(&self.session, &run.id)
                .context(DeliveryUnconfirmed)?,
        )
        .context(DeliveryUnconfirmed)
    }
}
#[async_trait::async_trait]
impl CommandHandler for PeerHandler {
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
        self.execute_sync(request, current)
            .map(CommandExecution::succeeded)
            .map_err(failure)
    }
}
async fn dispatch_guarded(
    service: CommandService,
    handler: Arc<PeerHandler>,
    request: CommandRequest,
    context: &CommandTransportContext,
    current: &CommandCurrentCheck<'_>,
) -> CommandResult {
    let mutation = matches!(request.command.as_str(), "peer.control" | "peer.recover")
        && request.mode != CommandExecutionMode::Preview;
    let checked = || {
        current()?;
        handler.source_current().map_err(|_| CommandError { category: CommandErrorCategory::Forbidden,
            message: "平级命令原会话来源代际或私域变化，不能沿用旧派发".into(),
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
    // 原执行错误（特别是commit_unconfirmed）优先；角色变化只拒绝交付正文，
    // 不能反转已经耐久的stop/recover/核验，也不阻止后续传播已落账取消。
    if result.ok && checked().is_err() {
        result.ok = false;
        result.status = CommandStatus::Failed;
        result.data = Value::Null;
        result.next_action = None;
        result.error = Some(delivery_error(mutation));
    }
    result
}
impl Core {
    fn peer_command_service(
        &self,
        context: &CommandTransportContext,
    ) -> Result<(CommandService, Arc<PeerHandler>)> {
        ensure!(
            context.authenticated
                && context.actor.kind == CommandActorKind::User
                && context
                    .actor
                    .roles
                    .iter()
                    .any(|role| matches!(role.as_str(), "admin" | "owner")),
            "平级用户命令需要可信管理员身份"
        );
        let session = context.session.clone().context("缺少原会话")?;
        let workspace = context.project.clone().context("缺少原项目")?;
        let original = user_session(&self.store, &workspace, &session)?;
        let frozen_source = crate::skill_selection::freeze_source(&self.store, &original)?;
        let mut service = CommandService::builtin(Arc::new(PeerAudit {
            store: self.store.clone(),
        }))?;
        let instruction_authority = if self.config().experiments.instruction_memory {
            Some(
                crate::instruction_memory::authority::Authority::from_context(
                    &self.store,
                    context,
                )?,
            )
        } else {
            None
        };
        let handler = Arc::new(PeerHandler {
            store: self.store.clone(),
            tools: self.orchestrator().tools.clone(),
            session,
            workspace,
            frozen_source,
            instruction_authority,
        });
        for command in COMMANDS {
            service
                .register_handler(command, handler.clone())
                .map_err(|error| anyhow::anyhow!("{}", error.message))?;
        }
        Ok((service, handler))
    }
    pub fn peer_command_directory(
        &self,
        context: &CommandTransportContext,
    ) -> Result<CommandDirectorySnapshot> {
        let mut directory = self
            .peer_command_service(context)?
            .0
            .directory(context, None, false);
        directory
            .entries
            .retain(|entry| COMMANDS.contains(&entry.descriptor.name.as_str()));
        Ok(directory)
    }
    pub async fn execute_peer_command(
        &self,
        request: CommandRequest,
        context: &CommandTransportContext,
    ) -> CommandResult {
        if context.entry == CommandEntry::Chat {
            let error = authority_error();
            return CommandResult::failure(&request, error.category, error.message, error.details);
        }
        self.execute_peer_command_guarded(request, context, &|| Ok(()))
            .await
    }
    pub async fn execute_peer_command_guarded(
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
                "不是平级用户命令",
                None,
            );
        }
        match self.peer_command_service(context) {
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
    /// 适配器先认证并构造context；不能从命令原文读取actor、项目或原会话。
    pub async fn dispatch_peer_action(
        &self,
        context: &CommandTransportContext,
        command: &str,
        args: Value,
    ) -> CommandResult {
        self.execute_peer_command(command_request(context, command, args), context)
            .await
    }
    pub async fn dispatch_peer_action_guarded(
        &self,
        context: &CommandTransportContext,
        command: &str,
        args: Value,
        check: &(dyn Fn() -> Result<()> + Send + Sync),
    ) -> CommandResult {
        self.execute_peer_command_guarded(command_request(context, command, args), context, check)
            .await
    }
    pub async fn peer_command(
        &self,
        context: &CommandTransportContext,
        input: &str,
    ) -> Result<String> {
        ensure!(
            context.entry != CommandEntry::Chat,
            "聊天平级命令必须使用本次派发的当前管理权回调"
        );
        self.peer_command_guarded(context, input, &|| Ok(())).await
    }
    pub async fn peer_command_guarded(
        &self,
        context: &CommandTransportContext,
        input: &str,
        check: &(dyn Fn() -> Result<()> + Send + Sync),
    ) -> Result<String> {
        check()?;
        ensure!(input.len() <= 16_384, "peer命令超过16KiB");
        let input = input.trim();
        if input.is_empty() || input == "help" {
            return Ok(PEER_HELP.into());
        }
        let (action, rest) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
        let rest = rest.trim();
        let args = match action {
            "list" => {
                ensure!(rest.is_empty(), "list不接受其他参数");
                json!({})
            }
            "show" => json!({"runId":rest}),
            "control" => {
                let (run, body) = rest
                    .split_once(char::is_whitespace)
                    .context("control须提供runId及JSON")?;
                let request: PeerControlRequest = serde_json::from_str(body.trim())?;
                json!({"runId":run,"expectedRevision":request.expected_revision,"command":request.command})
            }
            "recover" => {
                let (run, revision) = rest
                    .split_once(char::is_whitespace)
                    .context("recover须提供runId及原revision")?;
                json!({"runId":run,"expectedRevision":revision.trim().parse::<u64>()?})
            }
            _ => anyhow::bail!("未知peer子命令；{PEER_HELP}"),
        };
        let result = self
            .dispatch_peer_action_guarded(context, &format!("peer.{action}"), args, check)
            .await;
        if !result.ok
            || result
                .events
                .iter()
                .any(|event| event.kind == "command.audit_completion_pending")
        {
            anyhow::bail!(
                "{}；不自动重放，请显式重读核验",
                serde_json::to_string(&result)?
            );
        }
        Ok(serde_json::to_string_pretty(&result)?)
    }
}

#[cfg(test)]
#[path = "command_authority_tests.rs"]
mod command_authority_tests;
