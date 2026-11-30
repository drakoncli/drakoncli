//! Shell execution, git operations and patch application.
//!
//! The shell tool runs a *single* command through `sh -c`. It is the most
//! dangerous capability in the runtime, so it is gated twice: the deny list is
//! checked first and wins over everything, then the allow list or the configured
//! `shell` level decides whether the human is asked.
//!
//! Output is streamed with a hard cap on retained bytes, and the child process is
//! killed when the tool context is cancelled or the timeout expires.

use std::{process::Stdio, sync::Arc, time::Duration};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

use crate::{
    error::ToolError,
    tools::{
        Tool,
        context::ToolContext,
        invalid, optional_bool, optional_str, optional_usize,
        output::{OutputKind, ToolOutput},
        required_str, truncate_output,
    },
};

pub fn tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(Shell),
        Arc::new(ApplyPatch),
        Arc::new(GitStatus),
        Arc::new(GitDiff),
        Arc::new(GitLog),
        Arc::new(GitCommit),
    ]
}

// ---------------------------------------------------------------------------
// shell
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct Shell;

#[async_trait]
impl Tool for Shell {
    fn name(&self) -> &'static str {
        "shell"
    }

    fn description(&self) -> &'static str {
        "Run a shell command in the workspace and return its combined output and exit code. \
         Commands are subject to the configured permission policy. Use this for builds, tests, \
         package managers and other tooling; prefer the dedicated file tools for reading and editing."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Command line to execute via `sh -c`."},
                "cwd": {"type": "string", "description": "Working directory relative to the workspace."},
                "timeout_secs": {"type": "integer", "minimum": 1, "description": "Override the default timeout."}
            },
            "required": ["command"],
            "additionalProperties": false
        })
    }

    fn mutates(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let command = required_str(&args, self.name(), "command")?;

        ctx.permissions
            .check_shell(&command)
            .await
            .map_err(ToolError::Denied)?;

        let cwd = match optional_str(&args, "cwd") {
            Some(cwd) => {
                let resolved = ctx
                    .resolve_read(&cwd)
                    .await
                    .map_err(|reason| invalid(self.name(), reason))?;
                resolved.absolute
            }
            None => ctx.workspace.clone(),
        };

        let timeout = optional_usize(&args, "timeout_secs")
            .map(|secs| Duration::from_secs(secs as u64))
            .unwrap_or(ctx.timeout);

        run_command(ctx, self.name(), &command, &cwd, timeout).await
    }
}

/// Shared process runner for shell and git tools.
///
/// Both pipes are drained concurrently to avoid the classic deadlock where the
/// child blocks writing to stderr while the parent waits for stdout EOF. Stored
/// output is capped; the remainder is read and discarded so the child can finish.
async fn run_command(
    ctx: &ToolContext,
    tool: &str,
    command: &str,
    cwd: &std::path::Path,
    timeout: Duration,
) -> Result<ToolOutput, ToolError> {
    let mut child = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .env("DRAKON", "1")
        .env("CI", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|source| ToolError::Execution {
            tool: tool.into(),
            message: format!("could not start command: {source}"),
        })?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let cap = ctx.limits.max_output_bytes;

    let mut execution = Box::pin(async move {
        let (out, err, status) =
            tokio::join!(drain(stdout, cap), drain(stderr, cap), child.wait(),);
        (out, err, status)
    });

    let outcome = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => Err(ToolError::Cancelled { tool: tool.into() }),
        result = tokio::time::timeout(timeout, &mut execution) => match result {
            Ok(value) => Ok(value),
            Err(_) => Err(ToolError::Timeout {
                tool: tool.into(),
                seconds: timeout.as_secs(),
            }),
        },
    };

    // On timeout/cancellation the future is dropped here, which kills the child
    // because `kill_on_drop(true)` was set.
    let (stdout_bytes, stderr_bytes, status) = outcome?;

    let stdout_text = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let stderr_text = String::from_utf8_lossy(&stderr_bytes).into_owned();
    let code = status.ok().and_then(|status| status.code());

    let mut body = String::new();
    if !stdout_text.is_empty() {
        body.push_str(&stdout_text);
    }
    if !stderr_text.is_empty() {
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(&stderr_text);
    }
    if body.trim().is_empty() {
        body.push_str("(no output)");
    }

    let failed = code.is_some_and(|code| code != 0);
    let body = truncate_output(&body, cap);
    let header = match code {
        Some(code) => format!("exit code: {code}\n{body}"),
        None => format!("terminated by signal\n{body}"),
    };

    let output = ToolOutput::text(header)
        .with_kind(OutputKind::Command)
        .with_exit_code(code);

    Ok(if failed {
        ToolOutput {
            is_error: true,
            ..output
        }
    } else {
        output
    })
}

