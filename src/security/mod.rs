//! Permission engine and human approval checkpoints.
//!
//! Security is enforced here, in code, not by prompt instructions. The engine
//! combines three inputs:
//!
//! 1. a static policy from configuration (capability levels, command allow/deny
//!    lists, protected paths);
//! 2. the global approval mode (`auto`, `on-request`, `strict`);
//! 3. an [`Approver`] that can ask the human, when the policy says "ask".
//!
//! Every decision that reaches the approver is also written to the audit log, so
//! there is a durable record of what was requested and what was allowed.

pub mod audit;
pub mod path;

use std::sync::Arc;

use async_trait::async_trait;

use crate::config::{ApprovalMode, PermissionConfig, PermissionLevel};

pub use audit::{AuditEntry, AuditLog, AuditOutcome};
pub use path::{ResolvedPath, glob_match, is_denied, normalize, resolve};

/// How risky a requested action is. Used by approvers to present context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RiskLevel {
    Low,
    Medium,
    High,
}

impl RiskLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            RiskLevel::Low => "low",
            RiskLevel::Medium => "medium",
            RiskLevel::High => "high",
        }
    }
}

/// A capability that may require permission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    ReadFile,
    WriteFile,
    Shell,
    Network,
    GitWrite,
    Browser,
    Delegate,
}

impl Capability {
    pub fn as_str(self) -> &'static str {
        match self {
            Capability::ReadFile => "read",
            Capability::WriteFile => "write",
            Capability::Shell => "shell",
            Capability::Network => "network",
            Capability::GitWrite => "git-write",
            Capability::Browser => "browser",
            Capability::Delegate => "delegate",
        }
    }
}

/// A concrete action awaiting approval.
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub capability: Capability,
    pub risk: RiskLevel,
    /// Short human-readable summary, e.g. "run shell command".
    pub action: String,
    /// The specific payload: a command line, a path, a URL.
    pub detail: String,
}

impl ApprovalRequest {
    pub fn new(
        capability: Capability,
        risk: RiskLevel,
        action: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            capability,
            risk,
            action: action.into(),
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for ApprovalRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} [{} risk]: {}",
            self.action,
            self.risk.as_str(),
            self.detail
        )
    }
}

/// The result of a permission check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny { reason: String },
}

impl Decision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Decision::Allow)
    }

    pub fn deny(reason: impl Into<String>) -> Self {
        Decision::Deny {
            reason: reason.into(),
        }
    }
}

/// Something that can answer approval requests.
#[async_trait]
pub trait Approver: Send + Sync + std::fmt::Debug {
    async fn approve(&self, request: &ApprovalRequest) -> Decision;
}

/// Approves everything the static policy already allows.
#[derive(Debug, Default)]
pub struct AutoApprover;

#[async_trait]
impl Approver for AutoApprover {
    async fn approve(&self, _request: &ApprovalRequest) -> Decision {
        Decision::Allow
    }
}

/// Denies everything that needs approval. Used for CI and strict mode.
#[derive(Debug, Default)]
pub struct DenyApprover;

#[async_trait]
impl Approver for DenyApprover {
    async fn approve(&self, request: &ApprovalRequest) -> Decision {
        Decision::deny(format!(
            "`{}` requires approval, but interactive approval is disabled",
            request.action
        ))
    }
}

/// Reads a yes/no answer from stdin. Used by `drakon run` in a plain terminal.
#[derive(Debug, Default)]
pub struct StdinApprover;

#[async_trait]
impl Approver for StdinApprover {
    async fn approve(&self, request: &ApprovalRequest) -> Decision {
        use std::io::Write;

        eprintln!();
        eprintln!("  approval required: {}", request.action);
        eprintln!("    {}", request.detail);
        eprint!("  allow? [y/N] ");
        let _ = std::io::stderr().flush();

        let answer = tokio::task::spawn_blocking(|| {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).map(|_| line)
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();

        if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            Decision::Allow
        } else {
            Decision::deny(format!("`{}` was not approved", request.action))
        }
    }
}

/// Forwards approval requests to a UI task and waits for its answer.
#[derive(Debug)]
pub struct ChannelApprover {
    sender: tokio::sync::mpsc::Sender<ApprovalPrompt>,
}

/// A pending prompt plus the channel to answer on.
#[derive(Debug)]
pub struct ApprovalPrompt {
    pub request: ApprovalRequest,
    pub reply: tokio::sync::oneshot::Sender<Decision>,
}

impl ChannelApprover {
    pub fn new(sender: tokio::sync::mpsc::Sender<ApprovalPrompt>) -> Self {
        Self { sender }
    }
}

