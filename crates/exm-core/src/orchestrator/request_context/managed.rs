//! 受管请求只发送原候选一次。费用与授权的复核仍在各入口原有的发送和交付边界。
use super::*;
use crate::{
    config::ExperimentsConfig,
    context_pruning::request::ProjectedRequest,
    instruction_memory::service::{self, ProtectedRequest},
    provider::ModelChain,
};

pub(crate) struct ManagedRequest {
    pub(crate) messages: Vec<ChatMessage>,
    pub(crate) output: u32,
    instructions: Option<ProtectedRequest>,
    projection: Option<ProjectedRequest>,
}

impl ManagedRequest {
    pub(crate) fn validate(&self, tools: &ToolGateway) -> Result<()> {
        if let Some(request) = &self.instructions {
            tools.validate_instruction_request(request)?;
        }
        if let Some(request) = &self.projection {
            tools.validate_context_request(request)?;
        }
        Ok(())
    }
}

impl RequestContext {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn prepare_managed(
        &mut self,
        host: Option<&Orchestrator>,
        gateway: &ToolGateway,
        agent: Option<&str>,
        session: &str,
        chain: &ModelChain,
        messages: &[ChatMessage],
        tools: &[ToolSpec],
        experiments: &ExperimentsConfig,
    ) -> Result<ManagedRequest> {
        gateway.validate_context_policy_current()?;
        let candidate = chain
            .candidates
            .first()
            .context("受管模型请求缺少明确候选")?;
        let target = host
            .map(|host| host.model_pool.compaction_candidate(candidate))
            .transpose()?;
        let projection_limit = if experiments.context_pruning {
            let limit = host
                .context("片段投影模型路由未装配")?
                .pruning_budget(chain)
                .context("剔除模式缺少明确的候选模型窗口，未发送业务请求")?;
            Some(self.explicit_limit.map_or(limit, |bound| bound.min(limit)))
        } else {
            None
        };
        if experiments.instruction_memory {
            let host = host.context("指令保护路由未装配，未发送缺约束请求")?;
            ensure!(
                target.as_ref().and_then(|t| t.context_window).is_some(),
                "指令保护缺少明确的候选模型窗口，未发送缺约束请求"
            );
            let def = host
                .routing_agent(agent.context("指令请求缺少宿主智能体身份")?)
                .context("指令请求智能体已撤下")?;
            host.maintain_instructions(&def, session).await?;
        }
        let mut instructions = None;
        let mut inject = |messages: Vec<ChatMessage>| -> Result<Vec<ChatMessage>> {
            if !experiments.instruction_memory {
                return Ok(messages);
            }
            let mut request = service::protect(
                &gateway.store,
                session,
                &messages,
                &experiments.instruction_memory_limits,
            )?;
            let protected = std::mem::take(&mut request.messages);
            instructions = Some(request);
            Ok(protected)
        };
        let (messages, output, projection) = if let Some(limit) = projection_limit {
            // 剔除模式不能在投影之外截断 keep、固定、人工恢复或保护内容。
            let host = host.context("片段投影模型路由未装配")?;
            let rendered = inject(self.render(messages)?)?;
            let mut request = host
                .project_wire(
                    agent.context("片段请求缺少执行智能体身份")?,
                    session,
                    &rendered,
                    tools,
                    Some(limit),
                    Some(self),
                )
                .await?;
            (
                std::mem::take(&mut request.messages),
                OUTPUT_RESERVE,
                Some(request),
            )
        } else {
            let prepared = self
                .prepare_with(host, gateway, session, candidate, messages, tools, inject)
                .await?;
            let output = prepared
                .output
                .unwrap_or(OUTPUT_RESERVE)
                .min(OUTPUT_RESERVE);
            if experiments.instruction_memory {
                host.context("指令请求失去原模型池")?
                    .check_instruction_budget(session, &prepared.messages, tools, output)?;
            }
            (prepared.messages, output, None)
        };
        validate_batches(&messages)?;
        ensure!(output > 0, BudgetBlocked);
        Ok(ManagedRequest {
            messages,
            output,
            instructions,
            projection,
        })
    }
}