/// Read a pipe to EOF, retaining at most `cap` bytes.
async fn drain<R>(stream: Option<R>, cap: usize) -> Vec<u8>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let Some(mut stream) = stream else {
        return Vec::new();
    };
    let mut stored = Vec::new();
    let mut scratch = [0u8; 8192];
    loop {
        match stream.read(&mut scratch).await {
            Ok(0) => break,
            Ok(read) => {
                if stored.len() < cap {
                    let room = cap - stored.len();
                    stored.extend_from_slice(&scratch[..read.min(room)]);
                }
            }
            Err(_) => break,
        }
    }
    stored
}

// ---------------------------------------------------------------------------
// apply_patch
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct ApplyPatch;

#[async_trait]
impl Tool for ApplyPatch {
    fn name(&self) -> &'static str {
        "apply_patch"
    }

    fn description(&self) -> &'static str {
        "Apply a unified diff patch inside the workspace using `git apply`. Use when a change \
         spans many hunks; prefer edit_file for single targeted changes."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "patch": {"type": "string", "description": "Unified diff text."},
                "check_only": {"type": "boolean", "description": "Verify the patch applies without changing files."},
                "3way": {"type": "boolean", "description": "Allow three-way merge fallback (default true)."}
            },
            "required": ["patch"],
            "additionalProperties": false
        })
    }

    fn mutates(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let patch = required_str(&args, self.name(), "patch")?;
        let check_only = optional_bool(&args, "check_only", false);
        let three_way = optional_bool(&args, "3way", true);

        // Every path the patch touches must pass the workspace boundary check.
        let targets = patch_target_paths(&patch);
        if targets.is_empty() {
            return Err(invalid(
                self.name(),
                "patch contains no file headers (`---`/`+++` lines)",
            ));
        }
        for target in &targets {
            ctx.resolve_write(target)
                .await
                .map_err(|reason| invalid(self.name(), reason))?;
        }

        let dir = tempfile::tempdir().map_err(|source| ToolError::Execution {
            tool: self.name().into(),
            message: format!("could not create temp dir: {source}"),
        })?;
        let patch_file = dir.path().join("change.patch");
        tokio::fs::write(&patch_file, &patch)
            .await
            .map_err(|source| ToolError::Execution {
                tool: self.name().into(),
                message: source.to_string(),
            })?;

        let mut command = String::from("git apply");
        if check_only {
            command.push_str(" --check");
        }
        if three_way && !check_only {
            command.push_str(" --3way");
        }
        command.push_str(&format!(" {}", shell_quote(&patch_file.to_string_lossy())));

        let output = run_command(ctx, self.name(), &command, &ctx.workspace, ctx.timeout).await?;
        Ok(if output.is_error {
            ToolOutput::error(format!("patch did not apply\n{}", output.content))
        } else {
            ToolOutput::text(if check_only {
                format!("patch applies cleanly\n{}", output.content)
            } else {
                format!("patch applied\n{}", output.content)
            })
            .with_kind(OutputKind::Diff)
        })
    }
}

// ---------------------------------------------------------------------------
// git tools
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct GitStatus;

#[async_trait]
impl Tool for GitStatus {
    fn name(&self) -> &'static str {
        "git_status"
    }

    fn description(&self) -> &'static str {
        "Show the working tree status as porcelain output: branch, staged, modified and untracked files."
    }

    fn schema(&self) -> Value {
        json!({"type": "object", "properties": {}, "additionalProperties": false})
    }

    async fn execute(&self, ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        let output = run_command(
            ctx,
            self.name(),
            "git status --porcelain=v1 --branch",
            &ctx.workspace,
            ctx.timeout,
        )
        .await?;
        Ok(if output.is_error {
            ToolOutput::error(output.content)
        } else {
            output
        })
    }
}

#[derive(Debug)]
struct GitDiff;

