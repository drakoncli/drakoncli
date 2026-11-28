//! Filesystem tools: read, write, edit, list, create directory.
//!
//! All paths go through the permission engine, which enforces the workspace
//! boundary and the protected-file list. Writes inside the workspace follow the
//! configured `write` level; writes outside are refused unless explicitly
//! enabled *and* approved.

use std::{fs, path::Path, sync::Arc};

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::{
    error::ToolError,
    tools::{
        Tool,
        context::ToolContext,
        invalid, optional_bool, optional_str, optional_usize,
        output::{FileEdit, OutputKind, ToolOutput},
        required_str, truncate_output,
    },
};

pub fn tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(ReadFile),
        Arc::new(WriteFile),
        Arc::new(EditFile),
        Arc::new(ListDirectory),
        Arc::new(CreateDirectory),
        Arc::new(MovePath),
    ]
}

// ---------------------------------------------------------------------------
// read_file
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct ReadFile;

#[async_trait]
impl Tool for ReadFile {
    fn name(&self) -> &'static str {
        "read_file"
    }

    fn description(&self) -> &'static str {
        "Read a text file from the workspace. Returns numbered lines by default. \
         Use offset/limit to read large files in sections. Binary or oversized files are rejected."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Path relative to the workspace, or absolute inside it."},
                "offset": {"type": "integer", "minimum": 1, "description": "1-based first line to read."},
                "limit": {"type": "integer", "minimum": 1, "description": "Maximum lines to return."},
                "line_numbers": {"type": "boolean", "description": "Prefix lines with 1-based numbers (default true)."}
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let path = required_str(&args, self.name(), "path")?;
        let resolved = ctx
            .resolve_read(&path)
            .await
            .map_err(|reason| invalid(self.name(), reason))?;

        if !resolved.exists {
            return Err(ToolError::NotFound(resolved.absolute));
        }
        if resolved.is_dir {
            return Err(invalid(
                self.name(),
                format!(
                    "`{}` is a directory; use list_dir",
                    resolved.relative.display()
                ),
            ));
        }

        let metadata = fs::metadata(&resolved.absolute).map_err(|source| ToolError::Execution {
            tool: self.name().into(),
            message: source.to_string(),
        })?;
        if metadata.len() > ctx.limits.max_file_bytes {
            return Err(invalid(
                self.name(),
                format!(
                    "`{}` is {} bytes, above the {} byte limit",
                    resolved.relative.display(),
                    metadata.len(),
                    ctx.limits.max_file_bytes
                ),
            ));
        }

        let bytes = fs::read(&resolved.absolute).map_err(|source| ToolError::Execution {
            tool: self.name().into(),
            message: source.to_string(),
        })?;

        if !is_likely_text(&bytes) {
            return Err(invalid(
                self.name(),
                format!(
                    "`{}` does not look like text (binary content)",
                    resolved.relative.display()
                ),
            ));
        }

        let contents = String::from_utf8_lossy(&bytes).into_owned();
        let line_numbers = optional_bool(&args, "line_numbers", true);
        let offset = optional_usize(&args, "offset").unwrap_or(1).max(1);
        let limit = optional_usize(&args, "limit");

        let all_lines: Vec<&str> = contents.lines().collect();
        let total = all_lines.len();
        let start = offset - 1;
        if start > total {
            return Err(invalid(
                self.name(),
                format!("offset {offset} is past the end of the file ({total} lines)"),
            ));
        }

        let slice = match limit {
            Some(limit) => &all_lines[start..(start + limit).min(total)],
            None => &all_lines[start..],
        };

        let mut rendered = String::new();
        for (index, line) in slice.iter().enumerate() {
            let number = start + index + 1;
            if line_numbers {
                rendered.push_str(&format!("{number}: {line}\n"));
            } else {
                rendered.push_str(line);
                rendered.push('\n');
            }
        }

        let header = format!(
            "{} ({} lines total, showing {}-{})\n",
            resolved.relative.display(),
            total,
            offset,
            offset + slice.len().saturating_sub(1)
        );

        let body = truncate_output(&format!("{header}{rendered}"), ctx.limits.max_output_bytes);
        Ok(ToolOutput::text(body).with_kind(OutputKind::Text))
    }
}

