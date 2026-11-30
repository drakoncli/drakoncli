//! Hooks: user commands that run around tool execution.
//!
//! Hooks let a project enforce its own rules — for example running a formatter
//! after every write, or blocking a commit whose message does not follow a
//! convention. A hook is a normal shell command, so it goes through the same
//! permission checks as the `shell` tool.
//!
//! Hook exit codes:
//! * `0` — proceed (stdout is surfaced to the agent as advice).
//! * `2` — block the operation; stdout/stderr becomes the reason.
//! * anything else — a hook error, reported to the user but not blocking.

use std::{collections::HashMap, path::Path, time::Duration};

use serde::{Deserialize, Serialize};

use crate::config::PermissionLevel;
use crate::security::{ApprovalRequest, Capability, RiskLevel};

/// When a hook runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookPoint {
    /// Before a tool executes. Can block it.
    PreTool,
    /// After a tool executes. Cannot undo it, but can advise.
    PostTool,
}

impl HookPoint {
    pub fn as_str(self) -> &'static str {
        match self {
            HookPoint::PreTool => "pre_tool",
            HookPoint::PostTool => "post_tool",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "pre_tool" | "pre-tool" | "before" => Some(HookPoint::PreTool),
            "post_tool" | "post-tool" | "after" => Some(HookPoint::PostTool),
            _ => None,
        }
    }
}

/// A configured hook.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hook {
    pub point: HookPoint,
    /// Only run for tools matching these names; empty means all tools.
    pub tools: Vec<String>,
    /// Command to run. Receives context through environment variables.
    pub command: String,
    pub timeout_secs: u64,
}

impl Hook {
    pub fn matches(&self, tool: &str) -> bool {
        self.tools.is_empty() || self.tools.iter().any(|name| name == tool)
    }
}

/// Payload handed to a hook through environment variables.
#[derive(Debug, Clone)]
pub struct HookContext {
    pub tool: String,
    pub arguments: serde_json::Value,
    pub point: HookPoint,
    /// Tool output, for post-tool hooks.
    pub output: Option<String>,
    pub workspace: std::path::PathBuf,
}

impl HookContext {
    fn env(&self) -> HashMap<String, String> {
        let mut env = HashMap::new();
        env.insert("DRAKON_HOOK_TOOL".to_string(), self.tool.clone());
        env.insert("DRAKON_HOOK_ARGS".to_string(), self.arguments.to_string());
        env.insert(
            "DRAKON_HOOK_POINT".to_string(),
            self.point.as_str().to_string(),
        );
        env.insert(
            "DRAKON_HOOK_WORKSPACE".to_string(),
            self.workspace.to_string_lossy().into_owned(),
        );
        if let Some(output) = &self.output {
            env.insert("DRAKON_HOOK_OUTPUT".to_string(), output.clone());
        }
        env
    }
}

/// What a hook decided.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HookDecision {
    /// Proceed normally.
    #[default]
    Proceed,
    /// Block the operation, with a reason shown to the agent.
    Block { reason: String },
    /// Proceed, and pass advice from the hook to the agent.
    Advise { message: String },
}

/// Full result of running every matching hook.
#[derive(Debug, Clone, Default)]
pub struct HookOutcome {
    pub decision: HookDecision,
    /// Raw output of each hook that ran.
    pub ran: Vec<String>,
}

impl HookOutcome {
    pub fn is_blocked(&self) -> bool {
        matches!(self.decision, HookDecision::Block { .. })
    }
}

/// Runs configured hooks.
#[derive(Debug)]
pub struct HookEngine {
    hooks: Vec<Hook>,
}

