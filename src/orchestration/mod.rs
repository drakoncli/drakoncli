//! Dynamic multi-agent orchestration.
//!
//! Sub-agents are spawned only when a task is complex enough to justify them,
//! and always under a bounded concurrency limit. Each sub-agent runs the same
//! adaptive loop as the main agent, but with a role-specific system prompt and a
//! restricted tool set, so an "Explorer" cannot edit files and a "Reviewer"
//! cannot run arbitrary commands.
//!
//! Delegation is exposed to the model as the `delegate` tool, so the decision to
//! parallelize is the model's — but the *limits* are enforced here.

pub mod roles;

use std::sync::Arc;

use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use crate::{
    agent::{
        events::AgentEvent,
        runtime::{Agent, AgentConfig, AgentOutcome, TaskRequest},
    },
    config::Settings,
    llm::{Gateway, Target},
    tools::{context::ToolContext, registry::ToolRegistry},
};

pub use roles::Role;

/// A delegation request from the model.
#[derive(Debug, Clone)]
pub struct Delegation {
    pub role: Role,
    pub task: String,
}

/// Result of a delegated sub-agent run.
#[derive(Debug, Clone)]
pub struct DelegationResult {
    pub role: Role,
    pub task: String,
    pub outcome: AgentOutcome,
}

/// Spawns and bounds sub-agents.
#[derive(Debug)]
pub struct Orchestrator {
    gateway: Arc<Gateway>,
    target: Target,
    tools: Arc<ToolRegistry>,
    base_ctx: ToolContext,
    config: AgentConfig,
    settings: Settings,
    max_parallel: usize,
    semaphore: Arc<Semaphore>,
    cancel: CancellationToken,
    parent_events: Option<mpsc::UnboundedSender<AgentEvent>>,
}

impl Orchestrator {
    pub fn new(
        gateway: Arc<Gateway>,
        target: Target,
        tools: Arc<ToolRegistry>,
        base_ctx: ToolContext,
        config: AgentConfig,
        settings: Settings,
        cancel: CancellationToken,
    ) -> Self {
        let max_parallel = settings.config.agent.max_parallel_agents.max(1);
        let semaphore = Arc::new(Semaphore::new(max_parallel));
        Self {
            gateway,
            target,
            tools,
            base_ctx,
            config,
            settings,
            max_parallel,
            semaphore,
            cancel,
            parent_events: None,
        }
    }

    /// Attach a parent event sink so sub-agent lifecycle events surface in the UI.
    pub fn with_events(mut self, events: mpsc::UnboundedSender<AgentEvent>) -> Self {
        self.parent_events = Some(events);
        self
    }

    pub fn max_parallel(&self) -> usize {
        self.max_parallel
    }

    /// Run a single delegation, returning its outcome.
    pub async fn delegate(
        &self,
        delegation: Delegation,
        events: mpsc::UnboundedSender<AgentEvent>,
    ) -> DelegationResult {
        let _permit = self.semaphore.clone().acquire_owned().await;
        let role = delegation.role;
        let task = delegation.task.clone();

        let id = format!("sub-{}", uuid::Uuid::new_v4().simple());
        let started_ev = AgentEvent::SubAgentStarted {
            id: id.clone(),
            role: role.name().to_string(),
            task: task.clone(),
        };
        let _ = events.send(started_ev.clone());
        if let Some(parent) = &self.parent_events {
            let _ = parent.send(started_ev);
        }

        let outcome = self.run_sub_agent(&id, role, &task, events.clone()).await;

        let completed_ev = AgentEvent::SubAgentCompleted {
            id,
            role: role.name().to_string(),
            summary: outcome.report.clone(),
            ok: matches!(outcome.status, crate::agent::TaskStatus::Completed),
        };
        let _ = events.send(completed_ev.clone());
        if let Some(parent) = &self.parent_events {
            let _ = parent.send(completed_ev);
        }

        DelegationResult {
            role,
            task,
            outcome,
        }
    }

    /// Run several delegations concurrently, bounded by `max_parallel`.
    pub async fn delegate_many(
        self: &Arc<Self>,
        delegations: Vec<Delegation>,
        events: mpsc::UnboundedSender<AgentEvent>,
    ) -> Vec<DelegationResult> {
        let mut handles = Vec::with_capacity(delegations.len());

        for delegation in delegations {
            let events = events.clone();
            let this = self.clone();
            handles.push(tokio::spawn(async move {
                this.delegate(delegation, events).await
            }));
        }

        let mut results = Vec::with_capacity(handles.len());
        for handle in handles {
            if let Ok(result) = handle.await {
                results.push(result);
            }
        }
        results
    }

