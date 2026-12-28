use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedSender;

/// Native function calling: a tool definition exposed to a model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// A model-issued tool invocation in the provider-independent representation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    /// Tool calls attached to an assistant message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// The invocation ID associated with a tool result message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Tool name (needed by some provider protocols).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Image attachments represented as data URLs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self::new("system", content)
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::new("user", content)
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::new("assistant", content)
    }

    pub fn tool_result(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        let mut message = Self::new("tool", content);
        message.tool_call_id = Some(call_id.into());
        message
    }

    fn new(role: &str, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
            images: Vec::new(),
        }
    }

    /// Split a data URL into its media type and base64 payload.
    pub fn split_data_url(url: &str) -> Option<(String, String)> {
        let rest = url.strip_prefix("data:")?;
        let (meta, data) = rest.split_once(',')?;
        let mime = meta.split(';').next()?.to_string();
        Some((mime, data.to_string()))
    }
}

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub temperature: f32,
    pub max_tokens: Option<u32>,
    /// Stable caller identity used by provider pools for key selection.
    pub key_hint: Option<String>,
    pub tools: Vec<ToolSpec>,
    /// Reasoning effort (low / medium / high); `None` leaves the provider default.
    pub reasoning: Option<String>,
}

impl ChatRequest {
    pub fn new(model: impl Into<String>, messages: Vec<ChatMessage>) -> Self {
        Self {
            model: model.into(),
            messages,
            temperature: 0.2,
            max_tokens: None,
            key_hint: None,
            tools: Vec::new(),
            reasoning: None,
        }
    }

    pub fn with_key_hint(mut self, hint: impl Into<String>) -> Self {
        self.key_hint = Some(hint.into());
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct ChatResponse {
    pub content: String,
    pub reasoning: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub tool_calls: Vec<ToolCall>,
}

/// Streaming output; reasoning and user-facing text remain separate channels.
#[derive(Debug, Clone)]
pub enum StreamDelta {
    Text(String),
    Thinking(String),
}

impl StreamDelta {
    pub fn text(&self) -> &str {
        match self {
            Self::Text(text) | Self::Thinking(text) => text,
        }
    }
}

/// Common provider interface used by both the orchestrated and coding agents.
#[async_trait]
pub trait LlmProvider: Send + Sync {
    fn name(&self) -> &'static str;

    async fn chat(&self, request: ChatRequest) -> anyhow::Result<ChatResponse>;

    async fn embed(&self, _model: &str, _texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        anyhow::bail!("this provider does not support embeddings")
    }

    async fn transcribe(
        &self,
        _model: &str,
        _audio: &[u8],
        _filename: &str,
    ) -> anyhow::Result<String> {
        anyhow::bail!("this provider does not support transcription")
    }

    async fn speak(&self, _model: &str, _text: &str) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("this provider does not support speech synthesis")
    }

    async fn image_generate(
        &self,
        _model: &str,
        _prompt: &str,
        _size: &str,
    ) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("this provider does not support image generation")
    }

    async fn stream(
        &self,
        request: ChatRequest,
        tx: UnboundedSender<StreamDelta>,
    ) -> anyhow::Result<ChatResponse>;
}
