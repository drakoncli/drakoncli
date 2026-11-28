//! OpenAI Chat Completions adapter.
//!
//! This adapter also serves every OpenAI-compatible endpoint (DeepSeek, Groq,
//! OpenRouter, LM Studio, vLLM, …) because they share the same wire format. The
//! only differences are the base URL, credential and default model, all of which
//! come from configuration.

use std::collections::BTreeMap;

use futures_util::{StreamExt, stream::BoxStream};
use serde_json::{Value, json};

use crate::llm::{
    client::{Capabilities, Completion, Provider, StreamEvent, TurnRequest},
    error::GatewayError,
    providers::{SseDecoder, build_client, http_error},
    types::{Content, Message, Role, StopReason, ToolCall, ToolSpec, Usage},
};

#[derive(Debug)]
pub struct OpenAiProvider {
    name: String,
    base_url: String,
    model_default: String,
    models: Vec<String>,
    api_key: Option<String>,
    headers: BTreeMap<String, String>,
    client: reqwest::Client,
    /// Set for endpoints that do not implement `stream_options`.
    send_stream_options: bool,
}

impl OpenAiProvider {
    pub fn new(
        name: impl Into<String>,
        base_url: impl Into<String>,
        api_key: Option<String>,
        default_model: impl Into<String>,
        models: Vec<String>,
        headers: BTreeMap<String, String>,
        timeout_secs: u64,
    ) -> Self {
        Self {
            name: name.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            model_default: default_model.into(),
            models,
            api_key,
            headers,
            client: build_client(timeout_secs),
            send_stream_options: true,
        }
    }

    /// Local runtimes such as LM Studio reject `stream_options`.
    pub fn without_stream_options(mut self) -> Self {
        self.send_stream_options = false;
        self
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }

    /// Translate a gateway message into an OpenAI chat message.
    fn encode_message(message: &Message) -> Value {
        match &message.content {
            Content::Text { text } => json!({
                "role": match message.role {
                    Role::System => "system",
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::Tool => "user",
                },
                "content": text,
            }),
            Content::ToolCalls { calls } => json!({
                "role": "assistant",
                "content": Value::Null,
                "tool_calls": calls.iter().map(|call| json!({
                    "id": call.id,
                    "type": "function",
                    "function": {
                        "name": call.name,
                        "arguments": call
                            .raw_arguments
                            .clone()
                            .unwrap_or_else(|| call.arguments.to_string()),
                    }
                })).collect::<Vec<_>>(),
            }),
            Content::ToolResult {
                call_id, output, ..
            } => json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": output,
            }),
        }
    }

    fn encode_tool(spec: &ToolSpec) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": spec.name,
                "description": spec.description,
                "parameters": spec.parameters,
            }
        })
    }

    fn build_body(&self, request: &TurnRequest<'_>) -> Value {
        let mut body = json!({
            "model": request.model,
            "messages": request.messages.iter().map(Self::encode_message).collect::<Vec<_>>(),
            "temperature": request.temperature,
            "max_tokens": request.max_output_tokens,
            "stream": true,
        });

        if self.send_stream_options {
            body["stream_options"] = json!({ "include_usage": true });
        }
        if !request.tools.is_empty() {
            body["tools"] = json!(
                request
                    .tools
                    .iter()
                    .map(Self::encode_tool)
                    .collect::<Vec<_>>()
            );
            body["tool_choice"] = json!("auto");
        }
        body
    }

    async fn send(&self, body: &Value) -> Result<reqwest::Response, GatewayError> {
        let mut builder = self.client.post(self.endpoint()).json(body);
        if let Some(key) = &self.api_key {
            builder = builder.bearer_auth(key);
        }
        for (key, value) in &self.headers {
            builder = builder.header(key, value);
        }

        let response = builder.send().await.map_err(|error| {
            if error.is_timeout() {
                GatewayError::Timeout {
                    provider: self.name.clone(),
                    seconds: 0,
                }
            } else {
                GatewayError::Transport {
                    provider: self.name.clone(),
                    message: error.to_string(),
                }
            }
        })?;

        let status = response.status();
        if !status.is_success() {
            let body = response.bytes().await.unwrap_or_default();
            return Err(http_error(&self.name, status.as_u16(), body).await);
        }
        Ok(response)
    }
}

/// Accumulator for streamed tool calls, which arrive fragmented across chunks.
#[derive(Default)]
struct ToolCallAccumulator {
    order: Vec<usize>,
    slots: Vec<(String, String, String, String)>,
}

