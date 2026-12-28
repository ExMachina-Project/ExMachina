//! Shared bounded agent loop. Product-specific tool authorization and
//! execution are provided by the host through [`AgentToolExecutor`].

use crate::{ChatMessage, ChatRequest, LlmProvider, StreamDelta, ToolCall, ToolSpec};
use async_trait::async_trait;
use futures_util::StreamExt;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::sync::{mpsc, Notify};

#[derive(Clone)]
pub struct ModelCandidate {
    pub profile: String,
    pub provider: Arc<dyn LlmProvider>,
    pub model: String,
    pub key_hint: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AgentEngineConfig {
    pub max_rounds: usize,
    pub max_tool_calls_per_round: usize,
    pub max_total_tool_calls: usize,
    pub max_context_bytes: usize,
    pub temperature: f32,
    /// `None` keeps the request bounded only by host cancellation.
    pub model_timeout: Option<std::time::Duration>,
    pub tool_timeout: std::time::Duration,
}

impl Default for AgentEngineConfig {
    fn default() -> Self {
        Self {
            max_rounds: 24,
            max_tool_calls_per_round: 16,
            max_total_tool_calls: 256,
            max_context_bytes: 2 * 1024 * 1024,
            temperature: 0.2,
            model_timeout: Some(std::time::Duration::from_secs(180)),
            tool_timeout: std::time::Duration::from_secs(60),
        }
    }
}

#[derive(Debug, Clone)]
pub enum AgentEngineEvent {
    ModelRequest {
        round: usize,
        profile: String,
        model: String,
    },
    ModelFailed {
        profile: String,
        model: String,
        message: String,
    },
    TextDelta(String),
    ThinkingDelta(String),
    ToolStarted {
        name: String,
        target: String,
    },
    ToolFinished {
        name: String,
        success: bool,
    },
    ToolResult {
        call_id: String,
        result: serde_json::Value,
    },
}

#[derive(Debug, Clone)]
pub struct AgentEngineReply {
    pub content: String,
    pub reasoning: String,
    pub profile: String,
    pub model: String,
    pub rounds: usize,
    pub tool_calls: usize,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

#[derive(Debug, Clone)]
pub struct AgentEngineCompletion {
    pub response: crate::ChatResponse,
    pub profile: String,
    pub model: String,
    pub candidate_index: usize,
}

/// Cloneable cancellation primitive for an Agent run. Cancellation is checked
/// before every model/tool call; host tools remain responsible for their own
/// safe cancellation behavior once invoked.
#[derive(Clone, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        if !self.cancelled.swap(true, Ordering::AcqRel) {
            self.notify.notify_waiters();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

/// A host-owned tool dispatcher. It is responsible for permission checks,
/// approvals, auditing, workspace boundaries, and side-effect policy.
#[async_trait]
pub trait AgentToolExecutor: Send + Sync {
    fn execution_kind(&self, _tool_name: &str) -> ToolExecutionKind {
        ToolExecutionKind::Mutating
    }

    /// Lets a host provide a safe, product-specific rejection for a tool that
    /// was intentionally omitted from this run's advertised tool surface.
    fn unadvertised_result(&self, _call: &ToolCall) -> Option<serde_json::Value> {
        None
    }

