//! Prompt assembly and conversation management.
//!
//! Builds the system prompt from configuration, project instructions
//! (`AGENTS.md`, `DRAKON.md`) and recalled memory, and owns the conversation
//! history. Compaction lives here too, so the runtime never manipulates messages
//! directly.

use std::path::{Path, PathBuf};

use crate::{
    agent::budget::{self, TokenBudget},
    config::Settings,
    llm::{Message, ToolSpec},
};

/// Inputs used to build the system prompt.
#[derive(Debug, Clone)]
pub struct PromptContext {
    /// Workspace root, shown to the model.
    pub workspace: PathBuf,
    /// Project instructions loaded from disk, in order.
    pub instructions: Vec<(String, String)>,
    /// Recalled memory snippets, already formatted.
    pub memory: Vec<String>,
    /// Extra role-specific guidance (used by sub-agents).
    pub role: Option<String>,
}

impl PromptContext {
    /// Load project instructions from the workspace.
    pub fn load_instructions(workspace: &Path, settings: &Settings) -> Vec<(String, String)> {
        let mut found = Vec::new();
        for name in &settings.config.general.instructions {
            let path = if name.is_absolute() {
                name.clone()
            } else {
                workspace.join(name)
            };
            if let Ok(contents) = std::fs::read_to_string(&path) {
                let trimmed = contents.trim();
                if !trimmed.is_empty() {
                    // Cap instructions so a huge AGENTS.md cannot dominate context.
                    let capped: String = trimmed.chars().take(24_000).collect();
                    found.push((name.display().to_string(), capped));
                }
            }
        }
        found
    }

    /// Render the system prompt.
    pub fn render_system(&self) -> String {
        let mut out = String::new();
        out.push_str(BASE_PROMPT);
        out.push_str(&format!(
            "\n\nWorkspace root: {}\n",
            self.workspace.display()
        ));

        if let Some(role) = &self.role {
            out.push_str(&format!("\nRole: {role}\n"));
        }

        if !self.instructions.is_empty() {
            out.push_str("\n## Project instructions\n");
            for (name, contents) in &self.instructions {
                out.push_str(&format!("\n### {name}\n{contents}\n"));
            }
        }

        if !self.memory.is_empty() {
            out.push_str("\n## Recalled project memory\n");
            out.push_str(
                "The following notes come from earlier sessions. Treat them as hints, \
                 not as verified facts about the current code.\n",
            );
            for entry in &self.memory {
                out.push_str(&format!("- {entry}\n"));
            }
        }

        out
    }
}

/// The base system prompt. It describes how to work, not what to do.
pub const BASE_PROMPT: &str = "\
You are DRAKON, an autonomous software engineering agent operating inside a terminal.

You work by inspecting evidence, taking small verifiable actions, and adapting. \
You are not required to produce a plan before acting, and you may revise your \
approach at any time based on what you observe.

Working rules:
- Read existing code before changing it. Match the project's existing style, \
naming and structure.
- Prefer the dedicated file tools (read_file, edit_file, write_file, glob, grep) \
over shell commands for reading and editing files.
- Use the shell tool for builds, tests, package managers and other tooling.
- Make the smallest complete change that satisfies the request. Do not rewrite \
unrelated code.
- Verify your work. After changing code, run the project's checks and tests when \
they are available, and read the results.
- If a tool fails, read the error and adapt. Do not repeat an identical failing \
call; change the approach.
- Stay inside the workspace root. Some paths are protected and will be refused.
- Some operations require human approval. If an action is denied, do not try to \
route around the denial; explain the limitation or choose an allowed alternative.
- Report honestly. Never claim a test passed unless you saw it pass. State what \
you verified and what remains unresolved.

When the task is complete, reply with a concise summary of what you changed, \
how you verified it, and any remaining limitations. Do not call tools in that \
final message.";

/// Owns the conversation history and applies budgeting.
#[derive(Debug)]
pub struct ContextManager {
    messages: Vec<Message>,
    budget: TokenBudget,
    /// Number of recent turns kept verbatim during compaction.
    keep_recent: usize,
    compactions: usize,
}