/// Heuristic text detection: reject files with NUL bytes or a high ratio of
/// non-printable characters in the first 8 KiB.
pub fn is_likely_text(bytes: &[u8]) -> bool {
    let sample = &bytes[..bytes.len().min(8192)];
    if sample.iter().any(|byte| *byte == 0) {
        return false;
    }
    let control = sample
        .iter()
        .filter(|byte| {
            byte.is_ascii_control() && **byte != b'\n' && **byte != b'\r' && **byte != b'\t'
        })
        .count();
    let ratio = control as f64 / sample.len().max(1) as f64;
    ratio < 0.1
}

// ---------------------------------------------------------------------------
// write_file
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct WriteFile;

#[async_trait]
impl Tool for WriteFile {
    fn name(&self) -> &'static str {
        "write_file"
    }

    fn description(&self) -> &'static str {
        "Create a file or replace its entire contents. Parent directories are created automatically. \
         Returns a diff when overwriting an existing file."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "content": {"type": "string", "description": "Full file contents."}
            },
            "required": ["path", "content"],
            "additionalProperties": false
        })
    }

    fn mutates(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let path = required_str(&args, self.name(), "path")?;
        let content = required_str(&args, self.name(), "content")?;

        let resolved = ctx
            .resolve_write(&path)
            .await
            .map_err(|reason| ToolError::Denied(reason))?;

        let before = if resolved.exists {
            fs::read_to_string(&resolved.absolute).ok()
        } else {
            None
        };

        if let Some(parent) = resolved.absolute.parent() {
            fs::create_dir_all(parent).map_err(|source| ToolError::Execution {
                tool: self.name().into(),
                message: format!("could not create {}: {source}", parent.display()),
            })?;
        }

        fs::write(&resolved.absolute, &content).map_err(|source| ToolError::Execution {
            tool: self.name().into(),
            message: format!("could not write {}: {source}", resolved.absolute.display()),
        })?;

        let relative = resolved.relative.display().to_string();
        match before {
            Some(before) => {
                let output = ToolOutput::text(format!("Updated {relative}"))
                    .with_edits(vec![FileEdit {
                        path: relative.clone(),
                        before,
                        after: content,
                    }])
                    .touching(relative);
                Ok(output)
            }
            None => Ok(
                ToolOutput::text(format!("Created {relative} ({} bytes)", content.len()))
                    .touching(relative),
            ),
        }
    }
}

// ---------------------------------------------------------------------------
// edit_file
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct EditFile;

#[async_trait]
impl Tool for EditFile {
    fn name(&self) -> &'static str {
        "edit_file"
    }

    fn description(&self) -> &'static str {
        "Replace an exact text occurrence inside a file. `old_text` must match the file \
         content exactly (indentation included) and must be unique unless `replace_all` is true. \
         Returns a diff of the change."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "old_text": {"type": "string", "description": "Exact text to find."},
                "new_text": {"type": "string", "description": "Replacement text."},
                "replace_all": {"type": "boolean", "description": "Replace every occurrence (default false)."}
            },
            "required": ["path", "old_text", "new_text"],
            "additionalProperties": false
        })
    }

    fn mutates(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let path = required_str(&args, self.name(), "path")?;
        let old_text = required_str(&args, self.name(), "old_text")?;
        let new_text = required_str(&args, self.name(), "new_text")?;
        let replace_all = optional_bool(&args, "replace_all", false);

        if old_text == new_text {
            return Err(invalid(
                self.name(),
                "`old_text` and `new_text` are identical; nothing to change",
            ));
        }

        let resolved = ctx
            .resolve_write(&path)
            .await
            .map_err(|reason| ToolError::Denied(reason))?;

        if !resolved.exists {
            return Err(ToolError::NotFound(resolved.absolute));
        }

        let before =
            fs::read_to_string(&resolved.absolute).map_err(|source| ToolError::Execution {
                tool: self.name().into(),
                message: format!("could not read {}: {source}", resolved.absolute.display()),
            })?;

        let occurrences = before.matches(&old_text).count();
        if occurrences == 0 {
            return Err(invalid(
                self.name(),
                format!(
                    "`old_text` was not found in {}. Read the file first and copy the text exactly.",
                    resolved.relative.display()
                ),
            ));
        }
        if occurrences > 1 && !replace_all {
            return Err(invalid(
                self.name(),
                format!(
                    "`old_text` matches {occurrences} places in {}. Add surrounding context to make it \
                     unique, or set replace_all=true.",
                    resolved.relative.display()
                ),
            ));
        }

        let after = if replace_all {
            before.replace(&old_text, &new_text)
        } else {
            before.replacen(&old_text, &new_text, 1)
        };

        fs::write(&resolved.absolute, &after).map_err(|source| ToolError::Execution {
            tool: self.name().into(),
            message: format!("could not write {}: {source}", resolved.absolute.display()),
        })?;

        let relative = resolved.relative.display().to_string();
        let count = if replace_all { occurrences } else { 1 };
        Ok(ToolOutput::text(format!(
            "Applied {count} replacement{} in {relative}",
            if count == 1 { "" } else { "s" }
        ))
        .with_edits(vec![FileEdit {
            path: relative.clone(),
            before,
            after,
        }])
        .touching(relative))
    }
}