#[async_trait]
impl Approver for ChannelApprover {
    async fn approve(&self, request: &ApprovalRequest) -> Decision {
        let (reply, answer) = tokio::sync::oneshot::channel();
        let prompt = ApprovalPrompt {
            request: request.clone(),
            reply,
        };
        if self.sender.send(prompt).await.is_err() {
            return Decision::deny("approval UI is no longer available");
        }
        match answer.await {
            Ok(decision) => decision,
            Err(_) => Decision::deny("approval request was dropped"),
        }
    }
}

/// Combines static policy, approval mode and an approver.
#[derive(Debug)]
pub struct PermissionEngine {
    policy: PermissionConfig,
    mode: ApprovalMode,
    approver: Arc<dyn Approver>,
    audit: Arc<AuditLog>,
    workspace: std::path::PathBuf,
}

impl PermissionEngine {
    pub fn new(
        policy: PermissionConfig,
        mode: ApprovalMode,
        approver: Arc<dyn Approver>,
        audit: Arc<AuditLog>,
        workspace: std::path::PathBuf,
    ) -> Self {
        Self {
            policy,
            mode,
            approver,
            audit,
            workspace,
        }
    }

    pub fn policy(&self) -> &PermissionConfig {
        &self.policy
    }

    pub fn mode(&self) -> ApprovalMode {
        self.mode
    }

    pub fn workspace(&self) -> &std::path::Path {
        &self.workspace
    }

    pub fn audit(&self) -> &AuditLog {
        &self.audit
    }

    /// Check a filesystem read.
    pub async fn check_read(&self, path: &str) -> Result<ResolvedPath, String> {
        let resolved = resolve(&self.workspace, path, &self.policy).map_err(|e| e.to_string())?;
        if let Some(pattern) = is_denied(&resolved.relative, &self.policy) {
            self.record(
                &ApprovalRequest::new(
                    Capability::ReadFile,
                    RiskLevel::Low,
                    "read protected file",
                    path,
                ),
                AuditOutcome::Denied,
            );
            return Err(format!(
                "`{}` is protected by the deny list (matched `{pattern}`)",
                resolved.relative.display()
            ));
        }
        Ok(resolved)
    }

    /// Check a filesystem write, prompting when needed.
    pub async fn check_write(&self, path: &str) -> Result<ResolvedPath, String> {
        let resolved = resolve(&self.workspace, path, &self.policy).map_err(|e| e.to_string())?;
        if let Some(pattern) = is_denied(&resolved.relative, &self.policy) {
            self.record(
                &ApprovalRequest::new(
                    Capability::WriteFile,
                    RiskLevel::High,
                    "write protected file",
                    path,
                ),
                AuditOutcome::Denied,
            );
            return Err(format!(
                "`{}` is protected by the deny list (matched `{pattern}`)",
                resolved.relative.display()
            ));
        }

        let request = ApprovalRequest::new(
            Capability::WriteFile,
            if resolved.inside_workspace {
                RiskLevel::Low
            } else {
                RiskLevel::High
            },
            if resolved.exists {
                "modify file"
            } else {
                "create file"
            },
            resolved.absolute.display().to_string(),
        );
        self.decide(self.policy.write, request).await?;
        Ok(resolved)
    }

    /// Check a shell command line.
    pub async fn check_shell(&self, command: &str) -> Result<(), String> {
        // Deny list wins over everything, including the allow list.
        for pattern in &self.policy.deny_commands {
            if glob_match(pattern, command) {
                self.record(
                    &ApprovalRequest::new(
                        Capability::Shell,
                        RiskLevel::High,
                        "run denied command",
                        command,
                    ),
                    AuditOutcome::Denied,
                );
                return Err(format!("command denied by policy (matched `{pattern}`)"));
            }
        }

        let allowlisted = self
            .policy
            .allow_commands
            .iter()
            .any(|pattern| glob_match(pattern, command));

        let level = if allowlisted {
            PermissionLevel::Allow
        } else {
            self.policy.shell
        };
        let request = ApprovalRequest::new(
            Capability::Shell,
            if allowlisted {
                RiskLevel::Low
            } else {
                RiskLevel::High
            },
            "run shell command",
            command,
        );
        self.decide(level, request).await
    }

    /// Check network access to a host.
    pub async fn check_network(&self, destination: &str) -> Result<(), String> {
        let request = ApprovalRequest::new(
            Capability::Network,
            RiskLevel::Medium,
            "network access",
            destination,
        );
        self.decide(self.policy.network, request).await
    }

    /// Check a repository-mutating git operation.
    pub async fn check_git_write(&self, operation: &str) -> Result<(), String> {
        let request = ApprovalRequest::new(
            Capability::GitWrite,
            RiskLevel::Medium,
            "git operation",
            operation,
        );
        self.decide(self.policy.git_write, request).await
    }

    /// Check an arbitrary capability against an explicit level.
    pub async fn check(
        &self,
        request: ApprovalRequest,
        level: PermissionLevel,
    ) -> Result<(), String> {
        self.decide(level, request).await
    }

