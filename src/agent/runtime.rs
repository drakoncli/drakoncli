//! The adaptive agent loop.
//!
//! Each iteration:
//! 1. The model receives the conversation plus tool advertisements.
//! 2. Text deltas are forwarded live to the event sink.
//! 3. Tool calls are executed through the registry (permission-checked, bounded).
//! 4. Results are appended as tool messages; loop guard and budget are updated.
//! 5. The loop continues until the model stops calling tools, a limit is hit, or
//!    the task is cancelled.
//!
//! There is no fixed plan phase. Whether the agent explores, plans, edits or
//! verifies is the model's decision each turn; the runtime only enforces limits
//! and injects corrective notices when the model goes in circles.

use std::{sync::Arc, time::Instant};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    agent::{
        budget::TokenBudget,
        context::ContextManager,
        events::{AgentEvent, ToolStatus, tool_completed},
        loop_guard::LoopGuard,
        state::{TaskState, TaskStatus, ToolRecord},
    },
    config::Settings,
    error::ProviderError,
    llm::{Gateway, GatewayEvent, Message, StopReason, Target, ToolCall, ToolSpec, TurnRequest},
    tools::{context::ToolContext, registry::ToolRegistry},
};

/// Limits and knobs for one agent run.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub max_steps: usize,
    pub max_tool_calls: usize,
    pub max_output_tokens: u32,
    pub temperature: f32,
    pub context_budget_tokens: usize,
    /// Recent turns preserved verbatim during compaction.
    pub keep_recent: usize,
    /// Loop-guard thresholds.
    pub loop_nudge_after: usize,
    pub loop_abort_after: usize,
    /// Tools advertised to the model (subset of the registry).
    pub tool_filter: Option<Vec<String>>,
}

impl AgentConfig {
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            max_steps: settings.config.agent.max_steps,
            max_tool_calls: settings.config.agent.max_tool_calls,
            max_output_tokens: settings.config.agent.max_output_tokens,
            temperature: settings.config.agent.temperature,
            context_budget_tokens: settings.config.agent.context_budget_tokens,
            keep_recent: 6,
            loop_nudge_after: 3,
            loop_abort_after: 6,
            tool_filter: None,
        }
    }
}

/// A task handed to the agent.
#[derive(Debug, Clone)]
pub struct TaskRequest {
    pub id: String,
    pub objective: String,
    /// Preceding conversation, when resuming a session.
    pub history: Vec<Message>,
    /// Extra system-prompt fragments (sub-agent role, recalled memory).
    pub system_extras: Vec<String>,
}

impl TaskRequest {
    pub fn new(id: impl Into<String>, objective: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            objective: objective.into(),
            history: Vec::new(),
            system_extras: Vec::new(),
        }
    }
}

/// The final result of a task.
#[derive(Debug, Clone)]
pub struct AgentOutcome {
    pub status: TaskStatus,
    pub answer: Option<String>,
    pub report: String,
    pub steps: usize,
    pub tool_calls: usize,
    pub touched_files: Vec<String>,
    pub warnings: Vec<String>,
}

/// The agent runtime.
#[derive(Debug)]
pub struct Agent {
    gateway: Arc<Gateway>,
    target: Target,
    tools: Arc<ToolRegistry>,
    ctx: ToolContext,
    config: AgentConfig,
    cancel: CancellationToken,
}