    /// Build and run a sub-agent with a role-specific prompt and tool filter.
    async fn run_sub_agent(
        &self,
        id: &str,
        role: Role,
        task: &str,
        events: mpsc::UnboundedSender<AgentEvent>,
    ) -> AgentOutcome {
        let mut config = self.config.clone();
        config.tool_filter = Some(role.allowed_tools().iter().map(|s| s.to_string()).collect());

        let agent = Agent::new(
            self.gateway.clone(),
            self.target.clone(),
            self.tools.clone(),
            self.base_ctx.clone(),
            config,
            self.cancel.clone(),
        );

        let mut request = TaskRequest::new(id, task);
        request.system_extras.push(role.system_prompt().to_string());
        request.system_extras.push(
            "You are a sub-agent. Work only on the task you were given and return a \
             concise result. Do not delegate further."
                .to_string(),
        );

        agent.run(request, events).await
    }

    /// Whether delegation is enabled by configuration.
    pub fn enabled(&self) -> bool {
        self.settings.config.agent.delegation
    }
}

/// Build a `delegate` tool bound to an orchestrator.
///
/// The tool is registered into the main agent's registry so the model can
/// request sub-agents. The orchestrator enforces the concurrency bound.
pub fn delegate_tool(orchestrator: Arc<Orchestrator>) -> Arc<dyn crate::tools::Tool> {
    Arc::new(DelegateTool { orchestrator })
}

#[derive(Debug)]
struct DelegateTool {
    orchestrator: Arc<Orchestrator>,
}

#[async_trait::async_trait]
impl crate::tools::Tool for DelegateTool {
    fn name(&self) -> &'static str {
        "delegate"
    }

    fn description(&self) -> &'static str {
        "Delegate a focused subtask to a specialized sub-agent. Use only when the task \
         is large enough to justify it. Roles: explorer (read-only investigation), \
         developer (implement a change), reviewer (critique a diff), tester (verify), \
         researcher (gather external knowledge). Returns the sub-agent's summary."
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "role": {
                    "type": "string",
                    "enum": ["explorer", "developer", "reviewer", "tester", "researcher", "debugger"]
                },
                "task": {"type": "string", "description": "A self-contained task description."}
            },
            "required": ["role", "task"],
            "additionalProperties": false
        })
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: serde_json::Value,
    ) -> Result<crate::tools::output::ToolOutput, crate::error::ToolError> {
        let role = crate::tools::required_str(&args, self.name(), "role")?;
        let task = crate::tools::required_str(&args, self.name(), "task")?;

        let role = Role::parse(&role)
            .ok_or_else(|| crate::tools::invalid(self.name(), format!("unknown role `{role}`")))?;

        // Delegation is a capability; respect the permission policy.
        ctx.permissions
            .check(
                crate::security::ApprovalRequest::new(
                    crate::security::Capability::Delegate,
                    crate::security::RiskLevel::Low,
                    "delegate to sub-agent",
                    format!("{}: {}", role.name(), task),
                ),
                crate::config::PermissionLevel::Allow,
            )
            .await
            .map_err(crate::error::ToolError::Denied)?;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let result = self
            .orchestrator
            .delegate(
                Delegation {
                    role,
                    task: task.clone(),
                },
                tx,
            )
            .await;

        // Drain any remaining events so the channel does not fill.
        while rx.try_recv().is_ok() {}

        let outcome = result.outcome;
        let mut content = format!(
            "Sub-agent `{}` finished: {}\n\n{}",
            role.name(),
            outcome.status.as_str(),
            outcome.report
        );
        if let Some(answer) = &outcome.answer {
            content.push_str("\n\n");
            content.push_str(answer);
        }

        let output = if matches!(outcome.status, crate::agent::TaskStatus::Completed) {
            crate::tools::output::ToolOutput::text(content)
        } else {
            crate::tools::output::ToolOutput::error(content)
        };
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_parse_and_expose_tools() {
        for name in [
            "explorer",
            "developer",
            "reviewer",
            "tester",
            "researcher",
            "debugger",
        ] {
            let role = Role::parse(name).expect("valid role");
            assert!(!role.allowed_tools().is_empty());
            assert!(!role.system_prompt().is_empty());
        }
        assert!(Role::parse("bogus").is_none());
    }

    #[test]
    fn explorer_is_read_only() {
        let explorer = Role::parse("explorer").expect("role");
        let tools = explorer.allowed_tools();
        assert!(tools.contains(&"read_file"));
        assert!(tools.contains(&"grep"));
        assert!(!tools.contains(&"write_file"));
        assert!(!tools.contains(&"shell"));
    }

    #[test]
    fn developer_can_edit_and_run() {
        let developer = Role::parse("developer").expect("role");
        let tools = developer.allowed_tools();
        assert!(tools.contains(&"write_file"));
        assert!(tools.contains(&"edit_file"));
        assert!(tools.contains(&"shell"));
    }
}