// ---------------------------------------------------------------------------
// list_dir
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct ListDirectory;

#[async_trait]
impl Tool for ListDirectory {
    fn name(&self) -> &'static str {
        "list_dir"
    }

    fn description(&self) -> &'static str {
        "List the contents of a directory. Set recursive=true for a full tree walk, \
         which respects .gitignore."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Directory path (default: workspace root)."},
                "recursive": {"type": "boolean", "description": "Walk the whole tree (default false)."},
                "limit": {"type": "integer", "minimum": 1, "description": "Maximum entries to return (default 500)."}
            },
            "additionalProperties": false
        })
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let path = optional_str(&args, "path").unwrap_or_else(|| ".".into());
        let recursive = optional_bool(&args, "recursive", false);
        let limit = optional_usize(&args, "limit").unwrap_or(500);

        let resolved = ctx
            .resolve_read(&path)
            .await
            .map_err(|reason| invalid(self.name(), reason))?;

        if !resolved.exists {
            return Err(ToolError::NotFound(resolved.absolute));
        }

        let mut lines = Vec::new();
        let mut truncated = false;

        if recursive {
            let walker = ignore::WalkBuilder::new(&resolved.absolute)
                .hidden(false)
                .git_ignore(ctx.limits.respect_gitignore)
                .git_global(ctx.limits.respect_gitignore)
                .build();

            for entry in walker {
                let Ok(entry) = entry else { continue };
                let relative = entry
                    .path()
                    .strip_prefix(&resolved.absolute)
                    .unwrap_or(entry.path());
                if relative.as_os_str().is_empty() {
                    continue;
                }
                if lines.len() >= limit {
                    truncated = true;
                    break;
                }
                let suffix = if entry.file_type().is_some_and(|t| t.is_dir()) {
                    "/"
                } else {
                    ""
                };
                lines.push(format!("{}{suffix}", relative.display()));
            }
        } else {
            let entries =
                fs::read_dir(&resolved.absolute).map_err(|source| ToolError::Execution {
                    tool: self.name().into(),
                    message: format!("could not read {}: {source}", resolved.absolute.display()),
                })?;

            let mut collected: Vec<(bool, String)> = Vec::new();
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                collected.push((is_dir, name));
            }
            collected.sort_by(|a, b| a.1.cmp(&b.1));

            for (is_dir, name) in collected {
                if lines.len() >= limit {
                    truncated = true;
                    break;
                }
                lines.push(if is_dir { format!("{name}/") } else { name });
            }
        }

        if lines.is_empty() {
            return Ok(
                ToolOutput::text(format!("{} is empty", resolved.relative.display()))
                    .with_kind(OutputKind::FileList),
            );
        }

        let mut body = format!("{}\n", resolved.relative.display());
        body.push_str(&lines.join("\n"));
        if truncated {
            body.push_str(&format!("\n… truncated at {limit} entries"));
        }
        Ok(
            ToolOutput::text(truncate_output(&body, ctx.limits.max_output_bytes))
                .with_kind(OutputKind::FileList),
        )
    }
}

// ---------------------------------------------------------------------------
// create_dir
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct CreateDirectory;

