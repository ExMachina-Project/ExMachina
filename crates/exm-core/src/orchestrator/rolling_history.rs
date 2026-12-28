use super::{AgentDefinition, Orchestrator};
use crate::compaction::{CompactParams, RollingHistory};
use crate::model_routing::ModelPurpose;

impl Orchestrator {
    pub(super) fn compact_params(&self, window: Option<u64>, direct: bool) -> CompactParams {
        let base = if direct {
            CompactParams::direct()
        } else {
            CompactParams::default()
        };
        let ratio = self.tools.context_budget_ratio();
        let cfg = self.config_snapshot.read();
        CompactParams {
            sliding: cfg.experiments.sliding_context_window,
            trigger_ratio: cfg.compaction.trigger_ratio,
            budget_chars: window.map(|window| {
                ((window as f64 * ratio).floor() as usize)
                    .saturating_mul(crate::budget::CHARS_PER_TOKEN)
            }),
            ..base
        }
    }

    pub(super) fn rolling_history(
        &self,
        session: &str,
        params: CompactParams,
        directed: Option<&str>,
        target: Option<&crate::provider::CompactionCandidate>,
    ) -> anyhow::Result<RollingHistory> {
        self.tools.validate_context_policy_current()?;
        let allowed = !self
            .tools
            .context_source_disabled(session, crate::context_files::SourceKind::Retrieval);
        let policy = target.map(|target| crate::compaction::trigger::BusinessPolicy {
            target,
            budget_ratio: self.tools.context_budget_ratio(),
        });
        RollingHistory::read_for(&self.store, session, params, allowed, directed, policy)
    }

    pub(super) async fn compact_for_agent(
        &self,
        def: &AgentDefinition,
        session: &str,
        params: CompactParams,
        directed: bool,
        target: &crate::provider::CompactionCandidate,
    ) -> anyhow::Result<RollingHistory> {
        let mut history = self.rolling_history(
            session,
            params,
            directed.then_some(def.identifier.as_str()),
            Some(target),
        )?;
        self.apply_rolling_summary(def, session, &mut history)
            .await?;
        Ok(history)
    }

    pub(super) async fn apply_rolling_summary(
        &self,
        def: &AgentDefinition,
        session: &str,
        history: &mut RollingHistory,
    ) -> anyhow::Result<()> {
        if !history.needs_summary() {
            return Ok(());
        }
        let target = self.resolve_agent_model(
            def,
            ModelPurpose::Summary,
            "压缩旧对话，保留目标、事实与未完成事项",
            session,
            None,
        );
        let response = history
            .request_checked(&self.tools, session, "", target)
            .await?;
        history.publish_response(&self.store, session, response)
    }
}

impl RollingHistory {
    /// 路由和请求都在原轮次栅栏内执行。模型已返回时先确认实际用量，再检查是否仍能发布。
    pub(crate) async fn request_checked(
        &self,
        tools: &crate::tools::ToolGateway,
        session: &str,
        note: &str,
        resolve: impl std::future::Future<
            Output = anyhow::Result<(
                String,
                std::sync::Arc<dyn crate::provider::LlmProvider>,
                String,
            )>,
        >,
    ) -> anyhow::Result<Option<crate::provider::ChatResponse>> {
        let fence = crate::round_trace::ModelRequestFence::capture(session);
        let validate = || -> anyhow::Result<()> {
            fence.check()?;
            tools.validate_context_policy_current()?;
            anyhow::ensure!(
                !tools
                    .context_source_disabled(session, crate::context_files::SourceKind::Retrieval),
                "会话摘要来源已禁用"
            );
            Ok(())
        };
        validate()?;
        let (profile, provider, model) = resolve.await?;
        validate()?;
        let request = self.request_with_note(&model, note);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
        let response = if crate::peer::current().is_some() {
            Ok(crate::peer::chat_checked(provider.as_ref(), request, validate).await?)
        } else {
            tokio::select! {
                biased;
                response = crate::provider::chat_single_attempt_checked(provider.as_ref(), request, deadline, 1024 * 1024, validate) => response,
                _ = crate::round_trace::wait_for_cancel(fence.cancellation()) => anyhow::bail!("原摘要请求已停止"),
            }
        };
        let response = crate::compaction::summary_response(response)?;
        if let Some(response) = &response {
            let reference = if profile.is_empty() {
                model
            } else {
                format!("{profile}/{model}")
            };
            tools.record_model_response_usage(
                session,
                response.prompt_tokens,
                response.completion_tokens,
                &reference,
            )?;
        }
        validate()?;
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "原摘要请求已超时，费用可能未知"
        );
        Ok(response)
    }
}

#[cfg(test)]
mod tests;