impl HookEngine {
    pub fn new(hooks: Vec<Hook>) -> Self {
        Self { hooks }
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    pub fn hooks(&self) -> &[Hook] {
        &self.hooks
    }

    /// Run every hook matching this context.
    ///
    /// Execution is sequential and stops at the first `Block`, because running
    /// further hooks after a block would waste time and could double-report.
    pub async fn run(
        &self,
        ctx: &HookContext,
        permissions: &std::sync::Arc<crate::security::PermissionEngine>,
    ) -> HookOutcome {
        let mut outcome = HookOutcome::default();

        for hook in &self.hooks {
            if hook.point != ctx.point || !hook.matches(&ctx.tool) {
                continue;
            }

            // Hooks are shell commands and must satisfy the same policy.
            if let Err(reason) = permissions
                .check(
                    ApprovalRequest::new(
                        Capability::Shell,
                        RiskLevel::Medium,
                        format!("run {} hook", ctx.point.as_str()),
                        hook.command.clone(),
                    ),
                    PermissionLevel::Ask,
                )
                .await
            {
                outcome
                    .ran
                    .push(format!("{} skipped: {reason}", hook.command));
                continue;
            }

            match execute_hook(hook, ctx).await {
                HookResult::Proceed => {}
                HookResult::Blocked(reason) => {
                    outcome
                        .ran
                        .push(format!("{} blocked: {reason}", hook.command));
                    outcome.decision = HookDecision::Block { reason };
                    break;
                }
                HookResult::Advised(message) => {
                    outcome
                        .ran
                        .push(format!("{} advised: {message}", hook.command));
                    outcome.decision = HookDecision::Advise { message };
                }
                HookResult::Error(message) => {
                    outcome
                        .ran
                        .push(format!("{} errored: {message}", hook.command));
                }
            }
        }

        outcome
    }
}

enum HookResult {
    Proceed,
    Blocked(String),
    Advised(String),
    Error(String),
}

async fn execute_hook(hook: &Hook, ctx: &HookContext) -> HookResult {
    let timeout = Duration::from_secs(hook.timeout_secs.max(1));

    let mut command = tokio::process::Command::new("sh");
    command.arg("-c").arg(&hook.command);
    command.current_dir(&ctx.workspace);
    command.stdin(std::process::Stdio::null());
    command.stdout(std::process::Stdio::piped());
    command.stderr(std::process::Stdio::piped());
    command.kill_on_drop(true);
    for (key, value) in ctx.env() {
        command.env(key, value);
    }

    let spawned = match command.spawn() {
        Ok(spawned) => spawned,
        Err(error) => return HookResult::Error(format!("could not start hook: {error}")),
    };

    let output = match tokio::time::timeout(timeout, spawned.wait_with_output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => return HookResult::Error(format!("hook failed: {error}")),
        Err(_) => return HookResult::Error(format!("hook timed out after {}s", hook.timeout_secs)),
    };

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    match output.status.code() {
        Some(0) => {
            if stdout.is_empty() {
                HookResult::Proceed
            } else {
                HookResult::Advised(stdout)
            }
        }
        Some(2) => {
            let reason = if stdout.is_empty() {
                if stderr.is_empty() {
                    format!("blocked by hook `{}`", hook.command)
                } else {
                    stderr
                }
            } else {
                stdout
            };
            HookResult::Blocked(reason)
        }
        other => HookResult::Error(format!(
            "hook exited with code {other:?}: {}",
            if stderr.is_empty() { stdout } else { stderr }
        )),
    }
}

/// Load hooks from `<workspace>/.drakon/hooks.toml`.
///
/// A missing or malformed file is not fatal: malformed files are reported so the
/// user can fix them, but DRAKON continues without hooks.
pub fn load_hooks(workspace: &Path) -> Result<Vec<Hook>, String> {
    let path = workspace.join(".drakon").join("hooks.toml");
    let Ok(contents) = std::fs::read_to_string(&path) else {
        return Ok(Vec::new());
    };

    #[derive(Deserialize)]
    struct File {
        #[serde(default)]
        hooks: Vec<RawHook>,
    }

    #[derive(Deserialize)]
    struct RawHook {
        point: String,
        #[serde(default)]
        tools: Vec<String>,
        command: String,
        #[serde(default = "default_timeout")]
        timeout_secs: u64,
    }

    fn default_timeout() -> u64 {
        30
    }

    let parsed: File = toml::from_str(&contents)
        .map_err(|error| format!("invalid hooks file {}: {error}", path.display()))?;

    let mut hooks = Vec::new();
    for raw in parsed.hooks {
        let Some(point) = HookPoint::parse(&raw.point) else {
            return Err(format!(
                "unknown hook point `{}` in {}",
                raw.point,
                path.display()
            ));
        };
        hooks.push(Hook {
            point,
            tools: raw.tools,
            command: raw.command,
            timeout_secs: raw.timeout_secs.max(1),
        });
    }

    Ok(hooks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{ApprovalMode, Config},
        security::{AuditLog, AutoApprover, PermissionEngine},
    };
    use std::sync::Arc;

    fn engine(hooks: Vec<Hook>) -> (HookEngine, Arc<PermissionEngine>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().canonicalize().expect("canonical");
        let permissions = Arc::new(PermissionEngine::new(
            Config::default().permissions,
            ApprovalMode::Auto,
            Arc::new(AutoApprover),
            Arc::new(AuditLog::in_memory()),
            workspace.clone(),
        ));
        (HookEngine::new(hooks), permissions, dir)
    }

    fn context(workspace: &Path, tool: &str, point: HookPoint) -> HookContext {
        HookContext {
            tool: tool.into(),
            arguments: serde_json::json!({"path": "a.rs"}),
            point,
            output: None,
            workspace: workspace.to_path_buf(),
        }
    }

    #[test]
    fn hook_point_parsing() {
        assert_eq!(HookPoint::parse("pre_tool"), Some(HookPoint::PreTool));
        assert_eq!(HookPoint::parse("after"), Some(HookPoint::PostTool));
        assert_eq!(HookPoint::parse("nope"), None);
    }

    #[test]
    fn hooks_match_by_tool_name() {
        let hook = Hook {
            point: HookPoint::PreTool,
            tools: vec!["write_file".into()],
            command: "true".into(),
            timeout_secs: 5,
        };
        assert!(hook.matches("write_file"));
        assert!(!hook.matches("read_file"));

        let all = Hook {
            tools: vec![],
            ..hook
        };
        assert!(all.matches("read_file"));
    }

    #[tokio::test]
    async fn exit_code_zero_proceeds() {
        let (engine, permissions, dir) = engine(vec![Hook {
            point: HookPoint::PreTool,
            tools: vec![],
            command: "exit 0".into(),
            timeout_secs: 10,
        }]);

        let outcome = engine
            .run(
                &context(dir.path(), "write_file", HookPoint::PreTool),
                &permissions,
            )
            .await;
        assert_eq!(outcome.decision, HookDecision::Proceed);
    }

    #[tokio::test]
    async fn exit_code_two_blocks_with_reason() {
        let (engine, permissions, dir) = engine(vec![Hook {
            point: HookPoint::PreTool,
            tools: vec![],
            command: "echo 'no writes on main'; exit 2".into(),
            timeout_secs: 10,
        }]);

        let outcome = engine
            .run(
                &context(dir.path(), "write_file", HookPoint::PreTool),
                &permissions,
            )
            .await;
        assert!(outcome.is_blocked());
        assert!(
            matches!(&outcome.decision, HookDecision::Block { reason } if reason.contains("no writes on main"))
        );
    }

    #[tokio::test]
    async fn stdout_becomes_advice() {
        let (engine, permissions, dir) = engine(vec![Hook {
            point: HookPoint::PostTool,
            tools: vec!["write_file".to_string()],
            command: "echo 'remember to run cargo fmt'".into(),
            timeout_secs: 10,
        }]);

        let outcome = engine
            .run(
                &context(dir.path(), "write_file", HookPoint::PostTool),
                &permissions,
            )
            .await;
        assert!(
            matches!(&outcome.decision, HookDecision::Advise { message } if message.contains("cargo fmt"))
        );
    }

    #[tokio::test]
    async fn hooks_receive_context_in_environment() {
        let (engine, permissions, dir) = engine(vec![Hook {
            point: HookPoint::PreTool,
            tools: vec![],
            command: "echo \"tool=$DRAKON_HOOK_TOOL point=$DRAKON_HOOK_POINT\"".into(),
            timeout_secs: 10,
        }]);

        let outcome = engine
            .run(
                &context(dir.path(), "edit_file", HookPoint::PreTool),
                &permissions,
            )
            .await;
        assert!(
            matches!(&outcome.decision, HookDecision::Advise { message } if message.contains("tool=edit_file"))
        );
    }

    #[tokio::test]
    async fn hook_errors_do_not_block() {
        let (engine, permissions, dir) = engine(vec![Hook {
            point: HookPoint::PreTool,
            tools: vec![],
            command: "exit 7".into(),
            timeout_secs: 10,
        }]);

        let outcome = engine
            .run(
                &context(dir.path(), "write_file", HookPoint::PreTool),
                &permissions,
            )
            .await;
        assert_eq!(outcome.decision, HookDecision::Proceed);
        assert!(outcome.ran.iter().any(|line| line.contains("errored")));
    }

    #[tokio::test]
    async fn timed_out_hooks_report_error() {
        let (engine, permissions, dir) = engine(vec![Hook {
            point: HookPoint::PreTool,
            tools: vec![],
            command: "sleep 10".into(),
            timeout_secs: 1,
        }]);

        let outcome = engine
            .run(
                &context(dir.path(), "write_file", HookPoint::PreTool),
                &permissions,
            )
            .await;
        assert_eq!(outcome.decision, HookDecision::Proceed);
        assert!(outcome.ran.iter().any(|line| line.contains("timed out")));
    }

    #[tokio::test]
    async fn hooks_run_in_workspace_directory() {
        let (engine, permissions, dir) = engine(vec![Hook {
            point: HookPoint::PreTool,
            tools: vec![],
            command: "pwd".into(),
            timeout_secs: 10,
        }]);

        let ctx = context(dir.path(), "write_file", HookPoint::PreTool);
        let outcome = engine.run(&ctx, &permissions).await;
        // macOS reports /private/tmp for /tmp tempdirs.
        if let HookDecision::Advise { message } = &outcome.decision {
            assert!(message.contains("tmp"), "hook cwd: {message}");
        } else {
            panic!("expected advice, got {:?}", outcome.decision);
        }
    }

    #[test]
    fn loads_hooks_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical");
        std::fs::create_dir_all(root.join(".drakon")).expect("mkdir");
        std::fs::write(
            root.join(".drakon/hooks.toml"),
            r#"
[[hooks]]
point = "post_tool"
tools = ["write_file", "edit_file"]
command = "rustfmt $DRAKON_HOOK_FILE"
timeout_secs = 20
"#,
        )
        .expect("write");

        let hooks = load_hooks(&root).expect("load");
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].point, HookPoint::PostTool);
        assert_eq!(hooks[0].tools, vec!["write_file", "edit_file"]);
        assert_eq!(hooks[0].timeout_secs, 20);
    }

    #[test]
    fn missing_hooks_file_is_not_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(load_hooks(dir.path()).expect("load").is_empty());
    }

    #[test]
    fn malformed_hooks_file_reports_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical");
        std::fs::create_dir_all(root.join(".drakon")).expect("mkdir");
        std::fs::write(root.join(".drakon/hooks.toml"), "not = valid = toml").expect("write");

        let error = load_hooks(&root).expect_err("must fail");
        assert!(error.contains("hooks file"));
    }
}
