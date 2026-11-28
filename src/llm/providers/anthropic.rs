//! Anthropic Messages API adapter.
//!
//! Anthropic differs from OpenAI in three ways that matter here:
//! * the system prompt is a top-level field rather than a message;
//! * content is a list of typed blocks;
//! * tool results are `tool_result` content blocks inside a user message.
//!
//! The adapter normalizes all three so the agent runtime sees one vocabulary.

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
pub struct AnthropicProvider {
    name: String,
    base_url: String,
    default_model: String,
    models: Vec<String>,
    api_key: Option<String>,
    headers: BTreeMap<String, String>,
    client: reqwest::Client,
}

impl AnthropicProvider {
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
            default_model: default_model.into(),
            models,
            api_key,
            headers,
            client: build_client(timeout_secs),
        }
    }

    fn endpoint(&self) -> String {
        format!("{}/messages", self.base_url)
    }

    /// Split gateway messages into a system prompt plus Anthropic messages.
    fn encode_messages(messages: &[Message]) -> (String, Vec<Value>) {
        let mut system = String::new();
        let mut encoded: Vec<Value> = Vec::new();

        for message in messages {
            match (&message.role, &message.content) {
                (Role::System, Content::Text { text }) => {
                    if !system.is_empty() {
                        system.push_str("\n\n");
                    }
                    system.push_str(text);
                }
                (Role::User, Content::Text { text }) => {
                    encoded.push(json!({
                        "role": "user",
                        "content": [{ "type": "text", "text": text }],
                    }));
                }
                (Role::Assistant, Content::Text { text }) => {
                    encoded.push(json!({
                        "role": "assistant",
                        "content": [{ "type": "text", "text": text }],
                    }));
                }
                (Role::Assistant, Content::ToolCalls { calls }) => {
                    // Anthropic requires the assistant turn to carry the tool_use
                    // blocks verbatim, including optional leading text.
                    let blocks: Vec<Value> = calls
                        .iter()
                        .map(|call| {
                            json!({
                                "type": "tool_use",
                                "id": call.id,
                                "name": call.name,
                                "input": call.arguments,
                            })
                        })
                        .collect();
                    encoded.push(json!({ "role": "assistant", "content": blocks }));
                }
                (
                    Role::Tool,
                    Content::ToolResult {
                        call_id,
                        output,
                        is_error,
                        ..
                    },
                ) => {
                    let block = json!({
                        "type": "tool_result",
                        "tool_use_id": call_id,
                        "content": output,
                        "is_error": is_error,
                    });
                    // Consecutive tool results must be merged into a single user
                    // turn; the API rejects multiple user turns in a row.
                    match encoded.last_mut() {
                        Some(last)
                            if last["role"] == "user"
                                && last["content"].as_array().is_some_and(|blocks| {
                                    blocks.iter().any(|b| b["type"] == "tool_result")
                                }) =>
                        {
                            if let Some(blocks) = last["content"].as_array_mut() {
                                blocks.push(block);
                            }
                        }
                        _ => encoded.push(json!({ "role": "user", "content": [block] })),
                    }
                }
                // A tool-role message carrying plain text is not valid Anthropic
                // input; surface it as user text rather than dropping content.
                (Role::Tool, Content::Text { text }) => {
                    encoded.push(json!({
                        "role": "user",
                        "content": [{ "type": "text", "text": text }],
                    }));
                }
                (Role::System, other) => {
                    system.push_str(&format!("\n\n{other:?}"));
                }
                // Role/content combinations the runtime never produces. Encode
                // them as plain text so no content is silently dropped.
                (_, other) => {
                    let text = match other {
                        Content::Text { text } => text.clone(),
                        other => format!("{other:?}"),
                    };
                    encoded.push(json!({
                        "role": "user",
                        "content": [{ "type": "text", "text": text }],
                    }));
                }
            }
        }

        (system, encoded)
    }

    fn build_body(&self, request: &TurnRequest<'_>) -> Value {
        let (system, messages) = Self::encode_messages(request.messages);
        let mut body = json!({
            "model": request.model,
            "messages": messages,
            "max_tokens": request.max_output_tokens,
            "temperature": request.temperature,
            "stream": true,
        });
        if !system.is_empty() {
            body["system"] = json!(system);
        }
        if !request.tools.is_empty() {
            body["tools"] = json!(
                request
                    .tools
                    .iter()
                    .map(|spec: &ToolSpec| json!({
                        "name": spec.name,
                        "description": spec.description,
                        "input_schema": spec.parameters,
                    }))
                    .collect::<Vec<_>>()
            );
        }
        body
    }

    async fn send(&self, body: &Value) -> Result<reqwest::Response, GatewayError> {
        let key = self
            .api_key
            .as_ref()
            .ok_or_else(|| GatewayError::MissingCredentials {
                provider: self.name.clone(),
                hint: "ANTHROPIC_API_KEY".into(),
            })?;

        let mut builder = self
            .client
            .post(self.endpoint())
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01")
            .json(body);
        for (header, value) in &self.headers {
            builder = builder.header(header, value);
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

/// Accumulator for streamed `tool_use` blocks.
#[derive(Default)]
struct BlockAccumulator {
    order: Vec<usize>,
    /// (id, name, partial_json)
    slots: Vec<(String, String, String)>,
}

impl BlockAccumulator {
    fn slot_for(&mut self, index: usize) -> &mut (String, String, String) {
        let position = match self.order.iter().position(|slot| *slot == index) {
            Some(position) => position,
            None => {
                self.order.push(index);
                self.slots
                    .push((String::new(), String::new(), String::new()));
                self.slots.len() - 1
            }
        };
        &mut self.slots[position]
    }

    fn start(&mut self, index: usize, id: &str, name: &str) {
        let slot = self.slot_for(index);
        slot.0 = id.to_string();
        slot.1 = name.to_string();
    }

    fn append_json(&mut self, index: usize, fragment: &str) {
        self.slot_for(index).2.push_str(fragment);
    }

    fn finish(self) -> Vec<ToolCall> {
        self.slots
            .into_iter()
            .filter(|(_, name, _)| !name.is_empty())
            .map(|(id, name, raw)| {
                crate::llm::providers::openai::parse_tool_arguments(id, name, raw)
            })
            .collect()
    }
}

fn parse_usage(value: &Value) -> Option<Usage> {
    let usage = value.get("usage")?;
    if usage.is_null() {
        return None;
    }
    Some(Usage {
        input_tokens: usage
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens: usage
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    })
}

/// Mutable state carried across stream events.
#[derive(Default)]
struct StreamState {
    text: String,
    tools: BlockAccumulator,
    usage: Option<Usage>,
    stop_reason: Option<StopReason>,
    active_tool_block: Option<usize>,
}

/// Apply one Anthropic stream event, returning any new text to emit.
fn apply_event(
    provider: &str,
    payload: &Value,
    state: &mut StreamState,
) -> Result<Vec<String>, GatewayError> {
    let kind = payload
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut deltas = Vec::new();

    match kind {
        "message_start" => {
            if let Some(found) = payload.get("message").and_then(parse_usage) {
                state.usage = Some(found);
            }
        }
        "content_block_start" => {
            let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            if let Some(block) = payload.get("content_block") {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(initial) = block.get("text").and_then(Value::as_str) {
                            if !initial.is_empty() {
                                state.text.push_str(initial);
                                deltas.push(initial.to_string());
                            }
                        }
                    }
                    Some("tool_use") => {
                        let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        state.tools.start(index, id, name);
                        state.active_tool_block = Some(index);
                    }
                    _ => {}
                }
            }
        }
        "content_block_delta" => {
            let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            if let Some(delta) = payload.get("delta") {
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(fragment) = delta.get("text").and_then(Value::as_str) {
                            state.text.push_str(fragment);
                            deltas.push(fragment.to_string());
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(fragment) = delta.get("partial_json").and_then(Value::as_str) {
                            state.tools.append_json(index, fragment);
                        }
                    }
                    // Extended-thinking deltas are surfaced as text so the user
                    // can see progress; they are not part of the final answer.
                    Some("thinking_delta") => {
                        if let Some(fragment) = delta.get("thinking").and_then(Value::as_str) {
                            deltas.push(fragment.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        "message_delta" => {
            if let Some(found) = parse_usage(payload) {
                match &mut state.usage {
                    Some(existing) => existing.output_tokens = found.output_tokens,
                    None => state.usage = Some(found),
                }
            }
            if let Some(reason) = payload
                .get("delta")
                .and_then(|delta| delta.get("stop_reason"))
                .and_then(Value::as_str)
            {
                state.stop_reason = Some(StopReason::from_anthropic(reason));
            }
        }
        "error" => {
            let message = payload
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("anthropic returned an error")
                .to_string();
            return Err(GatewayError::Request {
                provider: provider.to_string(),
                message,
            });
        }
        _ => {}
    }

    Ok(deltas)
}

impl Provider for AnthropicProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn kind(&self) -> &str {
        "anthropic"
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
            vec![self.default_model.clone()]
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
            let mut state = StreamState::default();

            while let Some(chunk) = upstream.next().await {
                let chunk = chunk.map_err(|error| GatewayError::Transport {
                    provider: self.name.clone(),
                    message: error.to_string(),
                })?;

                for event in decoder.push(&chunk) {
                    let Ok(payload) = serde_json::from_str::<Value>(&event) else {
                        continue;
                    };
                    for delta in apply_event(&self.name, &payload, &mut state)? {
                        if !delta.is_empty() {
                            yield StreamEvent::TextDelta(delta);
                        }
                    }
                }
            }

            for event in decoder.finish() {
                if let Ok(payload) = serde_json::from_str::<Value>(&event) {
                    for delta in apply_event(&self.name, &payload, &mut state)? {
                        if !delta.is_empty() {
                            yield StreamEvent::TextDelta(delta);
                        }
                    }
                }
            }

            let StreamState { text, tools, usage, stop_reason, .. } = state;
            let calls = tools.finish();
            for call in &calls {
                yield StreamEvent::ToolCall(call.clone());
            }

            let stop_reason = stop_reason.or_else(|| {
                if !calls.is_empty() {
                    Some(StopReason::ToolUse)
                } else if !text.is_empty() {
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

    fn provider() -> AnthropicProvider {
        AnthropicProvider::new(
            "anthropic",
            "https://api.anthropic.com/v1",
            Some("test-key".into()),
            "claude-sonnet-4-20250514",
            vec![],
            BTreeMap::new(),
            60,
        )
    }

    #[test]
    fn system_messages_are_hoisted() {
        let messages = vec![Message::system("be terse"), Message::user("hi")];
        let (system, encoded) = AnthropicProvider::encode_messages(&messages);

        assert_eq!(system, "be terse");
        assert_eq!(encoded.len(), 1);
        assert_eq!(encoded[0]["role"], "user");
        assert_eq!(encoded[0]["content"][0]["type"], "text");
    }

    #[test]
    fn tool_results_merge_into_one_user_turn() {
        use crate::llm::types::ToolResult;
        let messages = vec![
            Message::assistant_tool_calls(vec![
                ToolCall {
                    id: "t1".into(),
                    name: "read_file".into(),
                    arguments: json!({}),
                    raw_arguments: None,
                },
                ToolCall {
                    id: "t2".into(),
                    name: "list_dir".into(),
                    arguments: json!({}),
                    raw_arguments: None,
                },
            ]),
            Message::tool_result(ToolResult::ok("t1", "read_file", "a")),
            Message::tool_result(ToolResult::ok("t2", "list_dir", "b")),
        ];

        let (_, encoded) = AnthropicProvider::encode_messages(&messages);
        assert_eq!(
            encoded.len(),
            2,
            "assistant turn then a single merged user turn"
        );
        let blocks = encoded[1]["content"].as_array().expect("blocks");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["tool_use_id"], "t1");
        assert_eq!(blocks[1]["tool_use_id"], "t2");
    }

    #[test]
    fn tool_use_blocks_preserve_ids() {
        let messages = vec![Message::assistant_tool_calls(vec![ToolCall {
            id: "toolu_1".into(),
            name: "shell".into(),
            arguments: json!({"command": "ls"}),
            raw_arguments: None,
        }])];
        let (_, encoded) = AnthropicProvider::encode_messages(&messages);
        assert_eq!(encoded[0]["content"][0]["type"], "tool_use");
        assert_eq!(encoded[0]["content"][0]["id"], "toolu_1");
        assert_eq!(encoded[0]["content"][0]["input"]["command"], "ls");
    }

    #[test]
    fn body_encodes_tools_as_input_schema() {
        let tools = vec![ToolSpec {
            name: "grep".into(),
            description: "search".into(),
            parameters: json!({"type": "object"}),
        }];
        let messages = vec![Message::user("find it")];
        let body = provider().build_body(&TurnRequest::new("claude", &messages).with_tools(&tools));

        assert_eq!(body["tools"][0]["name"], "grep");
        assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(body["stream"], true);
    }

    #[test]
    fn accumulates_streamed_tool_json_fragments() {
        let mut accumulator = BlockAccumulator::default();
        accumulator.start(1, "toolu_9", "edit_file");
        accumulator.append_json(1, "{\"path\":\"a.rs\",");
        accumulator.append_json(1, "\"content\":\"x\"}");

        let calls = accumulator.finish();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "toolu_9");
        assert_eq!(calls[0].arguments["path"], "a.rs");
    }

    #[test]
    fn parses_usage_shape() {
        let usage = parse_usage(&json!({
            "usage": {"input_tokens": 7, "output_tokens": 3}
        }))
        .expect("usage");
        assert_eq!(usage.input_tokens, 7);
        assert_eq!(usage.output_tokens, 3);
    }
}
