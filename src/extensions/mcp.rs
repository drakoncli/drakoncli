//! Model Context Protocol (MCP) client over stdio.
//!
//! MCP lets external tools (databases, browsers, custom runtimes) expose
//! capabilities to the agent. This client speaks the stdio transport: it spawns
//! a server process, performs the JSON-RPC handshake, lists the server's tools,
//! and registers each as a first-class DRAKON tool named `mcp__<server>__<tool>`.
//!
//! MCP tools are subject to the same permission engine as built-in tools, so a
//! remote tool cannot bypass the workspace boundary or approval policy.

use std::{
    collections::HashMap,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout},
    sync::Mutex as AsyncMutex,
};

use crate::{
    error::ToolError,
    tools::{Tool, context::ToolContext, output::ToolOutput},
};

/// Configuration for one MCP server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Seconds to wait for the handshake.
    #[serde(default = "default_timeout")]
    pub startup_timeout_secs: u64,
}

fn default_timeout() -> u64 {
    15
}

/// A connected MCP server.
#[derive(Debug)]
pub struct McpClient {
    name: String,
    tools: Vec<McpToolInfo>,
    inner: Arc<McpInner>,
}

#[derive(Debug)]
struct McpInner {
    stdin: AsyncMutex<ChildStdin>,
    reader: AsyncMutex<BufReader<ChildStdout>>,
    next_id: AtomicI64,
    /// The child is kept alive for the lifetime of the client.
    _child: Mutex<Child>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct McpToolInfo {
    name: String,
    description: String,
    #[serde(default)]
    input_schema: Value,
}

/// A single MCP tool, registered into the DRAKON tool registry.
#[derive(Debug)]
pub struct McpTool {
    /// Full name: `mcp__<server>__<tool>`.
    name: String,
    description: String,
    schema: Value,
    server: String,
    tool: String,
    client: Arc<McpInner>,
}

impl McpClient {
    /// Spawn the server and complete the handshake.
    pub async fn connect(config: &McpServerConfig) -> Result<Self, String> {
        let mut command = tokio::process::Command::new(&config.command);
        command.args(&config.args);
        command.stdin(Stdio::piped());
        command.stdout(Stdio::piped());
        command.stderr(Stdio::inherit());
        command.kill_on_drop(true);
        for (key, value) in &config.env {
            command.env(key, value);
        }

        let mut child = command
            .spawn()
            .map_err(|error| format!("could not start MCP server `{}`: {error}", config.name))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("MCP server `{}` has no stdin", config.name))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("MCP server `{}` has no stdout", config.name))?;

        let inner = Arc::new(McpInner {
            stdin: AsyncMutex::new(stdin),
            reader: AsyncMutex::new(BufReader::new(stdout)),
            next_id: AtomicI64::new(1),
            _child: Mutex::new(child),
        });

        let timeout = Duration::from_secs(config.startup_timeout_secs.max(1));
        let handshake = async {
            // initialize
            let init = inner
                .request(
                    "initialize",
                    json!({
                        "protocolVersion": "2024-11-05",
                        "capabilities": {},
                        "clientInfo": {"name": "drakon", "version": env!("CARGO_PKG_VERSION")},
                    }),
                )
                .await?;
            let _ = init;

            // notifications/initialized
            inner.notify("notifications/initialized", json!({})).await?;

            // tools/list
            let response = inner.request("tools/list", json!({})).await?;
            let tools: Vec<McpToolInfo> = response
                .get("tools")
                .and_then(Value::as_array)
                .map(|tools| {
                    tools
                        .iter()
                        .filter_map(|tool| serde_json::from_value(tool.clone()).ok())
                        .collect()
                })
                .unwrap_or_default();

            Ok::<_, String>(tools)
        };

        let tools = tokio::time::timeout(timeout, handshake)
            .await
            .map_err(|_| format!("MCP server `{}` timed out during startup", config.name))??;

