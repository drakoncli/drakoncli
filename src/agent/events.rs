//! Events emitted by the agent loop.
//!
//! Both the TUI and the non-interactive runner consume this stream, so the event
//! vocabulary is shared. It carries enough detail to render progress without the
//! UI needing to reach back into agent internals.

use std::time::Instant;

use serde::Serialize;

use crate::llm::ToolCall;
use crate::tools::output::ToolOutput;

/// Live status of a tool invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    /// Requested and pending permission.
    Requested,
    /// Permission granted, running.
    Running,
    /// Finished successfully.
    Completed,
    /// Finished with an error the model may react to.
    Failed,
    /// Refused by policy or by the user.
    Denied,
    /// Cancelled.
    Cancelled,
}

impl ToolStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ToolStatus::Requested => "requested",
            ToolStatus::Running => "running",
            ToolStatus::Completed => "completed",
            ToolStatus::Failed => "failed",
            ToolStatus::Denied => "denied",
            ToolStatus::Cancelled => "cancelled",
        }
    }
}

/// Everything the runtime tells the outside world while a task runs.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// The agent has started a task.
    TaskStarted { id: String, objective: String },

    /// Streaming text from the model.
    AssistantText { delta: String },

    /// The model produced a complete turn.
    TurnCompleted {
        step: usize,
        text_len: usize,
        tool_call_count: usize,
    },

    /// A tool call is about to be executed.
    ToolStarted {
        call_id: String,
        tool: String,
        arguments: serde_json::Value,
        status: ToolStatus,
    },

    /// A tool call finished.
    ToolCompleted {
        call_id: String,
        tool: String,
        status: ToolStatus,
        output: ToolOutput,
        duration_ms: u64,
    },

    /// The loop guard detected a repeating pattern.
    LoopDetected { description: String },

    /// Context was compacted to stay inside the budget.
    ContextCompacted {
        before_messages: usize,
        after_messages: usize,
        before_tokens: usize,
        after_tokens: usize,
    },

    /// A sub-agent was spawned.
    SubAgentStarted {
        id: String,
        role: String,
        task: String,
    },

    /// A sub-agent finished.
    SubAgentCompleted {
        id: String,
        role: String,
        summary: String,
        ok: bool,
    },

    /// The task finished, for any reason.
    TaskFinished { reason: String },

    /// An unrecoverable error occurred.
    Error { message: String },

    /// A permission request is being shown to the user.
    ApprovalRequested { action: String, detail: String },

    /// Timing information for the status line.
    Heartbeat { elapsed: Instant },
}

impl AgentEvent {
    /// A short single-line summary, used for logs and the TUI status bar.
    pub fn summary(&self) -> String {
        match self {
            AgentEvent::TaskStarted { objective, .. } => format!("started: {objective}"),
            AgentEvent::AssistantText { delta } => {
                let first = delta.chars().take(40).collect::<String>();
                format!("text: {first}")
            }
            AgentEvent::TurnCompleted {
                step,
                tool_call_count,
                ..
            } => format!("turn {step}: {tool_call_count} tool call(s)"),
            AgentEvent::ToolStarted { tool, status, .. } => {
                format!("{} {}", tool, status.as_str())
            }
            AgentEvent::ToolCompleted {
                tool,
                status,
                duration_ms,
                ..
            } => format!("{tool} {} in {duration_ms}ms", status.as_str()),
            AgentEvent::LoopDetected { description } => format!("loop: {description}"),
            AgentEvent::ContextCompacted { after_tokens, .. } => {
                format!("compacted context to ~{after_tokens} tokens")
            }
            AgentEvent::SubAgentStarted { role, task, .. } => format!("{role}: {task}"),
            AgentEvent::SubAgentCompleted {
                role, summary, ok, ..
            } => format!("{role} {}: {summary}", if *ok { "ok" } else { "failed" }),
            AgentEvent::TaskFinished { reason } => format!("finished: {reason}"),
            AgentEvent::Error { message } => format!("error: {message}"),
            AgentEvent::ApprovalRequested { action, .. } => format!("approval: {action}"),
            AgentEvent::Heartbeat { .. } => "heartbeat".to_string(),
        }
    }
}

/// Convenience constructor for a completed tool event.
pub fn tool_completed(call: &ToolCall, output: ToolOutput, started: Instant) -> AgentEvent {
    let status = if output.is_error {
        ToolStatus::Failed
    } else {
        ToolStatus::Completed
    };
    AgentEvent::ToolCompleted {
        call_id: call.id.clone(),
        tool: call.name.clone(),
        status,
        output,
        duration_ms: started.elapsed().as_millis() as u64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::output::ToolOutput;
    use serde_json::json;

    #[test]
    fn status_labels_are_stable() {
        assert_eq!(ToolStatus::Running.as_str(), "running");
        assert_eq!(ToolStatus::Denied.as_str(), "denied");
    }

    #[test]
    fn event_summaries_are_non_empty() {
        let events = vec![
            AgentEvent::TaskStarted {
                id: "t1".into(),
                objective: "fix the bug".into(),
            },
            AgentEvent::AssistantText {
                delta: "thinking".into(),
            },
            AgentEvent::TurnCompleted {
                step: 1,
                text_len: 10,
                tool_call_count: 2,
            },
            AgentEvent::ToolStarted {
                call_id: "c1".into(),
                tool: "read_file".into(),
                arguments: json!({"path": "a"}),
                status: ToolStatus::Running,
            },
            AgentEvent::LoopDetected {
                description: "same tool call".into(),
            },
            AgentEvent::TaskFinished {
                reason: "done".into(),
            },
            AgentEvent::Error {
                message: "boom".into(),
            },
        ];
        for event in events {
            assert!(!event.summary().is_empty());
        }
    }

    #[test]
    fn tool_completion_picks_status_from_output() {
        let call = ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: json!({}),
            raw_arguments: None,
        };
        let started = Instant::now();
        let event = tool_completed(&call, ToolOutput::text("ok"), started);
        assert!(matches!(
            event,
            AgentEvent::ToolCompleted {
                status: ToolStatus::Completed,
                ..
            }
        ));

        let event = tool_completed(&call, ToolOutput::error("bad"), started);
        assert!(matches!(
            event,
            AgentEvent::ToolCompleted {
                status: ToolStatus::Failed,
                ..
            }
        ));
    }
}