#[async_trait]
impl Tool for GitDiff {
    fn name(&self) -> &'static str {
        "git_diff"
    }

    fn description(&self) -> &'static str {
        "Show unstaged changes, or the diff for a specific path or revision range."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Limit the diff to this path."},
                "staged": {"type": "boolean", "description": "Show staged changes instead of the working tree."}
            },
            "additionalProperties": false
        })
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let mut command = String::from("git diff");
        if optional_bool(&args, "staged", false) {
            command.push_str(" --staged");
        }
        if let Some(path) = optional_str(&args, "path") {
            // Validate the path stays inside the workspace before interpolating.
            ctx.resolve_read(&path)
                .await
                .map_err(|reason| invalid(self.name(), reason))?;
            command.push_str(&format!(" -- {}", shell_quote(&path)));
        }

        let output = run_command(ctx, self.name(), &command, &ctx.workspace, ctx.timeout).await?;
        Ok(if output.content.contains("(no output)") {
            ToolOutput::text("No changes.").with_kind(OutputKind::Diff)
        } else {
            output
        })
    }
}

#[derive(Debug)]
struct GitLog;

#[async_trait]
impl Tool for GitLog {
    fn name(&self) -> &'static str {
        "git_log"
    }

    fn description(&self) -> &'static str {
        "Show recent commit history as one line per commit."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "limit": {"type": "integer", "minimum": 1, "description": "Number of commits (default 20)."},
                "path": {"type": "string", "description": "Limit history to a path."}
            },
            "additionalProperties": false
        })
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let limit = optional_usize(&args, "limit").unwrap_or(20).min(500);
        let mut command = format!("git log --oneline -n {limit}");
        if let Some(path) = optional_str(&args, "path") {
            ctx.resolve_read(&path)
                .await
                .map_err(|reason| invalid(self.name(), reason))?;
            command.push_str(&format!(" -- {}", shell_quote(&path)));
        }

        run_command(ctx, self.name(), &command, &ctx.workspace, ctx.timeout).await
    }
}

#[derive(Debug)]
struct GitCommit;

#[async_trait]
impl Tool for GitCommit {
    fn name(&self) -> &'static str {
        "git_commit"
    }

    fn description(&self) -> &'static str {
        "Stage files and create a commit. Requires approval under the `git_write` policy. \
         Pass `files` to stage specific paths; omit it to commit what is already staged."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "message": {"type": "string", "description": "Commit message."},
                "files": {"type": "array", "items": {"type": "string"}, "description": "Paths to stage before committing."}
            },
            "required": ["message"],
            "additionalProperties": false
        })
    }

    fn mutates(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let message = required_str(&args, self.name(), "message")?;
        let files = crate::tools::optional_str_vec(&args, "files");

        if files.is_empty() {
            ctx.permissions
                .check_git_write(&format!("git commit -m {message:?}"))
                .await
                .map_err(ToolError::Denied)?;
        } else {
            for file in &files {
                ctx.resolve_write(file)
                    .await
                    .map_err(|reason| invalid(self.name(), reason))?;
            }
            ctx.permissions
                .check_git_write(&format!("git add {} && git commit", files.join(" ")))
                .await
                .map_err(ToolError::Denied)?;
        }

        let mut command = String::new();
        if !files.is_empty() {
            let quoted: Vec<String> = files.iter().map(|file| shell_quote(file)).collect();
            command.push_str(&format!("git add -- {} && ", quoted.join(" ")));
        }
        command.push_str(&format!("git commit -m {}", shell_quote(&message)));

        run_command(ctx, self.name(), &command, &ctx.workspace, ctx.timeout).await
    }
}

