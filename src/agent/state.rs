//! Task state tracking.
//!
//! The runtime keeps an explicit record of what the current task has done. This
//! is what makes the agent's behaviour auditable after the fact, and it feeds
//! the final report: which files changed, which commands ran, what failed.
//!
//! State is intentionally separate from the conversation. The model can forget
//! or be compacted; the task record does not.

use std::time::Instant;

use serde::{Deserialize, Serialize};

/// Lifecycle of a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    /// Just created, not started.
    Pending,
    /// The loop is running.
    Running,
    /// The model produced a final answer.
    Completed,
    /// The step or token budget was exhausted.
    BudgetExhausted,
    /// The loop guard aborted the task.
    AbortedLoop,
    /// The user cancelled.
    Cancelled,
    /// An unrecoverable error occurred.
    Failed,
}

impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        !matches!(self, TaskStatus::Pending | TaskStatus::Running)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Pending => "pending",
            TaskStatus::Running => "running",
            TaskStatus::Completed => "completed",
            TaskStatus::BudgetExhausted => "budget-exhausted",
            TaskStatus::AbortedLoop => "aborted-loop",
            TaskStatus::Cancelled => "cancelled",
            TaskStatus::Failed => "failed",
        }
    }
}

/// One tool invocation, recorded for reporting and conflict detection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolRecord {
    pub tool: String,
    pub arguments: serde_json::Value,
    pub is_error: bool,
    pub duration_ms: u64,
}

/// The mutable record of a single task.
#[derive(Debug)]
pub struct TaskState {
    pub id: String,
    pub objective: String,
    pub status: TaskStatus,
    pub steps: usize,
    pub tool_calls: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub tools: Vec<ToolRecord>,
    /// Files the tools reported as touched, in first-touch order.
    pub touched_files: Vec<String>,
    pub started: Instant,
    /// The model's final answer, if any.
    pub final_answer: Option<String>,
    /// Non-fatal problems worth reporting to the user.
    pub warnings: Vec<String>,
}

impl TaskState {
    pub fn new(id: impl Into<String>, objective: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            objective: objective.into(),
            status: TaskStatus::Pending,
            steps: 0,
            tool_calls: 0,
            input_tokens: 0,
            output_tokens: 0,
            tools: Vec::new(),
            touched_files: Vec::new(),
            started: Instant::now(),
            final_answer: None,
            warnings: Vec::new(),
        }
    }

    pub fn start(&mut self) {
        self.status = TaskStatus::Running;
    }

    pub fn record_tool(&mut self, record: ToolRecord) {
        self.tool_calls += 1;
        self.tools.push(record);
    }

    pub fn record_usage(&mut self, input: u64, output: u64) {
        self.input_tokens += input;
        self.output_tokens += output;
    }

    pub fn touch_file(&mut self, path: impl Into<String>) {
        let path = path.into();
        if !self.touched_files.contains(&path) {
            self.touched_files.push(path);
        }
    }

    pub fn warn(&mut self, message: impl Into<String>) {
        let message = message.into();
        if !self.warnings.contains(&message) {
            self.warnings.push(message);
        }
    }

    pub fn finish(&mut self, status: TaskStatus, answer: Option<String>) {
        self.status = status;
        self.final_answer = answer;
    }

    pub fn elapsed_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    /// Total tool calls that failed.
    pub fn failed_tools(&self) -> usize {
        self.tools.iter().filter(|record| record.is_error).count()
    }

    /// A compact textual report for the end of a session.
    pub fn report(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("Task {}", self.status.as_str()));
        out.push_str(&format!(
            " in {} step(s), {}s",
            self.steps,
            self.elapsed_secs()
        ));
        if self.tool_calls > 0 {
            out.push_str(&format!(
                "; {} tool call(s), {} failed",
                self.tool_calls,
                self.failed_tools()
            ));
        }
        if self.input_tokens + self.output_tokens > 0 {
            out.push_str(&format!(
                "; ~{} tokens",
                self.input_tokens + self.output_tokens
            ));
        }
        if !self.touched_files.is_empty() {
            out.push_str(&format!(
                "\nChanged files: {}",
                self.touched_files.join(", ")
            ));
        }
        for warning in &self.warnings {
            out.push_str(&format!("\nWarning: {warning}"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_states() {
        assert!(TaskStatus::Completed.is_terminal());
        assert!(!TaskStatus::Running.is_terminal());
    }

    #[test]
    fn records_and_deduplicates() {
        let mut state = TaskState::new("t1", "do work");
        state.start();
        state.touch_file("a.rs");
        state.touch_file("a.rs");
        state.touch_file("b.rs");
        state.record_tool(ToolRecord {
            tool: "read_file".into(),
            arguments: serde_json::json!({}),
            is_error: true,
            duration_ms: 5,
        });
        state.warn("careful");
        state.warn("careful");
        state.finish(TaskStatus::Completed, Some("done".into()));

        assert_eq!(state.touched_files, vec!["a.rs", "b.rs"]);
        assert_eq!(state.tool_calls, 1);
        assert_eq!(state.failed_tools(), 1);
        assert_eq!(state.warnings.len(), 1);
        assert!(state.report().contains("Changed files: a.rs, b.rs"));
    }
}
