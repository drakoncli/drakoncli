//! Google Gemini adapter.
//!
//! Gemini's `generateContent` endpoint uses a `contents`/`parts` structure and
//! a `functionCall`/`functionResponse` part vocabulary. The adapter maps the
//! gateway types onto it. Streaming uses the `streamGenerateContent` endpoint
//! with `alt=sse`.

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
pub struct GeminiProvider {
    name: String,
    base_url: String,
    default_model: String,
    models: Vec<String>,
    api_key: Option<String>,
    headers: BTreeMap<String, String>,
    client: reqwest::Client,
}

impl GeminiProvider {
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

    fn endpoint(&self, model: &str) -> String {
        format!(
            "{}/models/{}:streamGenerateContent?alt=sse",
            self.base_url, model
        )
    }

    fn encode_message(message: &Message) -> Value {
        let role = match message.role {
            Role::System => "user",
            Role::User => "user",
            Role::Assistant => "model",
            Role::Tool => "user",
        };

        let parts: Vec<Value> = match &message.content {
            Content::Text { text } => vec![json!({ "text": text })],
            Content::ToolCalls { calls } => calls
                .iter()
                .map(|call| {
                    json!({
                        "functionCall": {
                            "name": call.name,
                            "args": call.arguments,
                        }
                    })
                })
                .collect(),
            Content::ToolResult {
                call_id,
                name,
                output,
                ..
            } => vec![json!({
                "functionResponse": {
                    "name": name,
                    "response": { "result": output },
                    "id": call_id,
                }
            })],
        };

        json!({ "role": role, "parts": parts })
    }

    fn build_body(&self, request: &TurnRequest<'_>) -> Value {
        let mut system_instruction: Option<String> = None;
        let mut contents: Vec<Value> = Vec::new();

        for message in request.messages {
            if message.role == Role::System {
                if let Content::Text { text } = &message.content {
                    system_instruction = Some(match system_instruction {
                        Some(existing) => format!("{existing}\n\n{text}"),
                        None => text.clone(),
                    });
                }
                continue;
            }
            contents.push(Self::encode_message(message));
        }

        let mut body = json!({
            "contents": contents,
            "generationConfig": {
                "temperature": request.temperature,
                "maxOutputTokens": request.max_output_tokens,
            },
        });

        if let Some(system) = system_instruction {
            body["systemInstruction"] = json!({ "parts": [{ "text": system }] });
        }

        if !request.tools.is_empty() {
            body["tools"] = json!([{
                "functionDeclarations": request
                    .tools
                    .iter()
                    .map(|spec: &ToolSpec| json!({
                        "name": spec.name,
                        "description": spec.description,
                        "parameters": spec.parameters,
                    }))
                    .collect::<Vec<_>>(),
            }]);
        }

        body
    }