#[async_trait]
impl Tool for CreateDirectory {
    fn name(&self) -> &'static str {
        "create_dir"
    }

    fn description(&self) -> &'static str {
        "Create a directory (and any missing parents) inside the workspace."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"}
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }

    fn mutates(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let path = required_str(&args, self.name(), "path")?;
        // Permission-check the final directory path as a write.
        let resolved = ctx
            .resolve_write(&path)
            .await
            .map_err(|reason| ToolError::Denied(reason))?;

        if resolved.exists && resolved.is_dir {
            return Ok(ToolOutput::text(format!(
                "{} already exists",
                resolved.relative.display()
            )));
        }

        fs::create_dir_all(&resolved.absolute).map_err(|source| ToolError::Execution {
            tool: self.name().into(),
            message: format!("could not create {}: {source}", resolved.absolute.display()),
        })?;

        Ok(
            ToolOutput::text(format!("Created directory {}", resolved.relative.display()))
                .touching(resolved.relative.display().to_string()),
        )
    }
}

// ---------------------------------------------------------------------------
// move_path
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct MovePath;

#[async_trait]
impl Tool for MovePath {
    fn name(&self) -> &'static str {
        "move_path"
    }

    fn description(&self) -> &'static str {
        "Move or rename a file or directory inside the workspace. Both source and \
         destination must stay inside the workspace."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "from": {"type": "string"},
                "to": {"type": "string"}
            },
            "required": ["from", "to"],
            "additionalProperties": false
        })
    }

    fn mutates(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let from = required_str(&args, self.name(), "from")?;
        let to = required_str(&args, self.name(), "to")?;

        let source = ctx
            .resolve_write(&from)
            .await
            .map_err(|reason| ToolError::Denied(reason))?;
        let destination = ctx
            .resolve_write(&to)
            .await
            .map_err(|reason| ToolError::Denied(reason))?;

        if !source.exists {
            return Err(ToolError::NotFound(source.absolute));
        }
        if destination.exists {
            return Err(invalid(
                self.name(),
                format!("`{}` already exists", destination.relative.display()),
            ));
        }

        if let Some(parent) = destination.absolute.parent() {
            fs::create_dir_all(parent).map_err(|source| ToolError::Execution {
                tool: self.name().into(),
                message: format!("could not create {}: {source}", parent.display()),
            })?;
        }

        fs::rename(&source.absolute, &destination.absolute).map_err(|error| {
            ToolError::Execution {
                tool: self.name().into(),
                message: format!(
                    "could not move {} to {}: {error}",
                    source.absolute.display(),
                    destination.absolute.display()
                ),
            }
        })?;

        Ok(ToolOutput::text(format!(
            "Moved {} to {}",
            source.relative.display(),
            destination.relative.display()
        ))
        .touching(source.relative.display().to_string())
        .touching(destination.relative.display().to_string()))
    }
}