impl ToolCallAccumulator {
    fn apply(&mut self, delta: &Value) {
        let Some(array) = delta.get("tool_calls").and_then(Value::as_array) else {
            return;
        };
        for entry in array {
            let index = entry.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let position = match self.order.iter().position(|slot| *slot == index) {
                Some(position) => position,
                None => {
                    self.order.push(index);
                    self.slots
                        .push((String::new(), String::new(), String::new(), String::new()));
                    self.slots.len() - 1
                }
            };
            let slot = &mut self.slots[position];
            if let Some(id) = entry.get("id").and_then(Value::as_str) {
                slot.0 = id.to_string();
            }
            if let Some(function) = entry.get("function") {
                if let Some(name) = function.get("name").and_then(Value::as_str) {
                    slot.1.push_str(name);
                }
                if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                    slot.3.push_str(arguments);
                }
            }
        }
    }

    fn finish(self) -> Vec<ToolCall> {
        self.slots
            .into_iter()
            .filter(|(_, name, _, _)| !name.is_empty())
            .map(|(id, name, _, raw)| {
                let id = if id.is_empty() {
                    format!("call_{name}_{}", uuid::Uuid::new_v4().simple())
                } else {
                    id
                };
                parse_tool_arguments(id, name, raw)
            })
            .collect()
    }
}

/// Parse tool arguments, preserving the raw text when it is not valid JSON.
///
/// Some providers double-encode arguments as a JSON string; unwrap one level
/// before giving up.
pub(in crate::llm) fn parse_tool_arguments(id: String, name: String, raw: String) -> ToolCall {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ToolCall {
            id,
            name,
            arguments: json!({}),
            raw_arguments: None,
        };
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::String(inner)) => match serde_json::from_str::<Value>(&inner) {
            Ok(parsed) => ToolCall {
                id,
                name,
                arguments: parsed,
                raw_arguments: None,
            },
            Err(_) => ToolCall {
                id,
                name,
                arguments: json!({}),
                raw_arguments: Some(inner),
            },
        },
        Ok(value) => ToolCall {
            id,
            name,
            arguments: value,
            raw_arguments: None,
        },
        Err(_) => ToolCall {
            id,
            name,
            arguments: json!({}),
            raw_arguments: Some(raw),
        },
    }
}

