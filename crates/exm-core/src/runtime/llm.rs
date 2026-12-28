//! Shared engine adapter for ExMachina's provider candidate and stream loop.

use super::*;
use crate::orchestrator::request_context::RequestContext;
use exm_agent_core::{
    AgentEngine, AgentEngineConfig, AgentEngineError, AgentEngineEvent, CancellationToken,
    ModelCandidate,
};

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 共享引擎在独立task里收流；在那里接住已知回执，不能等宿主join后再记账。
/// 引擎将provider错误转成字符串，因此另保留宿主错误，禁止用量未知被当作
/// 普通端点错误而换候选。此适配器不提供第二条chat/重试路径。
struct AccountedStreamProvider {
    inner: Arc<dyn LlmProvider>,
    tools: Arc<crate::tools::ToolGateway>,
    trace: String,
    model_reference: String,
    fence: crate::round_trace::ModelRequestFence,
    deadline: Option<std::time::Instant>,
    output: Option<u32>,
    host_failure: Arc<parking_lot::Mutex<Option<anyhow::Error>>>,
    workers: Arc<crate::round_trace::ModelReceiptWorkers>,
}
#[async_trait::async_trait]
impl LlmProvider for AccountedStreamProvider {
    fn name(&self) -> &'static str {
        self.inner.name()
    }
    async fn chat(&self, _: ChatRequest) -> anyhow::Result<crate::provider::ChatResponse> {
        anyhow::bail!("流式记账适配器不提供隐式非流式回退")
    }
    async fn stream(
        &self,
        mut request: ChatRequest,
        deltas: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> anyhow::Result<crate::provider::ChatResponse> {
        let _worker = self.workers.enter()?;
        self.fence.check()?;
        self.tools.validate_context_policy_current()?;
        anyhow::ensure!(
            self.deadline
                .is_none_or(|deadline| std::time::Instant::now() < deadline),
            "原模型发送截止已到"
        );
        request.max_tokens = self.output;
        let result = match self.inner.stream(request, deltas).await {
            Ok(response) => self
                .tools
                .record_usage(
                    &self.trace,
                    response.prompt_tokens,
                    response.completion_tokens,
                    &self.model_reference,
                )
                .map(|()| response),
            Err(error) => Err(error),
        };
        match result {
            Err(error) if error.is::<crate::tools::ModelUsageCommitUnconfirmed>() => {
                let message = error.to_string();
                let mut failure = self.host_failure.lock();
                if failure.is_none() {
                    *failure = Some(error);
                }
                Err(anyhow::anyhow!(message))
            }
            result => result,
        }
    }
}

impl AgentRuntime {
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn call_llm<F>(
        &self,
        session_id: &str,
        messages: &[ChatMessage],
        hint: &Option<String>,
        chain: &crate::provider::ModelChain,
        tools: &[crate::provider::ToolSpec],
        deadline: Option<std::time::Instant>,
        on_delta: &mut F,
    ) -> anyhow::Result<(String, Vec<ToolCall>, (u64, u64), String)>
    where
        F: FnMut(StreamDelta),
    {
        self.call_llm_in_context(
            &mut RequestContext::default(),
            session_id,
            messages,
            hint,
            chain,
            tools,
            deadline,
            on_delta,
        )
        .await
    }