    async fn send(&self, model: &str, body: &Value) -> Result<reqwest::Response, GatewayError> {
        let key = self
            .api_key
            .as_ref()
            .ok_or_else(|| GatewayError::MissingCredentials {
                provider: self.name.clone(),
                hint: "GEMINI_API_KEY".into(),
            })?;

        let mut builder = self
            .client
            .post(self.endpoint(model))
            .header("x-goog-api-key", key)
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

/// Accumulator for streamed function calls.
#[derive(Default)]
struct CallAccumulator {
    order: Vec<usize>,
    /// (name, partial_json)
    slots: Vec<(String, String)>,
}

impl CallAccumulator {
    fn slot_for(&mut self, index: usize) -> &mut (String, String) {
        let position = match self.order.iter().position(|slot| *slot == index) {
            Some(position) => position,
            None => {
                self.order.push(index);
                self.slots.push((String::new(), String::new()));
                self.slots.len() - 1
            }
        };
        &mut self.slots[position]
    }

    fn set_name(&mut self, index: usize, name: &str) {
        self.slot_for(index).0 = name.to_string();
    }

    fn append_json(&mut self, index: usize, fragment: &str) {
        self.slot_for(index).1.push_str(fragment);
    }

    fn finish(self) -> Vec<ToolCall> {
        self.slots
            .into_iter()
            .filter(|(name, _)| !name.is_empty())
            .map(|(name, raw)| {
                let id = format!("call_{name}_{}", uuid::Uuid::new_v4().simple());
                crate::llm::providers::openai::parse_tool_arguments(id, name, raw)
            })
            .collect()
    }
}

fn parse_usage(value: &Value) -> Option<Usage> {
    let usage = value.get("usageMetadata")?;
    Some(Usage {
        input_tokens: usage
            .get("promptTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens: usage
            .get("candidatesTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    })
}

impl Provider for GeminiProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn kind(&self) -> &str {
        "gemini"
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
        let model = request.model.to_string();

        Box::pin(async_stream::try_stream! {
            let response = self.send(&model, &body).await?;
            let mut upstream = response.bytes_stream();
            let mut decoder = SseDecoder::new();

            let mut text = String::new();
            let mut calls = CallAccumulator::default();
            let mut usage: Option<Usage> = None;
            let mut stop_reason: Option<StopReason> = None;

            while let Some(chunk) = upstream.next().await {
                let chunk = chunk.map_err(|error| GatewayError::Transport {
                    provider: self.name.clone(),
                    message: error.to_string(),
                })?;

                for event in decoder.push(&chunk) {
                    let Ok(payload) = serde_json::from_str::<Value>(&event) else {
                        continue;
                    };

                    if let Some(found) = parse_usage(&payload) {
                        usage = Some(found);
                    }

                    let Some(candidate) = payload
                        .get("candidates")
                        .and_then(Value::as_array)
                        .and_then(|candidates| candidates.first())
                    else {
                        continue;
                    };

                    if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                        stop_reason = Some(match reason {
                            "STOP" => StopReason::EndTurn,
                            "MAX_TOKENS" => StopReason::MaxTokens,
                            "SAFETY" | "RECITATION" => StopReason::ContentFilter,
                            _ => StopReason::Other,
                        });
                    }

                    let Some(parts) = candidate
                        .get("content")
                        .and_then(|content| content.get("parts"))
                        .and_then(Value::as_array)
                    else {
                        continue;
                    };

                    for part in parts {
                        if let Some(fragment) = part.get("text").and_then(Value::as_str) {
                            if !fragment.is_empty() {
                                text.push_str(fragment);
                                yield StreamEvent::TextDelta(fragment.to_string());
                            }
                        }
                        if let Some(function_call) = part.get("functionCall") {
                            let index = calls.order.len();
                            if let Some(name) =
                                function_call.get("name").and_then(Value::as_str)
                            {
                                calls.set_name(index, name);
                            }
                            if let Some(args) = function_call.get("args") {
                                calls.append_json(index, &args.to_string());
                            }
                        }
                    }
                }
            }

            for event in decoder.finish() {
                if let Ok(payload) = serde_json::from_str::<Value>(&event) {
                    if let Some(found) = parse_usage(&payload) {
                        usage = Some(found);
                    }
                }
            }

            let tool_calls = calls.finish();
            for call in &tool_calls {
                yield StreamEvent::ToolCall(call.clone());
            }

            let stop_reason = stop_reason.or_else(|| {
                if !tool_calls.is_empty() {
                    Some(StopReason::ToolUse)
                } else if !text.is_empty() {
                    Some(StopReason::EndTurn)
                } else {
                    None
                }
            });

            yield StreamEvent::Done(Completion {
                text,
                tool_calls,
                stop_reason,
                usage,
            });
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> GeminiProvider {
        GeminiProvider::new(
            "gemini",
            "https://generativelanguage.googleapis.com/v1beta",
            Some("test-key".into()),
            "gemini-2.0-flash",
            vec![],
            BTreeMap::new(),
            60,
        )
    }

    #[test]
    fn encodes_roles_and_parts() {
        let encoded = GeminiProvider::encode_message(&Message::user("hello"));
        assert_eq!(encoded["role"], "user");
        assert_eq!(encoded["parts"][0]["text"], "hello");

        let assistant = GeminiProvider::encode_message(&Message::assistant("done"));
        assert_eq!(assistant["role"], "model");
    }

    #[test]
    fn encodes_tool_calls_as_function_call_parts() {
        let message = Message::assistant_tool_calls(vec![ToolCall {
            id: "call_1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "x"}),
            raw_arguments: None,
        }]);
        let encoded = GeminiProvider::encode_message(&message);
        assert_eq!(encoded["role"], "model");
        assert_eq!(encoded["parts"][0]["functionCall"]["name"], "read_file");
        assert_eq!(encoded["parts"][0]["functionCall"]["args"]["path"], "x");
    }

    #[test]
    fn encodes_tool_results_as_function_response() {
        use crate::llm::types::ToolResult;
        let message = Message::tool_result(ToolResult::ok("call_1", "read_file", "data"));
        let encoded = GeminiProvider::encode_message(&message);
        assert_eq!(encoded["parts"][0]["functionResponse"]["name"], "read_file");
        assert_eq!(
            encoded["parts"][0]["functionResponse"]["response"]["result"],
            "data"
        );
    }

    #[test]
    fn system_instruction_is_hoisted() {
        let messages = vec![Message::system("be brief"), Message::user("hi")];
        let body = provider().build_body(&TurnRequest::new("gemini-2.0-flash", &messages));
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "be brief");
        assert_eq!(body["contents"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn body_encodes_function_declarations() {
        let tools = vec![ToolSpec {
            name: "grep".into(),
            description: "search".into(),
            parameters: json!({"type": "object"}),
        }];
        let messages = vec![Message::user("find")];
        let body = provider().build_body(&TurnRequest::new("gemini", &messages).with_tools(&tools));
        assert_eq!(body["tools"][0]["functionDeclarations"][0]["name"], "grep");
    }

    #[test]
    fn parses_usage_metadata() {
        let usage = parse_usage(&json!({
            "usageMetadata": {"promptTokenCount": 4, "candidatesTokenCount": 2}
        }))
        .expect("usage");
        assert_eq!(usage.input_tokens, 4);
        assert_eq!(usage.output_tokens, 2);
    }
}
