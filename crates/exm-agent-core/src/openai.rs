//! Shared OpenAI-compatible chat-completions wire types and conversions.

use crate::{ChatMessage, ToolCall, ToolSpec};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Serialize)]
pub struct OpenAiToolDefinition {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub function: ToolSpec,
}

pub fn openai_function_tools(specs: &[ToolSpec]) -> Vec<OpenAiToolDefinition> {
    specs
        .iter()
        .cloned()
        .map(|function| OpenAiToolDefinition {
            kind: "function",
            function,
        })
        .collect()
}

/// Convert one message without allocating a temporary message list.
pub fn openai_chat_message(message: &ChatMessage) -> Value {
    if !message.tool_calls.is_empty() {
        let calls: Vec<Value> = message
            .tool_calls
            .iter()
            .map(|call| {
                json!({
                    "id": call.id,
                    "type": "function",
                    "function": {
                        "name": call.name,
                        "arguments": serde_json::to_string(&call.arguments).unwrap_or_default(),
                    }
                })
            })
            .collect();
        json!({
            "role": message.role,
            "content": if message.content.is_empty() { Value::Null } else { json!(message.content) },
            "tool_calls": calls,
        })
    } else if message.role == "tool" {
        let mut result = json!({
            "role": "tool",
            "tool_call_id": message.tool_call_id.as_deref().unwrap_or_default(),
            "content": message.content,
        });
        if let Some(name) = &message.name {
            result["name"] = json!(name);
        }
        result
    } else if !message.images.is_empty() {
        let mut parts = Vec::new();
        if !message.content.is_empty() {
            parts.push(json!({ "type": "text", "text": message.content }));
        }
        parts.extend(
            message
                .images
                .iter()
                .map(|url| json!({ "type": "image_url", "image_url": { "url": url } })),
        );
        json!({ "role": message.role, "content": parts })
    } else {
        json!({ "role": message.role, "content": message.content })
    }
}

/// Convert provider-independent messages into OpenAI chat-completions JSON.
pub fn openai_chat_messages(messages: &[ChatMessage]) -> Vec<Value> {
    messages.iter().map(openai_chat_message).collect()
}

#[derive(Serialize)]
pub struct OpenAiChatCompletionRequest<'a> {
    pub model: &'a str,
    pub messages: &'a [Value],
    pub temperature: f32,
    pub tools: &'a [OpenAiToolDefinition],
    pub tool_choice: &'static str,
}

#[derive(Debug, Deserialize)]
pub struct OpenAiChatCompletionResponse {
    pub choices: Vec<OpenAiChoice>,
}

#[derive(Debug, Deserialize)]
pub struct OpenAiChoice {
    pub message: OpenAiAssistantMessage,
}

#[derive(Debug, Deserialize)]
pub struct OpenAiAssistantMessage {
    pub content: Option<String>,
    pub tool_calls: Option<Vec<OpenAiToolCall>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAiToolCall {
    #[serde(default)]
    pub id: String,
    #[serde(rename = "type", default = "function_type")]
    pub kind: String,
    pub function: OpenAiToolFunction,
}

impl OpenAiToolCall {
    pub fn into_protocol_call(self) -> ToolCall {
        ToolCall {
            id: self.id,
            name: self.function.name,
            arguments: serde_json::from_str(&self.function.arguments).unwrap_or(Value::Null),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAiToolFunction {
    pub name: String,
    #[serde(default)]
    pub arguments: String,
}

fn function_type() -> String {
    "function".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_tool_calls_to_openai_wire_shape() {
        let mut message = ChatMessage::assistant("");
        message.tool_calls.push(ToolCall {
            id: "call-1".into(),
            name: "read_file".into(),
            arguments: json!({ "path": "src/main.rs" }),
        });
        let wire = openai_chat_messages(&[message]);
        assert_eq!(wire[0]["tool_calls"][0]["type"], "function");
        assert_eq!(
            wire[0]["tool_calls"][0]["function"]["arguments"],
            "{\"path\":\"src/main.rs\"}"
        );
    }

    #[test]
    fn single_and_batch_messages_keep_optional_names_and_image_only_parts() {
        let mut result = ChatMessage::tool_result("call-1", "done");
        result.name = Some("read_file".into());
        let mut user = ChatMessage::user("");
        user.images.push("https://example.test/a.png".into());
        let expected = vec![
            json!({"role":"tool", "name":"read_file", "tool_call_id":"call-1", "content":"done"}),
            json!({"role":"user", "content":[{"type":"image_url", "image_url":{"url":"https://example.test/a.png"}}]}),
        ];
        assert_eq!(openai_chat_message(&result), expected[0]);
        assert_eq!(openai_chat_message(&user), expected[1]);
        assert_eq!(openai_chat_messages(&[result, user]), expected);
    }

    #[test]
    fn creates_shared_function_tool_definitions() {
        let definitions = openai_function_tools(&[ToolSpec {
            name: "list_files".into(),
            description: "List files".into(),
            parameters: json!({ "type": "object" }),
        }]);
        let value = serde_json::to_value(definitions).unwrap();
        assert_eq!(value[0]["type"], "function");
        assert_eq!(value[0]["function"]["name"], "list_files");
    }
}