    async fn execute(&self, call: ToolCall) -> anyhow::Result<serde_json::Value>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolExecutionKind {
    /// The host guarantees this tool has no external side effects.
    ReadOnly,
    /// Default-deny classification for writes, network actions and unknown tools.
    Mutating,
}

#[derive(Debug, thiserror::Error)]
pub enum AgentEngineError {
    #[error("agent engine requires at least one model candidate")]
    NoModels,
    #[error("agent context exceeded its {limit}-byte budget")]
    ContextLimit { limit: usize },
    #[error("model request failed: {0}")]
    Model(String),
    #[error("model request timed out: {0}")]
    ModelTimeout(String),
    #[error("agent run was cancelled")]
    Cancelled,
    #[error("model response contained more than {limit} tool calls")]
    ToolCallLimit { limit: usize },
    #[error("agent reached its {limit}-round limit")]
    RoundLimit { limit: usize },
    #[error("model returned an empty answer")]
    EmptyResponse,
}

pub struct AgentEngine {
    config: AgentEngineConfig,
}

struct AbortTaskOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortTaskOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl AgentEngine {
    pub fn new(config: AgentEngineConfig) -> Self {
        Self {
            config: AgentEngineConfig {
                max_rounds: config.max_rounds.max(1),
                max_tool_calls_per_round: config.max_tool_calls_per_round.max(1),
                max_total_tool_calls: config.max_total_tool_calls.max(1),
                max_context_bytes: config.max_context_bytes.max(1),
                tool_timeout: config.tool_timeout.max(std::time::Duration::from_millis(1)),
                ..config
            },
        }
    }

    pub fn config(&self) -> &AgentEngineConfig {
        &self.config
    }

    /// Perform one streaming model request across an ordered candidate chain.
    /// The host retains control of tool execution and conversation policy.
    pub async fn complete(
        &self,
        messages: Vec<ChatMessage>,
        candidates: &[ModelCandidate],
        tools: &[ToolSpec],
        cancellation: &CancellationToken,
        emit: &(dyn Fn(AgentEngineEvent) + Send + Sync),
    ) -> Result<AgentEngineCompletion, AgentEngineError> {
        self.complete_with_failure_policy(
            messages,
            candidates,
            tools,
            cancellation,
            &|_| true,
            emit,
        )
        .await
    }

    /// As [`Self::complete`], but lets a host prevent fallback for errors that
    /// are not recoverable in its provider/runtime environment.
    pub async fn complete_with_failure_policy(
        &self,
        messages: Vec<ChatMessage>,
        candidates: &[ModelCandidate],
        tools: &[ToolSpec],
        cancellation: &CancellationToken,
        should_fallback: &(dyn Fn(&str) -> bool + Send + Sync),
        emit: &(dyn Fn(AgentEngineEvent) + Send + Sync),
    ) -> Result<AgentEngineCompletion, AgentEngineError> {
        if candidates.is_empty() {
            return Err(AgentEngineError::NoModels);
        }
        let bytes = serde_json::to_vec(&(&messages, tools)).map_or(usize::MAX, |value| value.len());
        if bytes > self.config.max_context_bytes {
            return Err(AgentEngineError::ContextLimit {
                limit: self.config.max_context_bytes,
            });
        }

        let mut last_error = None;
        for (index, candidate) in candidates.iter().enumerate() {
            if cancellation.is_cancelled() {
                return Err(AgentEngineError::Cancelled);
            }
            emit(AgentEngineEvent::ModelRequest {
                round: 1,
                profile: candidate.profile.clone(),
                model: candidate.model.clone(),
            });
            let mut request = ChatRequest::new(candidate.model.clone(), messages.clone());
            request.temperature = self.config.temperature;
            request.tools = tools.to_vec();
            request.key_hint = candidate.key_hint.clone();
            match self
                .stream_candidate(candidate.provider.clone(), request, cancellation, emit)
                .await
            {
                Ok((response, _)) => {
                    return Ok(AgentEngineCompletion {
                        response,
                        profile: candidate.profile.clone(),
                        model: candidate.model.clone(),
                        candidate_index: index,
                    });
                }
                Err((_error, _)) if cancellation.is_cancelled() => {
                    return Err(AgentEngineError::Cancelled);
                }
                Err((error, true)) => return Err(AgentEngineError::Model(error)),
                Err((error, false)) if error.starts_with("model request timed out after ") => {
                    return Err(AgentEngineError::ModelTimeout(error));
                }
                Err((error, false)) => {
                    if !should_fallback(&error) {
                        return Err(AgentEngineError::Model(error));
                    }
                    emit(AgentEngineEvent::ModelFailed {
                        profile: candidate.profile.clone(),
                        model: candidate.model.clone(),
                        message: error.clone(),
                    });
                    last_error = Some(error);
                }
            }
        }
        Err(AgentEngineError::Model(
            last_error.unwrap_or_else(|| "no model candidate".into()),
        ))
    }