/// Whether a path is inside the workspace, without permission checks.
/// Used by other tools that accept arbitrary paths.
pub fn is_inside_workspace(workspace: &Path, candidate: &Path) -> bool {
    candidate.starts_with(workspace)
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

    fn context() -> (ToolContext, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().canonicalize().expect("canonical");
        let engine = Arc::new(PermissionEngine::new(
            Config::default().permissions,
            ApprovalMode::Auto,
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
        let registry = {
            let mut registry = ToolRegistry::new();
            registry.register(tool.clone());
            registry
        };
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
    async fn reads_numbered_lines() {
        let (ctx, dir) = context();
        fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").expect("write");

        let output = run(&ctx, Arc::new(ReadFile), json!({"path": "a.txt"})).await;
        assert!(!output.is_error);
        assert!(output.content.contains("1: one"));
        assert!(output.content.contains("3: three"));
    }

    #[tokio::test]
    async fn respects_offset_and_limit() {
        let (ctx, dir) = context();
        fs::write(dir.path().join("a.txt"), "1\n2\n3\n4\n5\n").expect("write");

        let output = run(
            &ctx,
            Arc::new(ReadFile),
            json!({"path": "a.txt", "offset": 2, "limit": 2}),
        )
        .await;
        assert!(output.content.contains("2: 2"));
        assert!(output.content.contains("3: 3"));
        assert!(!output.content.contains("4: 4"));
    }

    #[tokio::test]
    async fn rejects_binary_files() {
        let (ctx, dir) = context();
        fs::write(dir.path().join("bin.dat"), [0u8, 1, 2, 0, 255]).expect("write");

        let output = run(&ctx, Arc::new(ReadFile), json!({"path": "bin.dat"})).await;
        assert!(output.is_error);
        assert!(output.content.contains("binary"));
    }

    #[tokio::test]
    async fn rejects_paths_outside_workspace() {
        let (ctx, _dir) = context();
        let output = run(
            &ctx,
            Arc::new(ReadFile),
            json!({"path": "../../etc/passwd"}),
        )
        .await;
        assert!(output.is_error);
    }

    #[tokio::test]
    async fn writes_and_creates_parents() {
        let (ctx, dir) = context();
        let output = run(
            &ctx,
            Arc::new(WriteFile),
            json!({"path": "deep/nested/file.txt", "content": "hello"}),
        )
        .await;

        assert!(!output.is_error);
        assert_eq!(
            fs::read_to_string(dir.path().join("deep/nested/file.txt")).expect("read"),
            "hello"
        );
        assert!(output.content.contains("Created"));
    }

    #[tokio::test]
    async fn overwrite_produces_diff() {
        let (ctx, dir) = context();
        fs::write(dir.path().join("a.txt"), "old").expect("write");

        let output = run(
            &ctx,
            Arc::new(WriteFile),
            json!({"path": "a.txt", "content": "new"}),
        )
        .await;

        assert_eq!(output.kind, OutputKind::Diff);
        assert_eq!(output.edits.len(), 1);
        assert_eq!(output.edits[0].before, "old");
        assert_eq!(output.edits[0].after, "new");
    }

    #[tokio::test]
    async fn edit_requires_unique_match() {
        let (ctx, dir) = context();
        fs::write(dir.path().join("a.txt"), "dup\ndup\n").expect("write");

        let output = run(
            &ctx,
            Arc::new(EditFile),
            json!({"path": "a.txt", "old_text": "dup", "new_text": "one"}),
        )
        .await;
        assert!(output.is_error);
        assert!(output.content.contains("2 places"));

        let output = run(
            &ctx,
            Arc::new(EditFile),
            json!({"path": "a.txt", "old_text": "dup", "new_text": "one", "replace_all": true}),
        )
        .await;
        assert!(!output.is_error);
        assert_eq!(
            fs::read_to_string(dir.path().join("a.txt")).expect("read"),
            "one\none\n"
        );
    }

    #[tokio::test]
    async fn edit_reports_missing_text() {
        let (ctx, dir) = context();
        fs::write(dir.path().join("a.txt"), "content").expect("write");

        let output = run(
            &ctx,
            Arc::new(EditFile),
            json!({"path": "a.txt", "old_text": "absent", "new_text": "x"}),
        )
        .await;
        assert!(output.is_error);
        assert!(output.content.contains("not found"));
    }

    #[tokio::test]
    async fn list_dir_shows_entries() {
        let (ctx, dir) = context();
        fs::create_dir_all(dir.path().join("src")).expect("mkdir");
        fs::write(dir.path().join("README.md"), "hi").expect("write");

        let output = run(&ctx, Arc::new(ListDirectory), json!({"path": "."})).await;
        assert!(output.content.contains("README.md"));
        assert!(output.content.contains("src/"));
    }

    #[tokio::test]
    async fn recursive_walk_finds_nested_files() {
        let (ctx, dir) = context();
        fs::create_dir_all(dir.path().join("src/inner")).expect("mkdir");
        fs::write(dir.path().join("src/inner/deep.rs"), "fn main() {}").expect("write");

        let output = run(
            &ctx,
            Arc::new(ListDirectory),
            json!({"path": ".", "recursive": true}),
        )
        .await;
        assert!(output.content.contains("src/inner/deep.rs"));
    }

    #[tokio::test]
    async fn create_dir_is_idempotent() {
        let (ctx, dir) = context();
        fs::create_dir_all(dir.path().join("out")).expect("mkdir");

        let output = run(&ctx, Arc::new(CreateDirectory), json!({"path": "out"})).await;
        assert!(!output.is_error);
        assert!(output.content.contains("already exists"));
    }

    #[tokio::test]
    async fn move_path_renames_files() {
        let (ctx, dir) = context();
        fs::write(dir.path().join("a.txt"), "x").expect("write");

        let output = run(
            &ctx,
            Arc::new(MovePath),
            json!({"from": "a.txt", "to": "b.txt"}),
        )
        .await;
        assert!(!output.is_error);
        assert!(!dir.path().join("a.txt").exists());
        assert!(dir.path().join("b.txt").exists());
    }

    #[test]
    fn text_detection() {
        assert!(is_likely_text(b"hello world"));
        assert!(!is_likely_text(&[0u8, 1, 2]));
        assert!(is_likely_text(b"tab\there\nnewline"));
    }
}