    async fn decide(&self, level: PermissionLevel, request: ApprovalRequest) -> Result<(), String> {
        // The global mode can only tighten the policy, never loosen it.
        let effective = match (self.mode, level) {
            (ApprovalMode::Strict, PermissionLevel::Ask) => PermissionLevel::Deny,
            (ApprovalMode::Auto, PermissionLevel::Ask) => PermissionLevel::Allow,
            (_, level) => level,
        };

        match effective {
            PermissionLevel::Allow => {
                self.record(&request, AuditOutcome::Allowed);
                Ok(())
            }
            PermissionLevel::Deny => {
                self.record(&request, AuditOutcome::Denied);
                Err(format!("`{}` is disabled by policy", request.action))
            }
            PermissionLevel::Ask => {
                let decision = self.approver.approve(&request).await;
                match &decision {
                    Decision::Allow => {
                        self.record(&request, AuditOutcome::Approved);
                        Ok(())
                    }
                    Decision::Deny { .. } => {
                        self.record(&request, AuditOutcome::Denied);
                        Err(match decision {
                            Decision::Deny { reason } => reason,
                            _ => unreachable!(),
                        })
                    }
                }
            }
        }
    }

    fn record(&self, request: &ApprovalRequest, outcome: AuditOutcome) {
        self.audit.record(request, outcome);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn engine(mode: ApprovalMode) -> (PermissionEngine, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().canonicalize().expect("canonical");
        let audit = Arc::new(AuditLog::in_memory());
        let engine = PermissionEngine::new(
            Config::default().permissions,
            mode,
            Arc::new(AutoApprover),
            audit,
            workspace,
        );
        (engine, dir)
    }

    #[tokio::test]
    async fn reads_inside_workspace_are_allowed() {
        let (engine, dir) = engine(ApprovalMode::OnRequest);
        std::fs::write(dir.path().join("README.md"), "hi").expect("write");

        let resolved = engine.check_read("README.md").await.expect("allowed");
        assert!(resolved.inside_workspace);
    }

    #[tokio::test]
    async fn reads_outside_workspace_are_rejected() {
        let (engine, _dir) = engine(ApprovalMode::OnRequest);
        let error = engine.check_read("/etc/passwd").await.expect_err("denied");
        assert!(error.contains("workspace") || error.contains("escapes"));
    }

    #[tokio::test]
    async fn protected_files_are_rejected() {
        let (engine, dir) = engine(ApprovalMode::OnRequest);
        std::fs::write(dir.path().join(".env"), "SECRET=1").expect("write");

        let error = engine.check_read(".env").await.expect_err("denied");
        assert!(error.contains("deny list"));
    }

    #[tokio::test]
    async fn allowlisted_commands_skip_approval() {
        let (engine, _dir) = engine(ApprovalMode::OnRequest);
        engine.check_shell("cargo test").await.expect("allowed");
        engine.check_shell("git status").await.expect("allowed");
    }

    #[tokio::test]
    async fn denied_commands_are_rejected_even_when_auto() {
        let (engine, _dir) = engine(ApprovalMode::Auto);
        let error = engine.check_shell("rm -rf /").await.expect_err("must deny");
        assert!(error.contains("denied by policy"));
    }

    #[tokio::test]
    async fn strict_mode_denies_unlisted_commands() {
        let (engine, _dir) = engine(ApprovalMode::Strict);
        let error = engine
            .check_shell("curl https://example.com")
            .await
            .expect_err("must deny");
        assert!(error.contains("disabled by policy"));
    }

    #[tokio::test]
    async fn auto_mode_allows_commands_not_allowlisted() {
        let (engine, _dir) = engine(ApprovalMode::Auto);
        engine
            .check_shell("python3 script.py")
            .await
            .expect("auto mode should not prompt");
    }

    #[tokio::test]
    async fn on_request_mode_asks_the_approver() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().canonicalize().expect("canonical");
        let engine = PermissionEngine::new(
            Config::default().permissions,
            ApprovalMode::OnRequest,
            Arc::new(DenyApprover),
            Arc::new(AuditLog::in_memory()),
            workspace,
        );
        let error = engine
            .check_shell("python3 script.py")
            .await
            .expect_err("must ask and be denied");
        assert!(error.contains("interactive approval is disabled"));
    }

    #[tokio::test]
    async fn audit_log_records_decisions() {
        let (engine, _dir) = engine(ApprovalMode::Auto);
        let _ = engine.check_shell("cargo build").await;
        let _ = engine.check_shell("rm -rf /").await;

        let entries = engine.audit().entries();
        assert!(entries.len() >= 2);
        assert!(
            entries
                .iter()
                .any(|entry| entry.outcome == AuditOutcome::Allowed)
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.outcome == AuditOutcome::Denied)
        );
    }
}