    /// Run the common model/tool loop. Candidate order is the configured
    /// failover order; after a candidate succeeds, subsequent rounds remain
    /// pinned to it so a conversation does not silently switch models.
    pub async fn run(
        &self,
        messages: Vec<ChatMessage>,
        candidates: &[ModelCandidate],
        tools: &[ToolSpec],
        executor: &dyn AgentToolExecutor,
        emit: &(dyn Fn(AgentEngineEvent) + Send + Sync),
    ) -> Result<AgentEngineReply, AgentEngineError> {
        self.run_with_cancellation(
            messages,
            candidates,
            tools,
            executor,
            &CancellationToken::new(),
            emit,
        )
        .await
    }

    pub async fn run_with_cancellation(
        &self,
        mut messages: Vec<ChatMessage>,
        candidates: &[ModelCandidate],
        tools: &[ToolSpec],
        executor: &dyn AgentToolExecutor,
        cancellation: &CancellationToken,
        emit: &(dyn Fn(AgentEngineEvent) + Send + Sync),
    ) -> Result<AgentEngineReply, AgentEngineError> {
        if candidates.is_empty() {
            return Err(AgentEngineError::NoModels);
        }
        let mut selected = 0usize;
        let mut total_tool_calls = 0usize;
        let mut prompt_tokens = 0u64;
        let mut completion_tokens = 0u64;
        let mut advertised = std::collections::HashSet::new();
        advertised.extend(tools.iter().map(|tool| tool.name.as_str()));

        for round in 1..=self.config.max_rounds {
            if cancellation.is_cancelled() {
                return Err(AgentEngineError::Cancelled);
            }
            let bytes =
                serde_json::to_vec(&(&messages, tools)).map_or(usize::MAX, |value| value.len());
            if bytes > self.config.max_context_bytes {
                return Err(AgentEngineError::ContextLimit {
                    limit: self.config.max_context_bytes,
                });
            }

            let mut response = None;
            let mut last_error = None;
            for (index, candidate) in candidates.iter().enumerate().skip(selected) {
                emit(AgentEngineEvent::ModelRequest {
                    round,
                    profile: candidate.profile.clone(),
                    model: candidate.model.clone(),
                });
                let mut request = ChatRequest::new(candidate.model.clone(), messages.clone());
                request.temperature = self.config.temperature;
                request.tools = tools.to_vec();
                request.key_hint = candidate.key_hint.clone();
                match self
                    .stream_candidate(candidate.provider.clone(), request, cancellation, emit)
                    .await
                {
                    Ok((value, _emitted)) => {
                        selected = index;
                        response = Some(value);
                        break;
                    }
                    Err((error, emitted)) => {
                        if cancellation.is_cancelled() {
                            return Err(AgentEngineError::Cancelled);
                        }
                        last_error = Some(error);
                        if emitted {
                            break;
                        }
                    }
                }
            }
            let response = response.ok_or_else(|| {
                AgentEngineError::Model(last_error.unwrap_or_else(|| "no model candidate".into()))
            })?;
            prompt_tokens = prompt_tokens.saturating_add(response.prompt_tokens);
            completion_tokens = completion_tokens.saturating_add(response.completion_tokens);

            if response.tool_calls.is_empty() {
                if response.content.trim().is_empty() {
                    return Err(AgentEngineError::EmptyResponse);
                }
                let candidate = &candidates[selected];
                return Ok(AgentEngineReply {
                    content: response.content,
                    reasoning: response.reasoning,
                    profile: candidate.profile.clone(),
                    model: candidate.model.clone(),
                    rounds: round,
                    tool_calls: total_tool_calls,
                    prompt_tokens,
                    completion_tokens,
                });
            }

            if response.tool_calls.len() > self.config.max_tool_calls_per_round {
                return Err(AgentEngineError::ToolCallLimit {
                    limit: self.config.max_tool_calls_per_round,
                });
            }
            if total_tool_calls.saturating_add(response.tool_calls.len())
                > self.config.max_total_tool_calls
            {
                return Err(AgentEngineError::ToolCallLimit {
                    limit: self.config.max_total_tool_calls,
                });
            }

            let assistant_content = response.content;
            let calls = response.tool_calls;
            let mut assistant = ChatMessage::assistant(assistant_content);
            assistant.tool_calls = calls.clone();
            messages.push(assistant);

            let mut call_results: Vec<Option<serde_json::Value>> = vec![None; calls.len()];
            let read_only: Vec<_> = calls
                .iter()
                .enumerate()
                .filter(|(_, call)| {
                    advertised.contains(call.name.as_str())
                        && executor.execution_kind(&call.name) == ToolExecutionKind::ReadOnly
                })
                .map(|(index, call)| (index, call.clone()))
                .collect();

            for call in &calls {
                if cancellation.is_cancelled() {
                    return Err(AgentEngineError::Cancelled);
                }
                total_tool_calls += 1;
                let target = call
                    .arguments
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .or_else(|| {
                        call.arguments
                            .get("query")
                            .and_then(serde_json::Value::as_str)
                    })
                    .unwrap_or("")
                    .chars()
                    .take(256)
                    .collect();
                emit(AgentEngineEvent::ToolStarted {
                    name: call.name.chars().take(80).collect(),
                    target,
                });
            }

            let read_results =
                futures_util::stream::iter(read_only.into_iter().map(|(index, call)| async move {
                    let result = self.execute_tool(executor, call, cancellation).await;
                    (index, result)
                }))
                .buffer_unordered(16)
                .collect::<Vec<_>>()
                .await;
            for (index, result) in read_results {
                call_results[index] = Some(result?);
            }

            for (index, call) in calls.into_iter().enumerate() {
                if cancellation.is_cancelled() {
                    return Err(AgentEngineError::Cancelled);
                }
                let name = call.name.clone();
                let call_id = call.id.clone();
                let result = if let Some(result) = call_results[index].take() {
                    result
                } else if advertised.contains(call.name.as_str()) {
                    self.execute_tool(executor, call, cancellation).await?
                } else {
                    executor.unadvertised_result(&call).unwrap_or_else(
                        || serde_json::json!({"error":"tool was not advertised for this run"}),
                    )
                };
                let success = result.get("error").is_none();
                emit(AgentEngineEvent::ToolFinished {
                    name: name.clone(),
                    success,
                });
                emit(AgentEngineEvent::ToolResult {
                    call_id: call_id.clone(),
                    result: result.clone(),
                });
                let mut tool_message = ChatMessage::tool_result(call_id, result.to_string());
                tool_message.name = Some(name);
                messages.push(tool_message);
            }
        }

        Err(AgentEngineError::RoundLimit {
            limit: self.config.max_rounds,
        })
    }