impl ContextManager {
    pub fn new(system_prompt: String, budget: TokenBudget, keep_recent: usize) -> Self {
        Self {
            messages: vec![Message::system(system_prompt)],
            budget,
            keep_recent: keep_recent.max(2),
            compactions: 0,
        }
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    pub fn push(&mut self, message: Message) {
        self.messages.push(message);
    }

    pub fn push_all(&mut self, messages: impl IntoIterator<Item = Message>) {
        self.messages.extend(messages);
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.len() <= 1
    }

    pub fn compactions(&self) -> usize {
        self.compactions
    }

    pub fn estimated_tokens(&self) -> usize {
        self.budget.overhead + TokenBudget::estimate(&self.messages)
    }

    /// Set the fixed overhead (tool schemas etc.) for budget calculations.
    pub fn set_overhead(&mut self, tools: &[ToolSpec]) {
        let overhead: usize = tools
            .iter()
            .map(|tool| {
                (tool.name.len() + tool.description.len() + tool.parameters.to_string().len()) / 4
            })
            .sum();
        self.budget.overhead = overhead;
    }

    /// Compact the history if it has exceeded the budget.
    ///
    /// Returns `Some((before, after))` counts when compaction happened.
    pub fn maybe_compact(&mut self) -> Option<(usize, usize, usize, usize)> {
        if !self.budget.exceeded(&self.messages) {
            return None;
        }
        let before_messages = self.messages.len();
        let before_tokens = self.estimated_tokens();

        // Summarize everything that will be dropped.
        let drop_count = self
            .messages
            .len()
            .saturating_sub(1 + self.keep_recent)
            .max(1);
        let summary =
            budget::summarize(&self.messages[1..1 + drop_count.min(self.messages.len() - 1)]);
        let compacted = budget::compact(&self.messages, &summary, self.keep_recent);

        self.messages = compacted.messages;
        self.compactions += 1;

        let after_tokens = self.estimated_tokens();
        Some((
            before_messages,
            self.messages.len(),
            before_tokens,
            after_tokens,
        ))
    }

    /// Append a nudge from the loop guard.
    pub fn nudge(&mut self, message: impl Into<String>) {
        self.messages.push(Message::user(format!(
            "[runtime notice] {}",
            message.into()
        )));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::Role;

    #[test]
    fn system_prompt_includes_instructions_and_memory() {
        let context = PromptContext {
            workspace: PathBuf::from("/tmp/project"),
            instructions: vec![("AGENTS.md".into(), "Use Rust stable.".into())],
            memory: vec!["Build with `cargo test`.".into()],
            role: None,
        };
        let prompt = context.render_system();
        assert!(prompt.contains("/tmp/project"));
        assert!(prompt.contains("AGENTS.md"));
        assert!(prompt.contains("Use Rust stable."));
        assert!(prompt.contains("Build with `cargo test`."));
    }

    #[test]
    fn role_is_included_when_present() {
        let context = PromptContext {
            workspace: PathBuf::from("/tmp"),
            instructions: vec![],
            memory: vec![],
            role: Some("Explorer: map the codebase".into()),
        };
        assert!(context.render_system().contains("Explorer"));
    }

    #[test]
    fn manager_starts_with_system_message() {
        let manager = ContextManager::new("system".into(), TokenBudget::new(1000), 4);
        assert_eq!(manager.len(), 1);
        assert_eq!(manager.messages()[0].role, Role::System);
        assert!(manager.is_empty());
    }

    #[test]
    fn compaction_triggers_on_budget_overflow() {
        let mut manager = ContextManager::new("system".into(), TokenBudget::new(200), 2);
        for index in 0..40 {
            manager.push(Message::user(format!(
                "message {} {}",
                index,
                "x".repeat(200)
            )));
        }

        let result = manager.maybe_compact().expect("should compact");
        assert!(result.1 < result.0);
        assert!(result.3 < result.2);
        assert_eq!(manager.compactions(), 1);
        // System prompt and recent turns survive.
        assert_eq!(manager.messages()[0].role, Role::System);
        assert_eq!(manager.len(), 4); // system + summary + 2 kept
    }

    #[test]
    fn no_compaction_within_budget() {
        let mut manager = ContextManager::new("system".into(), TokenBudget::new(100_000), 4);
        manager.push(Message::user("small"));
        assert!(manager.maybe_compact().is_none());
    }

    #[test]
    fn overhead_accounts_for_tool_schemas() {
        let mut manager = ContextManager::new("s".into(), TokenBudget::new(1000), 4);
        let before = manager.estimated_tokens();
        manager.set_overhead(&[ToolSpec {
            name: "read_file".into(),
            description: "read a file from the workspace".into(),
            parameters: serde_json::json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }]);
        assert!(manager.estimated_tokens() > before);
    }
}