/// POSIX-safe single-quote escaping for interpolation into `sh -c`.
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Extract the destination file paths from a unified diff.
///
/// Used to permission-check every file a patch would touch *before* `git apply`
/// runs, so a crafted patch cannot write outside the workspace.
pub fn patch_target_paths(patch: &str) -> Vec<String> {
    let mut targets = Vec::new();
    for line in patch.lines() {
        let Some(rest) = line.strip_prefix("+++ ") else {
            continue;
        };
        let path = rest.trim();
        if path.is_empty() || path == "/dev/null" {
            continue;
        }
        // Strip the `b/` prefix produced by `git diff`.
        let path = path.strip_prefix("b/").unwrap_or(path);
        // Strip trailing timestamps/tabs git may append.
        let path = path.split('\t').next().unwrap_or(path);
        if !targets.iter().any(|existing: &String| existing == path) {
            targets.push(path.to_string());
        }
    }
    targets
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{ApprovalMode, Config},
        llm::ToolCall,
        security::{AuditLog, AutoApprover, PermissionEngine},
        tools::registry::ToolRegistry,
    };
    use tokio_util::sync::CancellationToken;

    fn context(mode: ApprovalMode) -> (ToolContext, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().canonicalize().expect("canonical");
        let engine = Arc::new(PermissionEngine::new(
            Config::default().permissions,
            mode,
            Arc::new(AutoApprover),
            Arc::new(AuditLog::in_memory()),
            workspace.clone(),
        ));
        (
            ToolContext::new(
                workspace,
                engine,
                Config::default().tools,
                CancellationToken::new(),
            ),
            dir,
        )
    }

    async fn run(ctx: &ToolContext, tool: Arc<dyn Tool>, args: Value) -> ToolOutput {
        let mut registry = ToolRegistry::new();
        registry.register(tool.clone());
        let call = ToolCall {
            id: "c1".into(),
            name: tool.name().into(),
            arguments: args,
            raw_arguments: None,
        };
        registry
            .dispatch(ctx, &call)
            .await
            .expect("dispatch")
            .output
    }

    #[tokio::test]
    async fn runs_allowlisted_commands() {
        let (ctx, _dir) = context(ApprovalMode::OnRequest);
        let output = run(&ctx, Arc::new(Shell), json!({"command": "echo hello"})).await;
        assert!(!output.is_error);
        assert!(output.content.contains("hello"));
        assert_eq!(output.exit_code, Some(0));
    }

    #[tokio::test]
    async fn reports_nonzero_exit_as_error() {
        let (ctx, _dir) = context(ApprovalMode::OnRequest);
        let output = run(&ctx, Arc::new(Shell), json!({"command": "exit 3"})).await;
        assert!(output.is_error);
        assert_eq!(output.exit_code, Some(3));
    }

    #[tokio::test]
    async fn deny_list_blocks_destructive_commands() {
        let (ctx, _dir) = context(ApprovalMode::Auto);
        let output = run(&ctx, Arc::new(Shell), json!({"command": "rm -rf /"})).await;
        assert!(output.is_error);
        assert!(output.content.contains("denied") || output.content.contains("policy"));
    }

    #[tokio::test]
    async fn captures_stderr() {
        let (ctx, _dir) = context(ApprovalMode::OnRequest);
        let output = run(
            &ctx,
            Arc::new(Shell),
            json!({"command": "echo err >&2 && exit 1"}),
        )
        .await;
        assert!(output.content.contains("err"));
    }

    #[tokio::test]
    async fn timeout_kills_long_commands() {
        let (ctx, _dir) = context(ApprovalMode::Auto);
        let output = run(
            &ctx,
            Arc::new(Shell),
            json!({"command": "sleep 30", "timeout_secs": 1}),
        )
        .await;
        assert!(output.is_error);
        assert!(output.content.contains("timed out"));
    }

    #[tokio::test]
    async fn cancellation_stops_commands() {
        let (ctx, _dir) = context(ApprovalMode::Auto);
        let cancel = ctx.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel.cancel();
        });
        let output = run(&ctx, Arc::new(Shell), json!({"command": "sleep 30"})).await;
        assert!(output.is_error);
        assert!(output.content.contains("cancelled"));
    }

    #[tokio::test]
    async fn cwd_is_validated() {
        let (ctx, _dir) = context(ApprovalMode::Auto);
        let output = run(
            &ctx,
            Arc::new(Shell),
            json!({"command": "pwd", "cwd": "../../"}),
        )
        .await;
        assert!(output.is_error);
    }

    #[tokio::test]
    async fn git_tools_work_in_a_repository() {
        let (ctx, dir) = context(ApprovalMode::Auto);
        let init = run(&ctx, Arc::new(Shell), json!({"command": "git init -q"})).await;
        assert!(!init.is_error, "git init failed: {}", init.content);

        std::fs::write(dir.path().join("a.txt"), "hello").expect("write");

        let status = run(&ctx, Arc::new(GitStatus), json!({})).await;
        assert!(
            status.content.contains("a.txt"),
            "status: {}",
            status.content
        );

        let commit = run(
            &ctx,
            Arc::new(GitCommit),
            json!({"message": "test commit", "files": ["a.txt"]}),
        )
        .await;
        assert!(!commit.is_error, "commit failed: {}", commit.content);

        let log = run(&ctx, Arc::new(GitLog), json!({"limit": 5})).await;
        assert!(log.content.contains("test commit"), "log: {}", log.content);
    }

    #[test]
    fn shell_quoting_is_safe() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote("a; rm -rf /"), "'a; rm -rf /'");
    }
}