    /// Dispatch one model request through the shared engine while keeping
    /// ExMachina's failover state, usage events, cancellation and empty-stream
    /// compatibility behavior at the host boundary.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn call_llm_in_context<F>(
        &self,
        context: &mut RequestContext,
        session_id: &str,
        messages: &[ChatMessage],
        hint: &Option<String>,
        chain: &crate::provider::ModelChain,
        tools: &[crate::provider::ToolSpec],
        deadline: Option<std::time::Instant>,
        on_delta: &mut F,
    ) -> anyhow::Result<(String, Vec<ToolCall>, (u64, u64), String)>
    where
        F: FnMut(StreamDelta),
    {
        let request_fence = crate::round_trace::ModelRequestFence::capture(session_id);
        let request_deadline = deadline
            .map(tokio::time::Instant::from_std)
            .unwrap_or_else(|| tokio::time::Instant::now() + std::time::Duration::from_secs(600));
        self.tools.validate_context_policy_current()?;
        context.refresh_manual(&self.tools.store, session_id)?;
        let managed = crate::peer::current().is_some()
            || self.experiments.context_pruning
            || self.experiments.instruction_memory;
        let host = self.tools.model_router.read().upgrade();
        let prepared = if managed {
            Some(
                context
                    .prepare_managed(
                        host.as_deref(),
                        &self.tools,
                        hint.as_deref(),
                        session_id,
                        chain,
                        messages,
                        tools,
                        &self.experiments,
                    )
                    .await?,
            )
        } else {
            None
        };
        let validate = || -> anyhow::Result<()> {
            self.tools.validate_context_policy_current()?;
            request_fence.check()?;
            if let Some(request) = &prepared {
                request.validate(&self.tools)?;
            }
            Ok(())
        };
        validate()?;
        // 平级活动的每个provider调用单独领取根/实例预算；不经隐藏流回退
        // 或引擎内部重试。普通层级/单体路径保持原行为。
        if let Some(prepared) = &prepared {
            self.tools.validate_context_policy_current()?;
            let (profile, provider, model) =
                chain.candidates.first().cloned().ok_or_else(|| {
                    anyhow::anyhow!("受管模型请求缺少明确候选；不回退默认档案或换模型")
                })?;
            let mut request = ChatRequest::new(model.clone(), prepared.messages.clone());
            request.key_hint = hint.clone();
            request.tools = tools.to_vec();
            request.max_tokens = Some(prepared.output);
            let response = if crate::peer::current().is_some() {
                crate::peer::chat_checked(provider.as_ref(), request, || validate()).await?
            } else {
                tokio::select! {
                    biased;
                    _ = crate::round_trace::wait_for_cancel(request_fence.cancellation()) => anyhow::bail!("原模型请求已停止"),
                    response = crate::provider::chat_single_attempt_checked(provider.as_ref(), request, request_deadline, 1024 * 1024, || validate()) => response?,
                }
            };
            // 回执先落账，再检查截止/轮次及交付；任何后续失败都不重复结算。
            let model_reference = if profile.is_empty() {
                model.clone()
            } else {
                format!("{profile}/{model}")
            };
            self.tools.record_model_response_usage(
                session_id,
                response.prompt_tokens,
                response.completion_tokens,
                &model_reference,
            )?;
            let delivery_current = || -> anyhow::Result<()> {
                validate()?;
                anyhow::ensure!(
                    tokio::time::Instant::now() < request_deadline,
                    "原模型请求截止已到，不交付非让出式迟到结果"
                );
                Ok(())
            };
            delivery_current()?;
            if let Some(context) = crate::peer::current() {
                context.save_private_history(messages, &response)?;
            }
            self.tools.emit_and_persist(crate::types::CoreEvent { kind: "model.used".into(), session_id: session_id.into(),
                payload: serde_json::json!({"profile":profile,"model":model,"agentId":hint,"peerBudgeted":crate::peer::current().is_some(),
                    "contextPruning":self.experiments.context_pruning,"instructionMemory":self.experiments.instruction_memory}) });
            delivery_current()?;
            if !response.reasoning.is_empty() {
                on_delta(StreamDelta::Thinking(response.reasoning.clone()));
            }
            delivery_current()?;
            if !response.content.is_empty() {
                on_delta(StreamDelta::Text(response.content.clone()));
            }
            delivery_current()?;
            return Ok((
                response.content,
                response.tool_calls,
                (response.prompt_tokens, response.completion_tokens),
                model,
            ));
        }
        let delivery_current = || -> anyhow::Result<()> {
            validate()?;
            anyhow::ensure!(
                deadline.is_none_or(|until| std::time::Instant::now() < until),
                "原模型请求截止已到，不交付非让出式迟到结果"
            );
            Ok(())
        };
        delivery_current()?;
        let mut candidates: Vec<(String, Arc<dyn LlmProvider>, String)> = chain.candidates.clone();
        if candidates.is_empty() {
            let (provider, model) = self.default_target();
            candidates.push((String::new(), provider, model));
        }

        let usage_trace = crate::context_pruning::execution::active_trace(session_id)
            .unwrap_or_else(|| session_id.into());
        let cancellation = CancellationToken::new();
        let cancellation_signal = cancellation.clone();
        let original_cancellation = request_fence.cancellation();
        let cancel_waiter = tokio::spawn(async move {
            crate::round_trace::wait_for_cancel(original_cancellation).await;
            cancellation_signal.cancel();
        });
        let _cancel_waiter = AbortOnDrop(cancel_waiter);

        let config = AgentEngineConfig {
            // The host applies one absolute deadline to the entire fallback chain.
            // Unbounded chat calls retain their previous cancel-only semantics.
            model_timeout: None,
            max_context_bytes: 32 * 1024 * 1024,
            ..AgentEngineConfig::default()
        };
        let engine = AgentEngine::new(config);
        // Prepare only after the engine has approved failover. Governance needs
        // the host's round-local state and must never run in the stream worker.
        let mut candidates = candidates.iter().peekable();
        let (candidate, prepared, completion) = loop {
            let candidate = candidates
                .next()
                .ok_or_else(|| anyhow::anyhow!("未找到可用模型候选"))?;
            delivery_current()?;
            let prepared = context
                .prepare(
                    host.as_deref(),
                    &self.tools,
                    session_id,
                    candidate,
                    messages,
                    tools,
                )
                .await?;
            delivery_current()?;
            let (profile, provider, model) = candidate;
            let host_failure = Arc::new(parking_lot::Mutex::new(None));
            let receipts = crate::round_trace::ModelReceiptScope::new();
            let single = [ModelCandidate {
                profile: profile.clone(),
                provider: Arc::new(AccountedStreamProvider {
                    inner: provider.clone(),
                    tools: self.tools.clone(),
                    trace: usage_trace.clone(),
                    model_reference: if profile.is_empty() {
                        model.clone()
                    } else {
                        format!("{profile}/{model}")
                    },
                    fence: request_fence.clone(),
                    deadline,
                    output: prepared.output,
                    host_failure: host_failure.clone(),
                    workers: receipts.workers(),
                }),
                model: model.clone(),
                key_hint: hint.clone(),
            }];
            let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
            let events = move |event| {
                let _ = event_tx.send(event);
            };
            let mut allow_next = false;
            let mut handle_event = |event| match event {
                AgentEngineEvent::TextDelta(text) if delivery_current().is_ok() => {
                    on_delta(StreamDelta::Text(text))
                }
                AgentEngineEvent::ThinkingDelta(text) if delivery_current().is_ok() => {
                    on_delta(StreamDelta::Thinking(text))
                }
                // The shared engine emits ModelFailed only for recoverable
                // errors before the first delta, after should_fallback accepts.
                AgentEngineEvent::ModelFailed { profile, .. } if host_failure.lock().is_none() => {
                    allow_next = true;
                    if !profile.is_empty() {
                        chain
                            .failover
                            .cool(&profile, crate::provider::FAILOVER_COOLDOWN_SECS);
                    }
                }
                _ => {}
            };
            // provider可在一次poll内失败并立即进入下一候选；不能只靠外层select
            // 的定时器/取消分支，旧轮次或过期请求在下一次发送之前也必须受阻。
            let should_fallback = |error: &str| {
                host_failure.lock().is_none()
                    && delivery_current().is_ok()
                    && !error.contains("未配置 API Key")
            };
            let completion = {
                let request = engine.complete_with_failure_policy(
                    prepared.messages.clone(),
                    &single,
                    tools,
                    &cancellation,
                    &should_fallback,
                    &events,
                );
                tokio::pin!(request);
                let deadline_wait = async {
                    match deadline {
                        Some(until) => {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(until)).await
                        }
                        None => std::future::pending().await,
                    }
                };
                tokio::pin!(deadline_wait);
                let completion = loop {
                    tokio::select! {
                        biased;
                        event = event_rx.recv() => {
                            if let Some(event) = event {
                                handle_event(event);
                            }
                        }
                        _ = cancellation.cancelled() => {
                            break Err(AgentEngineError::Cancelled);
                        }
                        _ = &mut deadline_wait => {
                            break Err(AgentEngineError::ModelTimeout(
                                "派发截止已到".into(),
                            ));
                        }
                        result = &mut request => break result,
                    }
                };
                // 先关新worker准入，再drop引擎future（其Drop会abort原worker）；
                // 不能在worker仍进行同步耐久提交时读取一次side-channel便返回普通取消。
                receipts.close();
                completion
            };
            let settled = receipts.settle().await;
            if let Some(error) = host_failure.lock().take() {
                return Err(error);
            }
            settled?;
            while let Ok(event) = event_rx.try_recv() {
                handle_event(event);
            }
            match completion {
                Ok(completion) => break (candidate, prepared, completion),
                Err(AgentEngineError::Model(_)) if allow_next && candidates.peek().is_some() => {
                    continue
                }
                Err(AgentEngineError::Cancelled) => {
                    anyhow::bail!("本轮已被用户停止");
                }
                Err(AgentEngineError::ModelTimeout(message)) => {
                    anyhow::bail!("LLM 调用超时：{message}");
                }
                Err(AgentEngineError::Model(message)) => return Err(anyhow::anyhow!(message)),
                Err(error) => return Err(anyhow::anyhow!(error.to_string())),
            };
        };
        let (profile, provider, model) = candidate;
        if !profile.is_empty() {
            chain.failover.clear(profile);
        }
        let mut response = completion.response;
        // 原流已在worker独立提交；宿主只校验交付，不重复记账。
        let usage_model = if profile.is_empty() {
            model.clone()
        } else {
            format!("{profile}/{model}")
        };
        delivery_current()?;

        // Preserve ExMachina's non-stream fallback for providers that return
        // a successful but empty stream. It uses the same sticky-key hint and
        // remains cancellable and subject to the original dispatch deadline.
        if response.content.trim().is_empty() && response.tool_calls.is_empty() {
            // 空正文不是零费用；原流已独立记账，不能把它与备用请求合并或重记。
            delivery_current()?;
            let mut request = ChatRequest::new(model.clone(), prepared.messages);
            request.max_tokens = prepared.output;
            request.key_hint = hint.clone();
            if !tools.is_empty() {
                request.tools = tools.to_vec();
            }
            let fallback = match deadline {
                Some(until) => {
                    tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => {
                            anyhow::bail!("本轮已被用户停止，LLM 备用响应等待已中止");
                        }
                        result = tokio::time::timeout_at(
                            tokio::time::Instant::from_std(until),
                            provider.chat(request),
                        ) => result.map_err(|_| anyhow::anyhow!("LLM 备用响应超时"))??,
                    }
                }
                None => {
                    tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => {
                            anyhow::bail!("本轮已被用户停止，LLM 备用响应等待已中止");
                        }
                        result = provider.chat(request) => result?,
                    }
                }
            };
            self.tools.record_model_response_usage(
                session_id,
                fallback.prompt_tokens,
                fallback.completion_tokens,
                &usage_model,
            )?;
            delivery_current()?;
            if fallback.content.trim().is_empty() && fallback.tool_calls.is_empty() {
                anyhow::bail!("模型返回空响应：{profile}/{model}");
            }
            response = fallback;
            if !response.reasoning.is_empty() {
                on_delta(StreamDelta::Thinking(response.reasoning.clone()));
            }
            delivery_current()?;
            on_delta(StreamDelta::Text(response.content.clone()));
            delivery_current()?;
        }

        self.tools.emit_and_persist(crate::types::CoreEvent {
            kind: "model.used".into(),
            session_id: session_id.to_string(),
            payload: serde_json::json!({
                "profile": profile,
                "model": model,
                "agentId": hint,
            }),
        });
        delivery_current()?;
        let usage = (response.prompt_tokens, response.completion_tokens);
        Ok((response.content, response.tool_calls, usage, model.clone()))
    }
}