    async fn execute_tool(
        &self,
        executor: &dyn AgentToolExecutor,
        call: ToolCall,
        cancellation: &CancellationToken,
    ) -> Result<serde_json::Value, AgentEngineError> {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(AgentEngineError::Cancelled),
            result = tokio::time::timeout(self.config.tool_timeout, executor.execute(call)) => {
                match result {
                    Ok(Ok(value)) => Ok(value),
                    Ok(Err(error)) => Ok(serde_json::json!({"error":error.to_string()})),
                    Err(_) => Ok(serde_json::json!({
                        "error": format!("tool timed out after {} seconds", self.config.tool_timeout.as_secs())
                    })),
                }
            }
        }
    }

    async fn stream_candidate(
        &self,
        provider: Arc<dyn LlmProvider>,
        request: ChatRequest,
        cancellation: &CancellationToken,
        emit: &(dyn Fn(AgentEngineEvent) + Send + Sync),
    ) -> Result<(crate::ChatResponse, bool), (String, bool)> {
        let (tx, mut rx) = mpsc::unbounded_channel::<StreamDelta>();
        let task = tokio::spawn(async move { provider.stream(request, tx).await });
        let mut task = AbortTaskOnDrop(task);
        let mut emitted = false;
        let mut channel_closed = false;
        let deadline = self
            .config
            .model_timeout
            .map(|timeout| tokio::time::Instant::now() + timeout);
        let timeout = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(timeout);
        let result = loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    task.0.abort();
                    return Err((AgentEngineError::Cancelled.to_string(), emitted));
                }
                delta = rx.recv(), if !channel_closed => {
                    if let Some(delta) = delta {
                        emitted = true;
                        match delta {
                            StreamDelta::Text(text) => emit(AgentEngineEvent::TextDelta(text)),
                            StreamDelta::Thinking(text) => emit(AgentEngineEvent::ThinkingDelta(text)),
                        }
                    } else {
                        channel_closed = true;
                    }
                }
                result = &mut task.0 => break result,
                _ = &mut timeout => {
                    task.0.abort();
                    let seconds = self.config.model_timeout.unwrap_or_default().as_secs();
                    return Err((format!("model request timed out after {seconds} seconds"), emitted));
                }
            }
        };
        while let Ok(delta) = rx.try_recv() {
            emitted = true;
            match delta {
                StreamDelta::Text(text) => emit(AgentEngineEvent::TextDelta(text)),
                StreamDelta::Thinking(text) => emit(AgentEngineEvent::ThinkingDelta(text)),
            }
        }
        match result {
            Ok(Ok(response)) => Ok((response, emitted)),
            Ok(Err(error)) => Err((error.to_string(), emitted)),
            Err(error) => Err((format!("model task failed: {error}"), emitted)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ChatResponse, StreamDelta};
    use serde_json::json;
    use tokio::sync::mpsc::UnboundedSender;

    struct ScriptedModel(std::sync::Mutex<Vec<ChatResponse>>);

    struct PartialFailureModel;

    #[async_trait]
    impl LlmProvider for ScriptedModel {
        fn name(&self) -> &'static str {
            "scripted"
        }

        async fn chat(&self, _request: ChatRequest) -> anyhow::Result<ChatResponse> {
            let mut responses = self.0.lock().unwrap();
            if responses.is_empty() {
                anyhow::bail!("unexpected model request")
            }
            Ok(responses.remove(0))
        }

        async fn stream(
            &self,
            request: ChatRequest,
            tx: UnboundedSender<StreamDelta>,
        ) -> anyhow::Result<ChatResponse> {
            let response = self.chat(request).await?;
            let _ = tx.send(StreamDelta::Text(response.content.clone()));
            Ok(response)
        }
    }