impl Agent {
    pub fn new(
        gateway: Arc<Gateway>,
        target: Target,
        tools: Arc<ToolRegistry>,
        ctx: ToolContext,
        config: AgentConfig,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            gateway,
            target,
            tools,
            ctx,
            config,
            cancel,
        }
    }

    pub fn config(&self) -> &AgentConfig {
        &self.config
    }

    pub fn tools(&self) -> &ToolRegistry {
        &self.tools
    }

    pub fn context(&self) -> &ToolContext {
        &self.ctx
    }

    pub fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }

    /// Tool advertisements for the model.
    pub fn tool_specs(&self) -> Vec<ToolSpec> {
        let names: Option<Vec<&str>> = self
            .config
            .tool_filter
            .as_ref()
            .map(|filter| filter.iter().map(String::as_str).collect());
        self.tools.specs(names.as_deref())
    }

    /// Run a task to completion, streaming events to `events`.
    ///
    /// This is the only place the conversation is mutated. Errors from the
    /// provider or the runtime are reported through the sink and reflected in
    /// the returned status; the function itself does not fail on recoverable
    /// problems, because callers need the report either way.
    pub async fn run(
        &self,
        request: TaskRequest,
        events: mpsc::UnboundedSender<AgentEvent>,
    ) -> AgentOutcome {
        let mut state = TaskState::new(&request.id, &request.objective);
        state.start();
        let _ = events.send(AgentEvent::TaskStarted {
            id: state.id.clone(),
            objective: state.objective.clone(),
        });

        let specs = self.tool_specs();
        let mut context = ContextManager::new(
            self.build_system_prompt(&request),
            TokenBudget::new(self.config.context_budget_tokens),
            self.config.keep_recent,
        );
        context.set_overhead(&specs);
        context.push_all(request.history);
        context.push(Message::user(request.objective.clone()));

        let mut guard = LoopGuard::new(self.config.loop_nudge_after, self.config.loop_abort_after);
        // Start non-terminal so the loop keeps going until the model answers,
        // a limit trips, or the task is cancelled/failed. A terminal status is
        // only set deliberately inside the loop.
        let mut outcome_status = TaskStatus::Running;
        let mut answer: Option<String> = None;

        while state.steps < self.config.max_steps {
            if self.cancel.is_cancelled() {
                outcome_status = TaskStatus::Cancelled;
                answer = Some("Cancelled by user.".to_string());
                break;
            }

            state.steps += 1;

            // Compact before the request so we never exceed the provider window.
            if let Some((before_m, after_m, before_t, after_t)) = context.maybe_compact() {
                let _ = events.send(AgentEvent::ContextCompacted {
                    before_messages: before_m,
                    after_messages: after_m,
                    before_tokens: before_t,
                    after_tokens: after_t,
                });
            }

            let request_turn = TurnRequest {
                model: &self.target.model,
                messages: context.messages(),
                tools: &specs,
                temperature: self.config.temperature,
                max_output_tokens: self.config.max_output_tokens,
            };

            let mut turn_text = String::new();
            let mut turn_calls: Vec<ToolCall> = Vec::new();
            let mut turn_stop: Option<StopReason> = None;
            let mut turn_failed: Option<String> = None;

            {
                // The stream borrows `context` for its lifetime, so it is scoped
                // here and dropped before the conversation is mutated below.
                let mut stream =
                    futures_util::StreamExt::boxed(self.gateway.run(&self.target, request_turn));
                while let Some(event) = futures_util::StreamExt::next(&mut stream).await {
                    match event {
                        GatewayEvent::Text(delta) => {
                            turn_text.push_str(&delta);
                            let _ = events.send(AgentEvent::AssistantText { delta });
                        }
                        GatewayEvent::ToolCall(call) => turn_calls.push(call),
                        GatewayEvent::Done(completion) => {
                            if turn_text.is_empty() && !completion.text.is_empty() {
                                turn_text = completion.text.clone();
                                let _ = events.send(AgentEvent::AssistantText {
                                    delta: completion.text.clone(),
                                });
                            }
                            turn_calls = completion.tool_calls.clone();
                            turn_stop = completion.stop_reason;
                            if let Some(usage) = completion.usage {
                                state.record_usage(usage.input_tokens, usage.output_tokens);
                            }
                            break;
                        }
                        GatewayEvent::Failed(error) => {
                            turn_failed = Some(describe_provider_error(&error));
                            break;
                        }
                    }
                }
            }

            if let Some(message) = turn_failed {
                let _ = events.send(AgentEvent::Error {
                    message: message.clone(),
                });
                outcome_status = TaskStatus::Failed;
                state.warn(message);
                break;
            }

            let _ = events.send(AgentEvent::TurnCompleted {
                step: state.steps,
                text_len: turn_text.chars().count(),
                tool_call_count: turn_calls.len(),
            });

            // Record the assistant turn verbatim, so the provider sees the
            // tool_use blocks it produced.
            if turn_calls.is_empty() {
                context.push(Message::assistant(turn_text.clone()));
            } else {
                if !turn_text.trim().is_empty() {
                    context.push(Message::assistant(turn_text.clone()));
                }
                context.push(Message::assistant_tool_calls(turn_calls.clone()));
            }

            if turn_calls.is_empty() {
                // No tool calls means the turn is final. An empty answer is
                // usually a provider truncation, so report it rather than
                // silently claiming success.
                if turn_text.trim().is_empty() {
                    state.warn("the model returned an empty response with no tool calls");
                    outcome_status = TaskStatus::Failed;
                    answer = Some(
                        "The model returned no answer and requested no tools. \
                         This usually means a provider error or an unsupported model."
                            .to_string(),
                    );
                } else {
                    answer = Some(turn_text.clone());
                    outcome_status = TaskStatus::Completed;
                    if turn_stop == Some(StopReason::MaxTokens) {
                        state.warn(
                            "the final answer was truncated by the output token limit".to_string(),
                        );
                    }
                }
                break;
            }

            // Execute tool calls sequentially. Parallel execution would race on
            // the filesystem and make the conversation order nondeterministic.
            for call in &turn_calls {
                if self.cancel.is_cancelled() {
                    outcome_status = TaskStatus::Cancelled;
                    break;
                }
                if state.tool_calls >= self.config.max_tool_calls {
                    state.warn(format!(
                        "tool call limit ({}) reached; stopping",
                        self.config.max_tool_calls
                    ));
                    outcome_status = TaskStatus::BudgetExhausted;
                    break;
                }

                // Loop detection: nudge first, abort on persistent futile repeats.
                if let Some(repetition) = guard.observe(call) {
                    let description = repetition.description();
                    let _ = events.send(AgentEvent::LoopDetected {
                        description: description.clone(),
                    });
                    context.nudge(format!(
                        "Detected {description}. Stop repeating it and try a different approach; \
                         if it keeps failing, report the failure instead."
                    ));
                }
                if guard.should_abort(call) {
                    state.warn(format!(
                        "aborted: repeated failing calls to `{}`",
                        call.name
                    ));
                    outcome_status = TaskStatus::AbortedLoop;
                    break;
                }

                let _ = events.send(AgentEvent::ToolStarted {
                    call_id: call.id.clone(),
                    tool: call.name.clone(),
                    arguments: call.arguments.clone(),
                    status: ToolStatus::Running,
                });

                let started = Instant::now();
                let allowed = self
                    .config
                    .tool_filter
                    .as_ref()
                    .is_none_or(|filter| filter.iter().any(|name| name == &call.name));
                let dispatch = if allowed {
                    self.tools.dispatch(&self.ctx, call).await
                } else {
                    Err(crate::error::ToolError::Denied(format!(
                        "tool `{}` is not allowed for this agent",
                        call.name
                    )))
                };
                let duration_ms = started.elapsed().as_millis() as u64;

                match dispatch {
                    Ok(dispatch) => {
                        state.record_tool(ToolRecord {
                            tool: call.name.clone(),
                            arguments: call.arguments.clone(),
                            is_error: dispatch.output.is_error,
                            duration_ms,
                        });
                        guard.record_outcome(call, dispatch.output.is_error);

                        for path in &dispatch.output.touched_files {
                            state.touch_file(path.clone());
                        }

                        let result = dispatch.output.clone();
                        context.push(Message::tool_result(crate::llm::ToolResult {
                            call_id: call.id.clone(),
                            name: call.name.clone(),
                            output: result.content.clone(),
                            is_error: result.is_error,
                        }));
                        let _ = events.send(tool_completed(call, result, started));
                    }
                    Err(error) => {
                        // Environment-level failure: record it, tell the model,
                        // and continue — one broken tool should not kill the task.
                        let message = error.to_string();
                        tracing::warn!(tool = %call.name, error = %message, "tool execution failed");
                        state.record_tool(ToolRecord {
                            tool: call.name.clone(),
                            arguments: call.arguments.clone(),
                            is_error: true,
                            duration_ms,
                        });
                        guard.record_outcome(call, true);

                        let result = crate::llm::ToolResult::error(
                            &call.id,
                            &call.name,
                            format!("tool execution error: {message}"),
                        );
                        context.push(Message::tool_result(result.clone()));
                        let _ = events.send(AgentEvent::ToolCompleted {
                            call_id: call.id.clone(),
                            tool: call.name.clone(),
                            status: ToolStatus::Failed,
                            output: crate::tools::output::ToolOutput::error(result.output.clone()),
                            duration_ms,
                        });
                    }
                }
            }

            if outcome_status.is_terminal() {
                break;
            }
        }

        if !outcome_status.is_terminal() {
            state.warn(format!(
                "step limit ({}) reached without a final answer",
                self.config.max_steps
            ));
            outcome_status = TaskStatus::BudgetExhausted;
        }

        state.finish(outcome_status, answer.clone());
        let report = state.report();
        let _ = events.send(AgentEvent::TaskFinished {
            reason: format!("{}{}", outcome_status.as_str(), summarize_warnings(&state)),
        });

        AgentOutcome {
            status: state.status,
            answer: state.final_answer.clone(),
            report,
            steps: state.steps,
            tool_calls: state.tool_calls,
            touched_files: state.touched_files.clone(),
            warnings: state.warnings.clone(),
        }
    }

    /// Assemble the system prompt for a task.
    fn build_system_prompt(&self, request: &TaskRequest) -> String {
        let mut prompt = String::from(crate::agent::context::BASE_PROMPT);
        prompt.push_str(&format!(
            "\n\nWorkspace root: {}",
            self.ctx.workspace.display()
        ));

        // Project instructions.
        let instructions = crate::agent::context::PromptContext::load_instructions(
            &self.ctx.workspace,
            &Settings::from_workspace(&self.ctx.workspace),
        );
        if !instructions.is_empty() {
            prompt.push_str("\n\n## Project instructions");
            for (name, contents) in &instructions {
                prompt.push_str(&format!("\n\n### {name}\n{contents}\n"));
            }
        }

        for extra in &request.system_extras {
            if !extra.trim().is_empty() {
                prompt.push_str(&format!("\n\n{extra}"));
            }
        }
        prompt
    }
}