        Ok(Self {
            name: config.name.clone(),
            tools,
            inner,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn tool_count(&self) -> usize {
        self.tools.len()
    }

    /// Build DRAKON tools for every tool this server exposes.
    pub fn into_tools(self) -> Vec<Arc<dyn Tool>> {
        let inner = self.inner.clone();
        let server = self.name.clone();
        self.tools
            .into_iter()
            .map(|info| {
                let name = format!("mcp__{}__{}", server, info.name);
                Arc::new(McpTool {
                    name,
                    description: info.description,
                    schema: info.input_schema,
                    server: server.clone(),
                    tool: info.name,
                    client: inner.clone(),
                }) as Arc<dyn Tool>
            })
            .collect()
    }
}

impl McpInner {
    async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.send(&message).await?;
        self.read_response(id).await
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let message = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.send(&message).await
    }

    async fn send(&self, message: &Value) -> Result<(), String> {
        let mut line = serde_json::to_string(message).map_err(|error| error.to_string())?;
        line.push('\n');
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|error| format!("write to MCP server failed: {error}"))?;
        stdin
            .flush()
            .await
            .map_err(|error| format!("flush to MCP server failed: {error}"))?;
        Ok(())
    }

    async fn read_response(&self, expected_id: i64) -> Result<Value, String> {
        let mut reader = self.reader.lock().await;
        let mut line = String::new();
        loop {
            line.clear();
            let read = reader
                .read_line(&mut line)
                .await
                .map_err(|error| format!("read from MCP server failed: {error}"))?;
            if read == 0 {
                return Err("MCP server closed its output".to_string());
            }
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            // Skip notifications and responses to other ids.
            if message.get("id").and_then(Value::as_i64) != Some(expected_id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("MCP error");
                return Err(message.to_string());
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

#[async_trait::async_trait]
impl Tool for McpTool {
    fn name(&self) -> &'static str {
        // The name is dynamically allocated; leak it once so the trait's
        // `&'static str` contract holds for the process lifetime.
        Box::leak(self.name.clone().into_boxed_str())
    }

    fn description(&self) -> &'static str {
        Box::leak(self.description.clone().into_boxed_str())
    }

    fn schema(&self) -> Value {
        self.schema.clone()
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        // MCP tools are external capabilities; require network-level approval
        // unless the policy already allows it.
        ctx.permissions
            .check(
                crate::security::ApprovalRequest::new(
                    crate::security::Capability::Network,
                    crate::security::RiskLevel::Medium,
                    "call MCP tool",
                    format!("{} ({})", self.tool, self.server),
                ),
                crate::config::PermissionLevel::Ask,
            )
            .await
            .map_err(ToolError::Denied)?;

        let result = ctx
            .run_bounded(self.name(), async {
                self.client
                    .request("tools/call", json!({"name": self.tool, "arguments": args}))
                    .await
            })
            .await;

        match result {
            Ok(Ok(response)) => {
                let content = extract_content(&response);
                Ok(ToolOutput::text(content))
            }
            Ok(Err(message)) => Err(ToolError::Execution {
                tool: self.name().to_string(),
                message,
            }),
            Err(error) => Err(error),
        }
    }
}

/// Extract human-readable text from an MCP `tools/call` result.
fn extract_content(response: &Value) -> String {
    let content = response.get("content");
    match content {
        Some(Value::Array(items)) => {
            let mut out = String::new();
            for item in items {
                match item.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = item.get("text").and_then(Value::as_str) {
                            out.push_str(text);
                            out.push('\n');
                        }
                    }
                    Some("image") => {
                        out.push_str("[image]\n");
                    }
                    Some("resource") => {
                        out.push_str("[resource]\n");
                    }
                    _ => {
                        out.push_str(&item.to_string());
                        out.push('\n');
                    }
                }
            }
            out.trim().to_string()
        }
        Some(Value::String(text)) => text.clone(),
        _ => {
            if response
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                format!("MCP tool returned an error: {response}")
            } else {
                response.to_string()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_text_content() {
        let response = json!({
            "content": [
                {"type": "text", "text": "hello"},
                {"type": "text", "text": "world"}
            ]
        });
        assert_eq!(extract_content(&response), "hello\nworld");
    }

    #[test]
    fn extracts_error_flag() {
        let response = json!({"isError": true, "content": [{"type": "text", "text": "boom"}]});
        assert_eq!(extract_content(&response), "boom");
    }

    #[test]
    fn handles_string_content() {
        let response = json!({"content": "plain"});
        assert_eq!(extract_content(&response), "plain");
    }

    #[test]
    fn handles_missing_content() {
        let response = json!({"result": 42});
        assert!(extract_content(&response).contains("42"));
    }
}