    #[async_trait]
    impl LlmProvider for PartialFailureModel {
        fn name(&self) -> &'static str {
            "partial-failure"
        }

        async fn chat(&self, _request: ChatRequest) -> anyhow::Result<ChatResponse> {
            anyhow::bail!("stream expected")
        }

        async fn stream(
            &self,
            _request: ChatRequest,
            tx: UnboundedSender<StreamDelta>,
        ) -> anyhow::Result<ChatResponse> {
            let _ = tx.send(StreamDelta::Text("partial output".into()));
            anyhow::bail!("connection dropped")
        }
    }

    struct EchoTool;

    #[async_trait]
    impl AgentToolExecutor for EchoTool {
        async fn execute(&self, call: ToolCall) -> anyhow::Result<serde_json::Value> {
            Ok(json!({"tool":call.name,"arguments":call.arguments}))
        }
    }

    #[tokio::test]
    async fn cancellation_wakes_waiters_and_is_safe_before_waiting() {
        let token = CancellationToken::new();
        let waiter = token.clone();
        let task = tokio::spawn(async move { waiter.cancelled().await });
        tokio::task::yield_now().await;
        token.cancel();
        tokio::time::timeout(std::time::Duration::from_millis(100), task)
            .await
            .expect("cancellation waiter should wake")
            .unwrap();

        let already_cancelled = CancellationToken::new();
        already_cancelled.cancel();
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            already_cancelled.cancelled(),
        )
        .await
        .expect("already-cancelled token should return immediately");
    }

    #[tokio::test]
    async fn runs_tool_round_and_returns_final_model_answer() {
        let provider = Arc::new(ScriptedModel(std::sync::Mutex::new(vec![
            ChatResponse {
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "inspect".into(),
                    arguments: json!({"path":"src/lib.rs"}),
                }],
                ..Default::default()
            },
            ChatResponse {
                content: "Done".into(),
                ..Default::default()
            },
        ])));
        let candidates = [ModelCandidate {
            profile: "main".into(),
            provider,
            model: "test".into(),
            key_hint: None,
        }];
        let executor = EchoTool;
        let result = AgentEngine::new(AgentEngineConfig::default())
            .run(
                vec![ChatMessage::user("check")],
                &candidates,
                &[],
                &executor,
                &|_| {},
            )
            .await
            .unwrap();
        assert_eq!(result.content, "Done");
        assert_eq!(result.rounds, 2);
        assert_eq!(result.tool_calls, 1);
    }

    #[tokio::test]
    async fn fails_over_before_a_candidate_answers() {
        let failed = Arc::new(ScriptedModel(std::sync::Mutex::new(vec![])));
        let working = Arc::new(ScriptedModel(std::sync::Mutex::new(vec![ChatResponse {
            content: "ok".into(),
            ..Default::default()
        }])));
        let candidates = [
            ModelCandidate {
                profile: "first".into(),
                provider: failed,
                model: "a".into(),
                key_hint: None,
            },
            ModelCandidate {
                profile: "second".into(),
                provider: working,
                model: "b".into(),
                key_hint: None,
            },
        ];
        let executor = EchoTool;
        let result = AgentEngine::new(AgentEngineConfig::default())
            .run(
                vec![ChatMessage::user("hello")],
                &candidates,
                &[],
                &executor,
                &|_| {},
            )
            .await
            .unwrap();
        assert_eq!(result.profile, "second");
        assert_eq!(result.model, "b");
    }

    #[tokio::test]
    async fn complete_streams_deltas_and_returns_native_tool_calls_to_the_host() {
        let provider = Arc::new(ScriptedModel(std::sync::Mutex::new(vec![ChatResponse {
            content: "I will inspect the file.".into(),
            tool_calls: vec![ToolCall {
                id: "call-1".into(),
                name: "read_file".into(),
                arguments: json!({"path":"src/lib.rs"}),
            }],
            prompt_tokens: 11,
            completion_tokens: 7,
            ..Default::default()
        }])));
        let candidates = [ModelCandidate {
            profile: "primary".into(),
            provider,
            model: "test-model".into(),
            key_hint: Some("agent-a".into()),
        }];
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = events.clone();
        let emit = move |event| observed.lock().unwrap().push(event);

        let result = AgentEngine::new(AgentEngineConfig::default())
            .complete(
                vec![ChatMessage::user("inspect source")],
                &candidates,
                &[],
                &CancellationToken::new(),
                &emit,
            )
            .await
            .unwrap();

        assert_eq!(result.profile, "primary");
        assert_eq!(result.model, "test-model");
        assert_eq!(result.candidate_index, 0);
        assert_eq!(result.response.prompt_tokens, 11);
        assert_eq!(result.response.completion_tokens, 7);
        assert_eq!(result.response.tool_calls[0].name, "read_file");
        let events = events.lock().unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEngineEvent::ModelRequest { profile, model, .. }
                if profile == "primary" && model == "test-model"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEngineEvent::TextDelta(text) if text == "I will inspect the file."
        )));
        assert!(!events.iter().any(|event| matches!(
            event,
            AgentEngineEvent::ToolStarted { .. } | AgentEngineEvent::ToolResult { .. }
        )));
    }

    #[tokio::test]
    async fn complete_honors_pre_cancel_and_context_budget() {
        let provider = Arc::new(ScriptedModel(std::sync::Mutex::new(vec![ChatResponse {
            content: "unused".into(),
            ..Default::default()
        }])));
        let candidates = [ModelCandidate {
            profile: "primary".into(),
            provider: provider.clone(),
            model: "test-model".into(),
            key_hint: None,
        }];
        let engine = AgentEngine::new(AgentEngineConfig {
            max_context_bytes: 1,
            ..AgentEngineConfig::default()
        });

        assert!(matches!(
            engine
                .complete(
                    vec![ChatMessage::user("long input")],
                    &candidates,
                    &[],
                    &CancellationToken::new(),
                    &|_| {},
                )
                .await,
            Err(AgentEngineError::ContextLimit { .. })
        ));

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(matches!(
            AgentEngine::new(AgentEngineConfig::default())
                .complete(
                    vec![ChatMessage::user("hello")],
                    &candidates,
                    &[],
                    &cancelled,
                    &|_| {},
                )
                .await,
            Err(AgentEngineError::Cancelled)
        ));
        assert_eq!(provider.0.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn complete_respects_host_non_retriable_provider_errors() {
        let first = Arc::new(ScriptedModel(std::sync::Mutex::new(vec![])));
        let second = Arc::new(ScriptedModel(std::sync::Mutex::new(vec![ChatResponse {
            content: "must not be used".into(),
            ..Default::default()
        }])));
        let candidates = [
            ModelCandidate {
                profile: "unconfigured".into(),
                provider: first,
                model: "a".into(),
                key_hint: None,
            },
            ModelCandidate {
                profile: "fallback".into(),
                provider: second.clone(),
                model: "b".into(),
                key_hint: None,
            },
        ];
        let should_fallback = |error: &str| !error.contains("unexpected model request");
        let result = AgentEngine::new(AgentEngineConfig::default())
            .complete_with_failure_policy(
                vec![ChatMessage::user("hello")],
                &candidates,
                &[],
                &CancellationToken::new(),
                &should_fallback,
                &|_| {},
            )
            .await;

        assert!(
            matches!(result, Err(AgentEngineError::Model(message)) if message.contains("unexpected model request"))
        );
        assert_eq!(second.0.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn complete_does_not_fallback_after_streaming_partial_output() {
        let fallback = Arc::new(ScriptedModel(std::sync::Mutex::new(vec![ChatResponse {
            content: "must not be used".into(),
            ..Default::default()
        }])));
        let candidates = [
            ModelCandidate {
                profile: "partial".into(),
                provider: Arc::new(PartialFailureModel),
                model: "a".into(),
                key_hint: None,
            },
            ModelCandidate {
                profile: "fallback".into(),
                provider: fallback.clone(),
                model: "b".into(),
                key_hint: None,
            },
        ];
        let events = std::sync::Mutex::new(Vec::new());
        let result = AgentEngine::new(AgentEngineConfig::default())
            .complete(
                vec![ChatMessage::user("hello")],
                &candidates,
                &[],
                &CancellationToken::new(),
                &|event| events.lock().unwrap().push(event),
            )
            .await;

        assert!(
            matches!(result, Err(AgentEngineError::Model(message)) if message.contains("connection dropped"))
        );
        assert!(events.lock().unwrap().iter().any(|event| matches!(
            event,
            AgentEngineEvent::TextDelta(text) if text == "partial output"
        )));
        assert_eq!(fallback.0.lock().unwrap().len(), 1);
    }
}