fn describe_provider_error(error: &ProviderError) -> String {
    match error {
        ProviderError::MissingCredentials { provider, hint } => format!(
            "Provider `{provider}` has no credentials. Set {hint} or configure another provider \
             in `drakon config show`."
        ),
        ProviderError::Http {
            provider,
            status,
            body,
        } => {
            if *status == 429 {
                format!("Provider `{provider}` rate-limited the request (HTTP 429): {body}")
            } else {
                format!("Provider `{provider}` returned HTTP {status}: {body}")
            }
        }
        ProviderError::Timeout { provider, .. } => {
            format!("Provider `{provider}` timed out; try a smaller task or a faster model.")
        }
        ProviderError::UnknownProvider(provider) => {
            format!(
                "Unknown provider `{provider}`; run `drakon providers` to list what is configured."
            )
        }
        other => other.to_string(),
    }
}

fn summarize_warnings(state: &TaskState) -> String {
    if state.warnings.is_empty() {
        String::new()
    } else {
        format!(" ({} warning(s))", state.warnings.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_errors_become_actionable_messages() {
        let message = describe_provider_error(&ProviderError::MissingCredentials {
            provider: "openai".into(),
            hint: "OPENAI_API_KEY".into(),
        });
        assert!(message.contains("OPENAI_API_KEY"));

        let message = describe_provider_error(&ProviderError::Http {
            provider: "anthropic".into(),
            status: 429,
            body: "slow down".into(),
        });
        assert!(message.contains("rate-limited"));
    }

    #[test]
    fn agent_config_defaults_come_from_settings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().canonicalize().expect("canonical");
        let settings = Settings::from_workspace(&workspace);
        let config = AgentConfig::from_settings(&settings);
        assert_eq!(config.max_steps, 80);
        assert!(config.max_tool_calls > 0);
    }
}
