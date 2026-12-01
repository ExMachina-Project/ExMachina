//! Shared engine adapter for ExMachina's provider candidate and stream loop.

use super::*;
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

impl AgentRuntime {
    /// Dispatch one model request through the shared engine while keeping
    /// ExMachina's failover state, usage events, cancellation and empty-stream
    /// compatibility behavior at the host boundary.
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
        let mut candidates: Vec<(String, Arc<dyn LlmProvider>, String)> = chain.candidates.clone();
        if candidates.is_empty() {
            let (provider, model) = self.default_target();
            candidates.push((String::new(), provider, model));
        }

        let shared_candidates: Vec<ModelCandidate> = candidates
            .iter()
            .map(|(profile, provider, model)| ModelCandidate {
                profile: profile.clone(),
                provider: provider.clone(),
                model: model.clone(),
                key_hint: hint.clone(),
            })
            .collect();

        let cancellation = CancellationToken::new();
        let cancellation_signal = cancellation.clone();
        let cancel_session = session_id.to_owned();
        let cancel_waiter = tokio::spawn(async move {
            crate::round_trace::wait_for_cancel(crate::round_trace::subscribe_cancel(
                &cancel_session,
            ))
            .await;
            cancellation_signal.cancel();
        });
        let _cancel_waiter = AbortOnDrop(cancel_waiter);

        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let events = move |event| {
            let _ = event_tx.send(event);
        };
        let mut handle_event = |event| match event {
            AgentEngineEvent::TextDelta(text) => on_delta(StreamDelta::Text(text)),
            AgentEngineEvent::ThinkingDelta(text) => on_delta(StreamDelta::Thinking(text)),
            AgentEngineEvent::ModelFailed { profile, .. } if !profile.is_empty() => {
                chain
                    .failover
                    .cool(&profile, crate::provider::FAILOVER_COOLDOWN_SECS);
            }
            AgentEngineEvent::ModelRequest { .. }
            | AgentEngineEvent::ModelFailed { .. }
            | AgentEngineEvent::ToolStarted { .. }
            | AgentEngineEvent::ToolFinished { .. }
            | AgentEngineEvent::ToolResult { .. } => {}
        };

        let config = AgentEngineConfig {
            // The host applies one absolute deadline to the entire fallback chain.
            // Unbounded chat calls retain their previous cancel-only semantics.
            model_timeout: None,
            max_context_bytes: 32 * 1024 * 1024,
            ..AgentEngineConfig::default()
        };
        let engine = AgentEngine::new(config);
        let should_fallback = |error: &str| !error.contains("未配置 API Key");
        let request = engine.complete_with_failure_policy(
            messages.to_vec(),
            &shared_candidates,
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
                        "dispatch deadline exceeded".into(),
                    ));
                }
                result = &mut request => break result,
            }
        };
        while let Ok(event) = event_rx.try_recv() {
            handle_event(event);
        }
        let completion = match completion {
            Ok(completion) => completion,
            Err(AgentEngineError::Cancelled) => {
                anyhow::bail!("本轮已被用户停止");
            }
            Err(AgentEngineError::ModelTimeout(message)) => {
                anyhow::bail!("LLM 调用超时：{message}");
            }
            Err(AgentEngineError::Model(message)) => return Err(anyhow::anyhow!(message)),
            Err(error) => return Err(anyhow::anyhow!(error.to_string())),
        };

        let (profile, provider, model) = &candidates[completion.candidate_index];
        if !profile.is_empty() {
            chain.failover.clear(profile);
        }
        let mut response = completion.response;

        // Preserve ExMachina's non-stream fallback for providers that return
        // a successful but empty stream. It uses the same sticky-key hint and
        // remains cancellable and subject to the original dispatch deadline.
        if response.content.trim().is_empty() && response.tool_calls.is_empty() {
            let mut request = ChatRequest::new(model.clone(), messages.to_vec());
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
            anyhow::ensure!(
                !fallback.content.trim().is_empty() || !fallback.tool_calls.is_empty(),
                "模型返回空响应：{profile}/{model}"
            );
            if !fallback.reasoning.is_empty() {
                on_delta(StreamDelta::Thinking(fallback.reasoning.clone()));
            }
            on_delta(StreamDelta::Text(fallback.content.clone()));
            response = fallback;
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
        let usage = (response.prompt_tokens, response.completion_tokens);
        Ok((response.content, response.tool_calls, usage, model.clone()))
    }
}