fn parse_usage(value: &Value) -> Option<Usage> {
    let usage = value.get("usage")?;
    if usage.is_null() {
        return None;
    }
    Some(Usage {
        input_tokens: usage
            .get("prompt_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens: usage
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    })
}

impl Provider for OpenAiProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn kind(&self) -> &str {
        "openai"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            streaming: true,
            tool_calls: true,
            usage: true,
        }
    }

    fn known_models(&self) -> Vec<String> {
        if self.models.is_empty() {
            vec![self.model_default.clone()]
        } else {
            self.models.clone()
        }
    }

    fn has_credentials(&self) -> bool {
        self.api_key.is_some()
    }

    fn stream<'a>(
        &'a self,
        request: TurnRequest<'a>,
    ) -> BoxStream<'a, Result<StreamEvent, GatewayError>> {
        let body = self.build_body(&request);

        Box::pin(async_stream::try_stream! {
            let response = self.send(&body).await?;
            let mut upstream = response.bytes_stream();
            let mut decoder = SseDecoder::new();

            let mut text = String::new();
            let mut tools = ToolCallAccumulator::default();
            let mut usage: Option<Usage> = None;
            let mut stop_reason: Option<StopReason> = None;
            let mut finished = false;

            while let Some(chunk) = upstream.next().await {
                let chunk = chunk.map_err(|error| GatewayError::Transport {
                    provider: self.name.clone(),
                    message: error.to_string(),
                })?;

                for event in decoder.push(&chunk) {
                    if event.trim() == "[DONE]" {
                        finished = true;
                        continue;
                    }
                    let Ok(payload) = serde_json::from_str::<Value>(&event) else {
                        continue;
                    };

                    if let Some(error) = payload.get("error") {
                        let message = error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("provider returned an error")
                            .to_string();
                        Err(GatewayError::Request {
                            provider: self.name.clone(),
                            message,
                        })?;
                    }

                    if let Some(found) = parse_usage(&payload) {
                        usage = Some(found);
                    }

                    let Some(choice) = payload
                        .get("choices")
                        .and_then(Value::as_array)
                        .and_then(|choices| choices.first())
                    else {
                        continue;
                    };

                    if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                        stop_reason = Some(StopReason::from_openai(reason));
                    }

                    let Some(delta) = choice.get("delta") else {
                        continue;
                    };

                    if let Some(reasoning) = delta
                        .get("reasoning_content")
                        .or_else(|| delta.get("reasoning"))
                        .and_then(Value::as_str)
                    {
                        if !reasoning.is_empty() {
                            yield StreamEvent::TextDelta(reasoning.to_string());
                        }
                    }

                    if let Some(content) = delta.get("content").and_then(Value::as_str) {
                        if !content.is_empty() {
                            text.push_str(content);
                            yield StreamEvent::TextDelta(content.to_string());
                        }
                    }

                    tools.apply(delta);
                }
            }

            // Flush any trailing event that lacked a terminator.
            for event in decoder.finish() {
                if event.trim() == "[DONE]" {
                    finished = true;
                    continue;
                }
                let Ok(payload) = serde_json::from_str::<Value>(&event) else {
                    continue;
                };
                if let Some(found) = parse_usage(&payload) {
                    usage = Some(found);
                }
                if let Some(choice) = payload.get("choices").and_then(Value::as_array).and_then(|c| c.first()) {
                    if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                        stop_reason = Some(StopReason::from_openai(reason));
                    }
                    if let Some(delta) = choice.get("delta") {
                        tools.apply(delta);
                    }
                }
            }

            let calls = tools.finish();
            for call in &calls {
                yield StreamEvent::ToolCall(call.clone());
            }

            // Some servers omit finish_reason on the final chunk.
            let stop_reason = stop_reason.or_else(|| {
                if !calls.is_empty() {
                    Some(StopReason::ToolUse)
                } else if finished || !text.is_empty() {
                    Some(StopReason::EndTurn)
                } else {
                    None
                }
            });

            yield StreamEvent::Done(Completion {
                text,
                tool_calls: calls,
                stop_reason,
                usage,
            });
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> OpenAiProvider {
        OpenAiProvider::new(
            "openai",
            "https://api.openai.com/v1",
            Some("test-key".into()),
            "gpt-4o",
            vec!["gpt-4o".into()],
            BTreeMap::new(),
            60,
        )
    }

    #[test]
    fn encodes_text_messages() {
        let encoded = OpenAiProvider::encode_message(&Message::user("hello"));
        assert_eq!(encoded["role"], "user");
        assert_eq!(encoded["content"], "hello");
    }

    #[test]
    fn encodes_tool_results_with_call_id() {
        let message = Message::tool_result(crate::llm::types::ToolResult::ok(
            "call_1",
            "read_file",
            "contents",
        ));
        let encoded = OpenAiProvider::encode_message(&message);
        assert_eq!(encoded["role"], "tool");
        assert_eq!(encoded["tool_call_id"], "call_1");
    }

    #[test]
    fn body_includes_tools_and_stream_flags() {
        let tools = vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: json!({"type": "object"}),
        }];
        let messages = vec![Message::user("hi")];
        let request = TurnRequest::new("gpt-4o", &messages).with_tools(&tools);
        let body = provider().build_body(&request);

        assert_eq!(body["stream"], true);
        assert_eq!(body["tools"][0]["function"]["name"], "read_file");
        assert_eq!(body["tool_choice"], "auto");
    }

    #[test]
    fn accumulates_fragmented_tool_calls() {
        let mut accumulator = ToolCallAccumulator::default();
        accumulator.apply(&json!({
            "tool_calls": [{
                "index": 0,
                "id": "call_a",
                "function": {"name": "read_file", "arguments": "{\"pa"}
            }]
        }));
        accumulator.apply(&json!({
            "tool_calls": [{
                "index": 0,
                "function": {"arguments": "th\":\"Cargo.toml\"}"}
            }]
        }));

        let calls = accumulator.finish();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[0].arguments["path"], "Cargo.toml");
        assert!(calls[0].raw_arguments.is_none());
    }

    #[test]
    fn preserves_invalid_tool_arguments() {
        let call = parse_tool_arguments("call_1".into(), "read_file".into(), "{ not json".into());
        assert_eq!(call.raw_arguments.as_deref(), Some("{ not json"));
        assert_eq!(call.arguments, json!({}));
    }

    #[test]
    fn parses_usage_shape() {
        let usage = parse_usage(&json!({
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        }))
        .expect("usage present");
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 5);
    }
}
