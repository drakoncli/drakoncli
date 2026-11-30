//! Tool runtime.
//!
//! Tools are the only way the agent can affect the outside world. Every tool
//! declares a typed JSON Schema, runs through the permission engine, has a
//! timeout, and returns a structured result. The runtime — not the model —
//! decides which tools exist and whether they may run.

pub mod context;
pub mod fs;
pub mod output;
pub mod registry;
pub mod search;
pub mod shell;
pub mod web;

use async_trait::async_trait;
use serde_json::Value;

pub use context::{ToolContext, ToolEvent};
pub use output::{DiffPreview, FileEdit, ToolOutput};
pub use registry::{ToolRegistry, ToolSpecView};

use crate::{error::ToolError, llm::ToolSpec};

/// A capability the agent can invoke.
#[async_trait]
pub trait Tool: Send + Sync + std::fmt::Debug {
    /// Stable identifier used in tool calls. Lowercase snake_case.
    fn name(&self) -> &'static str;

    /// One-paragraph description guiding the model on when to use it.
    fn description(&self) -> &'static str;

    /// JSON Schema for the arguments object.
    fn schema(&self) -> Value;

    /// Whether this tool mutates repository state (drives diff summaries).
    fn mutates(&self) -> bool {
        false
    }

    /// Execute with already-validated arguments.
    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError>;

    /// The advertisement sent to the model.
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: self.description().to_string(),
            parameters: self.schema(),
        }
    }
}

/// Helper for constructing argument errors consistently.
pub fn invalid(tool: &str, message: impl Into<String>) -> ToolError {
    ToolError::InvalidArguments {
        tool: tool.to_string(),
        message: message.into(),
    }
}

/// Read a required string argument.
pub fn required_str(args: &Value, tool: &str, key: &str) -> Result<String, ToolError> {
    match args.get(key) {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(invalid(tool, format!("`{key}` must be a string"))),
        None => Err(invalid(tool, format!("missing required field `{key}`"))),
    }
}

/// Read an optional string argument.
pub fn optional_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_string)
}

/// Read an optional unsigned integer argument.
pub fn optional_usize(args: &Value, key: &str) -> Option<usize> {
    args.get(key).and_then(Value::as_u64).map(|v| v as usize)
}

/// Read an optional boolean argument with a default.
pub fn optional_bool(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

/// Read an optional array of strings.
pub fn optional_str_vec(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Truncate text to a byte budget on a character boundary, appending a marker.
pub fn truncate_output(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n\n… output truncated ({} of {} bytes shown)",
        &text[..end],
        end,
        text.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn required_str_reports_missing_and_wrong_type() {
        assert!(required_str(&json!({}), "t", "path").is_err());
        assert!(required_str(&json!({"path": 1}), "t", "path").is_err());
        assert_eq!(
            required_str(&json!({"path": "x"}), "t", "path").unwrap(),
            "x"
        );
    }

    #[test]
    fn truncation_respects_char_boundaries() {
        let text = "héllo wörld";
        let truncated = truncate_output(text, 4);
        assert!(truncated.starts_with("hél"));
        assert!(truncated.contains("truncated"));
    }

    #[test]
    fn short_output_is_untouched() {
        assert_eq!(truncate_output("short", 100), "short");
    }
}
