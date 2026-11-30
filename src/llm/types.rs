//! Provider-agnostic request/response types.
//!
//! These types are deliberately small. Provider adapters translate them into the
//! shapes each vendor expects, and translate vendor responses back. Anything
//! provider-specific (for example Anthropic content blocks) is resolved during
//! translation rather than leaking into the agent runtime.

use serde::{Deserialize, Serialize};

/// Conversation role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

/// A request to call a tool, as emitted by the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Provider-assigned identifier, echoed back in the tool result.
    pub id: String,
    pub name: String,
    /// Raw JSON arguments. Providers occasionally emit invalid JSON; adapters
    /// keep the original string so the runtime can report it back verbatim.
    pub arguments: serde_json::Value,
    /// Set when the provider emitted arguments that were not valid JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_arguments: Option<String>,
}

/// Structured payload of a message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Content {
    Text {
        text: String,
    },
    /// The model wants to invoke one or more tools.
    ToolCalls {
        calls: Vec<ToolCall>,
    },
    /// The result of a tool invocation, sent back to the model.
    ToolResult {
        call_id: String,
        name: String,
        output: String,
        is_error: bool,
    },
}

/// A single conversation message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    #[serde(flatten)]
    pub content: Content,
}

impl Message {
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: Content::Text { text: text.into() },
        }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: Content::Text { text: text.into() },
        }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: Content::Text { text: text.into() },
        }
    }

    pub fn assistant_tool_calls(calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content: Content::ToolCalls { calls },
        }
    }

    pub fn tool_result(result: ToolResult) -> Self {
        Self {
            role: Role::Tool,
            content: Content::ToolResult {
                call_id: result.call_id,
                name: result.name,
                output: result.output,
                is_error: result.is_error,
            },
        }
    }

    /// Concatenated text content, if any.
    pub fn text(&self) -> Option<&str> {
        match &self.content {
            Content::Text { text } => Some(text),
            _ => None,
        }
    }

    /// Tool calls in this message, if any.
    pub fn tool_calls(&self) -> &[ToolCall] {
        match &self.content {
            Content::ToolCalls { calls } => calls,
            _ => &[],
        }
    }

    /// Rough token estimate, used for budgeting before the provider reports usage.
    pub fn estimated_tokens(&self) -> usize {
        let chars = match &self.content {
            Content::Text { text } => text.chars().count(),
            Content::ToolCalls { calls } => calls
                .iter()
                .map(|call| call.name.len() + call.arguments.to_string().len())
                .sum(),
            Content::ToolResult { output, name, .. } => name.len() + output.chars().count(),
        };
        // ~4 characters per token is a reasonable English/code approximation and
        // is only used to decide when to compact, never for billing.
        chars / 4 + 4
    }
}

/// A tool invocation result routed back into the conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub call_id: String,
    pub name: String,
    pub output: String,
    pub is_error: bool,
}

impl ToolResult {
    pub fn ok(
        call_id: impl Into<String>,
        name: impl Into<String>,
        output: impl Into<String>,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            name: name.into(),
            output: output.into(),
            is_error: false,
        }
    }

    pub fn error(
        call_id: impl Into<String>,
        name: impl Into<String>,
        output: impl Into<String>,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            name: name.into(),
            output: output.into(),
            is_error: true,
        }
    }
}

/// A tool definition advertised to the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema describing the arguments object.
    pub parameters: serde_json::Value,
}

/// Why the model stopped generating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The model finished its turn.
    EndTurn,
    /// The model is waiting for tool results.
    ToolUse,
    /// The output token budget was exhausted.
    MaxTokens,
    /// A content filter intervened.
    ContentFilter,
    /// The provider reported something the gateway does not model.
    Other,
}

impl StopReason {
    pub fn from_openai(value: &str) -> Self {
        match value {
            "stop" => StopReason::EndTurn,
            "tool_calls" | "function_call" => StopReason::ToolUse,
            "length" => StopReason::MaxTokens,
            "content_filter" => StopReason::ContentFilter,
            _ => StopReason::Other,
        }
    }

    pub fn from_anthropic(value: &str) -> Self {
        match value {
            "end_turn" | "stop_sequence" => StopReason::EndTurn,
            "tool_use" => StopReason::ToolUse,
            "max_tokens" => StopReason::MaxTokens,
            "refusal" => StopReason::ContentFilter,
            _ => StopReason::Other,
        }
    }
}

/// Token accounting, when the provider reports it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl Usage {
    pub fn total(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_accessors() {
        let message = Message::user("hello");
        assert_eq!(message.text(), Some("hello"));
        assert!(message.tool_calls().is_empty());
    }

    #[test]
    fn tool_call_message_exposes_calls() {
        let call = ToolCall {
            id: "call_1".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({"path": "src/main.rs"}),
            raw_arguments: None,
        };
        let message = Message::assistant_tool_calls(vec![call.clone()]);
        assert_eq!(message.tool_calls(), &[call]);
        assert_eq!(message.text(), None);
    }

    #[test]
    fn token_estimate_grows_with_content() {
        let short = Message::user("hi");
        let long = Message::user("hi".repeat(400));
        assert!(long.estimated_tokens() > short.estimated_tokens());
    }

    #[test]
    fn stop_reasons_map_from_vendor_values() {
        assert_eq!(StopReason::from_openai("tool_calls"), StopReason::ToolUse);
        assert_eq!(
            StopReason::from_anthropic("max_tokens"),
            StopReason::MaxTokens
        );
        assert_eq!(StopReason::from_openai("bogus"), StopReason::Other);
    }
}
