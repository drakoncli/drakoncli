//! The gateway: retry, fallback and stream tee-ing on top of raw providers.
//!
//! `Gateway::run` is the only entry point the agent runtime uses. It owns three
//! policies that providers must not need to know about:
//!
//! * **Retry** — transient HTTP failures are retried with backoff, but only
//!   while the turn has not emitted anything the user could have seen.
//! * **Fallback** — if the primary provider fails before producing output, the
//!   next credentialed provider is tried with the same conversation.
//! * **Accounting** — usage and stop reason are normalized across providers.

use futures_util::{StreamExt, stream::BoxStream};

use crate::llm::{
    client::{Completion, Provider, StreamEvent, TurnRequest},
    error::ProviderError,
    registry::{Registry, Target},
    retry::RetryPolicy,
    types::Usage,
};

/// Events surfaced to the runtime.
#[derive(Debug, Clone)]
pub enum GatewayEvent {
    /// Text to display.
    Text(String),
    /// A parsed tool call.
    ToolCall(crate::llm::ToolCall),
    /// The turn completed.
    Done(Completion),
    /// A provider failed after output had already been emitted.
    Failed(ProviderError),
}

#[derive(Debug)]
pub struct Gateway {
    registry: Registry,
    policies: std::collections::BTreeMap<String, RetryPolicy>,
    /// How many fallback providers to try per turn.
    max_fallbacks: usize,
}

impl Gateway {
    pub fn new(registry: Registry, max_fallbacks: usize) -> Self {
        Self {
            registry,
            policies: Default::default(),
            max_fallbacks,
        }
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    pub fn set_retry_policy(&mut self, provider: impl Into<String>, policy: RetryPolicy) {
        self.policies.insert(provider.into(), policy);
    }

    fn policy_for(&self, provider: &str) -> RetryPolicy {
        self.policies
            .get(provider)
            .copied()
            .unwrap_or_else(|| RetryPolicy::new(3))
    }

    /// Execute a turn, applying retry and fallback.
    pub fn run<'a>(
        &'a self,
        target: &'a Target,
        request: TurnRequest<'a>,
    ) -> BoxStream<'a, GatewayEvent> {
        Box::pin(async_stream::stream! {
            let mut candidates: Vec<&dyn Provider> = Vec::new();
            match self.registry.get(&target.provider) {
                Some(provider) => candidates.push(provider),
                None => {
                    yield GatewayEvent::Failed(ProviderError::UnknownProvider(
                        target.provider.clone(),
                    ));
                    return;
                }
            }
            candidates.extend(self.registry.fallbacks_for(&target.provider, self.max_fallbacks));

            let mut last_error: Option<ProviderError> = None;

            for provider in candidates {
                let policy = self.policy_for(provider.name());
                let mut attempt = 0u32;

                loop {
                    let attempt_request = TurnRequest {
                        model: &target.model,
                        messages: request.messages,
                        tools: request.tools,
                        temperature: request.temperature,
                        max_output_tokens: request.max_output_tokens,
                    };

                    let mut stream = provider.stream(attempt_request);
                    let mut emitted = false;
                    let mut failure: Option<ProviderError> = None;
                    let mut finished = false;

                    while let Some(item) = stream.next().await {
                        match item {
                            Ok(StreamEvent::TextDelta(text)) => {
                                if !text.is_empty() {
                                    emitted = true;
                                    yield GatewayEvent::Text(text);
                                }
                            }
                            Ok(StreamEvent::ToolCall(call)) => {
                                emitted = true;
                                yield GatewayEvent::ToolCall(call);
                            }
                            Ok(StreamEvent::Done(completion)) => {
                                finished = true;
                                yield GatewayEvent::Done(completion);
                                break;
                            }
                            Err(error) => {
                                failure = Some(error);
                                break;
                            }
                        }
                    }

                    if finished {
                        return;
                    }

                    let Some(error) = failure else {
                        // Stream ended without a Done event.
                        let error = ProviderError::Protocol {
                            provider: provider.name().to_string(),
                            message: "stream ended without a completion".into(),
                        };
                        yield GatewayEvent::Failed(error);
                        return;
                    };

                    tracing::warn!(
                        provider = %provider.name(),
                        attempt = attempt + 1,
                        emitted,
                        error = %error,
                        "gateway turn failed"
                    );

                    if emitted {
                        // Cannot safely retry or fall back after partial output.
                        yield GatewayEvent::Failed(error);
                        return;
                    }

                    last_error = Some(error);
                    match self.policy_for(provider.name()).delay_for(attempt) {
                        Some(delay) if policy.max_attempts > 1 => {
                            tokio::time::sleep(delay).await;
                            attempt += 1;
                            continue;
                        }
                        _ => break,
                    }
                }

                // Move on to the next fallback provider, if any.
                tracing::warn!(
                    provider = %provider.name(),
                    "provider exhausted, trying fallback"
                );
            }

            yield GatewayEvent::Failed(last_error.unwrap_or_else(|| ProviderError::NotConfigured));
        })
    }

    /// Collect a whole turn without streaming, for sub-agents and tests.
    pub async fn complete(
        &self,
        target: &Target,
        request: TurnRequest<'_>,
    ) -> Result<Completion, ProviderError> {
        let mut stream = self.run(target, request);
        let mut text = String::new();
        let mut tool_calls = Vec::new();
        let mut usage: Option<Usage> = None;
        let mut stop_reason = None;

        while let Some(event) = stream.next().await {
            match event {
                GatewayEvent::Text(chunk) => text.push_str(&chunk),
                GatewayEvent::ToolCall(call) => tool_calls.push(call),
                GatewayEvent::Done(completion) => {
                    usage = completion.usage;
                    stop_reason = completion.stop_reason;
                    if text.is_empty() {
                        text = completion.text;
                    }
                    if tool_calls.is_empty() {
                        tool_calls = completion.tool_calls;
                    }
                    break;
                }
                GatewayEvent::Failed(error) => return Err(error),
            }
        }

        Ok(Completion {
            text,
            tool_calls,
            stop_reason,
            usage,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[tokio::test]
    async fn unknown_provider_reports_failure() {
        let registry = Registry::from_config(&Config::default());
        let gateway = Gateway::new(registry, 1);
        let target = Target {
            provider: "nope".into(),
            model: "x".into(),
        };
        let messages = vec![crate::llm::Message::user("hi")];
        let completion = gateway
            .complete(&target, TurnRequest::new("x", &messages))
            .await;
        assert!(matches!(completion, Err(ProviderError::UnknownProvider(_))));
    }
}
