//! Tool registry: lookup, advertisement and dispatch with enforced limits.
//!
//! Dispatch is the single choke point where every tool call passes through
//! timeout, cancellation and structured error handling. Model-correctable errors
//! (bad arguments, missing files) become tool results so the agent can adapt;
//! environment failures propagate.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use serde_json::Value;

use crate::{
    error::ToolError,
    llm::{ToolCall, ToolResult, ToolSpec},
};

use super::{Tool, context::ToolContext, output::ToolOutput};

/// A read-only view of a registered tool, for UI listings.
#[derive(Debug, Clone)]
pub struct ToolSpecView {
    pub name: String,
    pub description: String,
    pub mutates: bool,
    pub schema: Value,
}

/// Outcome of dispatching a tool call.
#[derive(Debug)]
pub struct Dispatch {
    pub call_id: String,
    pub name: String,
    pub output: ToolOutput,
    pub duration: Duration,
}

impl Dispatch {
    /// Convert into the message the model receives.
    pub fn into_result(self) -> ToolResult {
        ToolResult {
            call_id: self.call_id,
            name: self.name,
            output: self.output.content,
            is_error: self.output.is_error,
        }
    }
}

#[derive(Debug)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: BTreeMap::new(),
        }
    }

    /// Register a tool, replacing any earlier registration with the same name.
    pub fn register(&mut self, tool: Arc<dyn Tool>) -> &mut Self {
        self.tools.insert(tool.name().to_string(), tool);
        self
    }

    /// Register the standard tool set.
    pub fn with_defaults() -> Self {
        let mut registry = Self::new();
        for tool in super::fs::tools()
            .into_iter()
            .chain(super::search::tools())
            .chain(super::shell::tools())
            .chain(super::web::tools())
        {
            registry.register(tool);
        }
        registry
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn names(&self) -> Vec<&str> {
        self.tools.keys().map(String::as_str).collect()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Advertisements for the model, filtered by a set of allowed names.
    pub fn specs(&self, allow: Option<&[&str]>) -> Vec<ToolSpec> {
        self.tools
            .iter()
            .filter(|(name, _)| allow.is_none_or(|list| list.contains(&name.as_str())))
            .map(|(_, tool)| tool.spec())
            .collect()
    }

    pub fn views(&self) -> Vec<ToolSpecView> {
        self.tools
            .values()
            .map(|tool| ToolSpecView {
                name: tool.name().to_string(),
                description: tool.description().to_string(),
                mutates: tool.mutates(),
                schema: tool.schema(),
            })
            .collect()
    }

    /// Execute a tool call under timeout and cancellation.
    pub async fn dispatch(
        &self,
        ctx: &ToolContext,
        call: &ToolCall,
    ) -> Result<Dispatch, ToolError> {
        let started = std::time::Instant::now();
        let Some(tool) = self.tools.get(&call.name) else {
            let output = ToolOutput::error(format!(
                "Unknown tool `{}`. Available tools: {}",
                call.name,
                self.names().join(", ")
            ));
            return Ok(Dispatch {
                call_id: call.id.clone(),
                name: call.name.clone(),
                output,
                duration: started.elapsed(),
            });
        };

        // Invalid JSON from the provider is reported back, not executed.
        if let Some(raw) = &call.raw_arguments {
            let output = ToolOutput::error(format!(
                "Tool arguments were not valid JSON, so `{}` was not executed.\nReceived: {raw}",
                call.name
            ));
            return Ok(Dispatch {
                call_id: call.id.clone(),
                name: call.name.clone(),
                output,
                duration: started.elapsed(),
            });
        }

        let args = call.arguments.clone();
        let result = ctx.run_bounded(&call.name, tool.execute(ctx, args)).await;

        let output = match result {
            Ok(Ok(output)) => output,
            Ok(Err(error)) if error.is_model_correctable() => ToolOutput::error(error.to_string()),
            Ok(Err(error)) => return Err(error),
            Err(error) => {
                // Timeout/cancellation are reported to the model so it can
                // choose a cheaper approach, rather than killing the task.
                ToolOutput::error(error.to_string())
            }
        };

        Ok(Dispatch {
            call_id: call.id.clone(),
            name: call.name.clone(),
            output,
            duration: started.elapsed(),
        })
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::with_defaults()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use serde_json::json;
    use std::sync::Arc;

    #[derive(Debug)]
    struct Echo;

    #[async_trait]
    impl Tool for Echo {
        fn name(&self) -> &'static str {
            "echo"
        }
        fn description(&self) -> &'static str {
            "echo text"
        }
        fn schema(&self) -> Value {
            json!({"type": "object"})
        }
        async fn execute(&self, _ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text(args["text"].as_str().unwrap_or("")))
        }
    }

    fn context() -> (ToolContext, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().canonicalize().expect("canonical");
        let engine = Arc::new(crate::security::PermissionEngine::new(
            crate::config::Config::default().permissions,
            crate::config::ApprovalMode::Auto,
            Arc::new(crate::security::AutoApprover),
            Arc::new(crate::security::AuditLog::in_memory()),
            workspace.clone(),
        ));
        (
            ToolContext::new(
                workspace,
                engine,
                crate::config::Config::default().tools,
                tokio_util::sync::CancellationToken::new(),
            ),
            dir,
        )
    }

    fn call(name: &str, args: Value) -> ToolCall {
        ToolCall {
            id: "call_1".into(),
            name: name.into(),
            arguments: args,
            raw_arguments: None,
        }
    }

    #[tokio::test]
    async fn dispatch_runs_registered_tool() {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(Echo));
        let (ctx, _dir) = context();

        let dispatch = registry
            .dispatch(&ctx, &call("echo", json!({"text": "hi"})))
            .await
            .expect("dispatch");
        assert_eq!(dispatch.output.content, "hi");
        assert!(!dispatch.output.is_error);
    }

    #[tokio::test]
    async fn unknown_tool_becomes_error_result() {
        let registry = ToolRegistry::new();
        let (ctx, _dir) = context();

        let dispatch = registry
            .dispatch(&ctx, &call("nope", json!({})))
            .await
            .expect("dispatch");
        assert!(dispatch.output.is_error);
        assert!(dispatch.output.content.contains("Unknown tool"));
    }

    #[tokio::test]
    async fn invalid_raw_arguments_are_not_executed() {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(Echo));
        let (ctx, _dir) = context();

        let mut call = call("echo", json!({}));
        call.raw_arguments = Some("{ bad".into());
        let dispatch = registry.dispatch(&ctx, &call).await.expect("dispatch");
        assert!(dispatch.output.is_error);
        assert!(dispatch.output.content.contains("not valid JSON"));
    }

    #[test]
    fn default_registry_contains_core_tools() {
        let registry = ToolRegistry::with_defaults();
        assert!(registry.get("read_file").is_some());
        assert!(registry.get("write_file").is_some());
        assert!(registry.get("grep").is_some());
        assert!(registry.get("shell").is_some());
    }
}
