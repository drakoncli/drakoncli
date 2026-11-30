//! Token budgeting and context compaction.
//!
//! Providers charge by the token and have hard context windows. The budget
//! tracks a running estimate of the conversation size and, when it exceeds the
//! configured soft limit, compacts the history: the system prompt and the most
//! recent turns are kept, while older tool results are summarized away.
//!
//! Estimates are character-based (≈4 chars/token) and only drive *when* to
//! compact; they are never used for billing.

use crate::llm::{Content, Message, Role};

/// A running estimate of conversation size.
#[derive(Debug, Clone)]
pub struct TokenBudget {
    /// Soft limit in estimated tokens.
    pub limit: usize,
    /// Fixed overhead for the system prompt and tool schemas.
    pub overhead: usize,
}

impl TokenBudget {
    pub fn new(limit: usize) -> Self {
        Self { limit, overhead: 0 }
    }

    pub fn with_overhead(mut self, overhead: usize) -> Self {
        self.overhead = overhead;
        self
    }

    /// Estimate the total tokens for a message list.
    pub fn estimate(messages: &[Message]) -> usize {
        messages.iter().map(Message::estimated_tokens).sum()
    }

    /// Whether the conversation has outgrown the budget.
    pub fn exceeded(&self, messages: &[Message]) -> bool {
        self.overhead + Self::estimate(messages) > self.limit
    }

    /// How much headroom remains, in estimated tokens.
    pub fn headroom(&self, messages: &[Message]) -> usize {
        self.limit
            .saturating_sub(self.overhead + Self::estimate(messages))
    }
}

/// Compaction result.
#[derive(Debug, Clone)]
pub struct Compaction {
    pub messages: Vec<Message>,
    pub removed: usize,
}

/// Compact a conversation, preserving the system prompt and recent turns.
///
/// Strategy: keep the system message(s), then keep the most recent `keep` turns
/// verbatim. Everything in between is replaced by a single summary message so
/// the model retains the gist without the raw tool output.
pub fn compact(messages: &[Message], summary: &str, keep: usize) -> Compaction {
    let system: Vec<Message> = messages
        .iter()
        .filter(|message| message.role == Role::System)
        .cloned()
        .collect();

    let non_system: Vec<Message> = messages
        .iter()
        .filter(|message| message.role != Role::System)
        .cloned()
        .collect();

    let keep = keep.min(non_system.len());
    let split = non_system.len() - keep;
    let removed = split;

    let mut result = Vec::with_capacity(system.len() + 1 + keep);
    result.extend(system);
    if removed > 0 {
        result.push(Message::user(format!(
            "[Earlier conversation summarized]\n{summary}"
        )));
    }
    result.extend(non_system.into_iter().skip(split));

    Compaction {
        messages: result,
        removed,
    }
}

/// Produce a compact summary of older messages for the compaction marker.
pub fn summarize(messages: &[Message]) -> String {
    let mut lines = Vec::new();
    for message in messages {
        match &message.content {
            Content::Text { text } => {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    let one_line = trimmed.lines().next().unwrap_or("");
                    lines.push(format!(
                        "{}: {}",
                        message.role.as_str(),
                        truncate(one_line, 120)
                    ));
                }
            }
            Content::ToolCalls { calls } => {
                for call in calls {
                    lines.push(format!("tool call: {}", call.name));
                }
            }
            Content::ToolResult { name, is_error, .. } => {
                lines.push(format!(
                    "tool result: {name}{}",
                    if *is_error { " (error)" } else { "" }
                ));
            }
        }
    }
    lines.join("\n")
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn messages() -> Vec<Message> {
        vec![
            Message::system("you are a coding agent"),
            Message::user("task"),
            Message::assistant("I will explore"),
            Message::user("tool result one"),
            Message::assistant("I will edit"),
            Message::user("tool result two"),
            Message::assistant("done"),
        ]
    }

    #[test]
    fn estimate_grows_with_content() {
        let small = vec![Message::user("hi")];
        let large = vec![Message::user("hi".repeat(1000))];
        assert!(TokenBudget::estimate(&large) > TokenBudget::estimate(&small));
    }

    #[test]
    fn budget_detects_overflow() {
        let budget = TokenBudget::new(50);
        let messages = vec![Message::user("x".repeat(400))];
        assert!(budget.exceeded(&messages));
    }

    #[test]
    fn compaction_preserves_system_and_recent() {
        let summary = "the agent explored and edited files";
        let compacted = compact(&messages(), summary, 3);

        assert_eq!(compacted.removed, 3);
        assert_eq!(compacted.messages[0].role, Role::System);
        assert!(compacted.messages[1].text().unwrap().contains("summarized"));
        // The last three non-system messages are preserved.
        assert_eq!(compacted.messages.last().unwrap().text(), Some("done"));
    }

    #[test]
    fn summarize_mentions_tool_calls() {
        let summary = summarize(&messages());
        assert!(summary.contains("tool result"));
        assert!(summary.contains("task"));
    }
}
