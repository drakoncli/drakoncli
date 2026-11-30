//! Execution context handed to every tool.
//!
//! The context bundles the permission engine, workspace root, resource limits
//! and a cancellation token. Tools never construct their own permissions; they
//! always go through `ctx`.

use std::{path::PathBuf, sync::Arc, time::Duration};

use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::{
    config::ToolsConfig,
    security::{PermissionEngine, ResolvedPath},
};

/// Progress events a tool may emit while running.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolEvent {
    /// A human-readable progress line.
    Progress { tool: String, message: String },
}

/// Everything a tool needs to run safely.
///
/// Cheap to clone: the permission engine is shared through an `Arc`, and the
/// cancellation token and limits are themselves clones. Sub-agents each get
/// their own copy so they can be configured (timeout, event sink) independently
/// while sharing one workspace policy.
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub workspace: PathBuf,
    pub permissions: Arc<PermissionEngine>,
    pub limits: ToolsConfig,
    pub cancel: CancellationToken,
    /// Per-tool timeout, overridable by the caller.
    pub timeout: Duration,
    /// Optional progress sink.
    events: Option<tokio::sync::mpsc::UnboundedSender<ToolEvent>>,
}

impl ToolContext {
    pub fn new(
        workspace: PathBuf,
        permissions: Arc<PermissionEngine>,
        limits: ToolsConfig,
        cancel: CancellationToken,
    ) -> Self {
        let timeout = Duration::from_secs(limits.timeout_secs);
        Self {
            workspace,
            permissions,
            limits,
            cancel,
            timeout,
            events: None,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_events(mut self, events: tokio::sync::mpsc::UnboundedSender<ToolEvent>) -> Self {
        self.events = Some(events);
        self
    }

    /// Emit a progress line, if a sink is attached.
    pub fn progress(&self, tool: &str, message: impl Into<String>) {
        if let Some(events) = &self.events {
            let _ = events.send(ToolEvent::Progress {
                tool: tool.to_string(),
                message: message.into(),
            });
        }
    }

    /// Resolve and permission-check a read path.
    pub async fn resolve_read(&self, path: &str) -> Result<ResolvedPath, String> {
        self.permissions.check_read(path).await
    }

    /// Resolve and permission-check a write path.
    pub async fn resolve_write(&self, path: &str) -> Result<ResolvedPath, String> {
        self.permissions.check_write(path).await
    }

    /// Run a future under the tool timeout and cancellation token.
    ///
    /// Returns `Timeout` or `Cancelled` errors rather than hanging.
    pub async fn run_bounded<F, T>(
        &self,
        tool: &str,
        future: F,
    ) -> Result<T, crate::error::ToolError>
    where
        F: std::future::Future<Output = T>,
    {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(crate::error::ToolError::Cancelled {
                tool: tool.to_string(),
            }),
            result = tokio::time::timeout(self.timeout, future) => match result {
                Ok(value) => Ok(value),
                Err(_) => Err(crate::error::ToolError::Timeout {
                    tool: tool.to_string(),
                    seconds: self.timeout.as_secs(),
                }),
            },
        }
    }

    /// Whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Config,
        security::{AuditLog, AutoApprover},
    };

    fn context(timeout_secs: u64) -> (ToolContext, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().canonicalize().expect("canonical");
        let engine = Arc::new(PermissionEngine::new(
            Config::default().permissions,
            crate::config::ApprovalMode::Auto,
            Arc::new(AutoApprover),
            Arc::new(AuditLog::in_memory()),
            workspace.clone(),
        ));
        let ctx = ToolContext::new(
            workspace,
            engine,
            Config::default().tools,
            CancellationToken::new(),
        )
        .with_timeout(Duration::from_secs(timeout_secs));
        (ctx, dir)
    }

    #[tokio::test]
    async fn bounded_run_times_out() {
        let (ctx, _dir) = context(1);
        let result = ctx
            .run_bounded("slow", async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                42u32
            })
            .await;
        assert!(matches!(
            result,
            Err(crate::error::ToolError::Timeout { .. })
        ));
    }

    #[tokio::test]
    async fn bounded_run_respects_cancellation() {
        let (ctx, _dir) = context(30);
        ctx.cancel.cancel();
        let result = ctx.run_bounded("slow", async { 1u32 }).await;
        assert!(matches!(
            result,
            Err(crate::error::ToolError::Cancelled { .. })
        ));
    }

    #[tokio::test]
    async fn bounded_run_returns_value() {
        let (ctx, _dir) = context(30);
        let value = ctx.run_bounded("fast", async { 7u32 }).await.expect("ok");
        assert_eq!(value, 7);
    }
}
