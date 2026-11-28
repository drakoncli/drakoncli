//! Search tools: glob (filename matching) and grep (content matching).
//!
//! Both respect `.gitignore` by default and are bounded by the configured
//! output budget, so a search can never dump an entire repository into the
//! context window.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::{
    error::ToolError,
    tools::{
        Tool,
        context::ToolContext,
        invalid, optional_bool, optional_str, optional_usize,
        output::{OutputKind, ToolOutput},
        truncate_output,
    },
};

pub fn tools() -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(Glob), Arc::new(Grep)]
}

// ---------------------------------------------------------------------------
// glob
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct Glob;

#[async_trait]
impl Tool for Glob {
    fn name(&self) -> &'static str {
        "glob"
    }

    fn description(&self) -> &'static str {
        "Find files by glob pattern (e.g. \"**/*.rs\", \"src/**\"). Supports *, ** and ?. \
         Respects .gitignore. Returns matching paths relative to the workspace."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Glob pattern relative to the workspace."},
                "path": {"type": "string", "description": "Directory to search (default: workspace root)."},
                "limit": {"type": "integer", "minimum": 1, "description": "Maximum matches (default 200)."}
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let pattern = crate::tools::required_str(&args, self.name(), "pattern")?;
        let base = optional_str(&args, "path").unwrap_or_else(|| ".".into());
        let limit = optional_usize(&args, "limit").unwrap_or(200);

        let resolved = ctx
            .resolve_read(&base)
            .await
            .map_err(|reason| invalid(self.name(), reason))?;

        if !resolved.exists {
            return Err(ToolError::NotFound(resolved.absolute));
        }

        let matcher = match globset::Glob::new(&pattern) {
            Ok(glob) => glob.compile_matcher(),
            Err(error) => return Err(invalid(self.name(), format!("invalid glob: {error}"))),
        };

        let walker = ignore::WalkBuilder::new(&resolved.absolute)
            .hidden(false)
            .git_ignore(ctx.limits.respect_gitignore)
            .git_global(ctx.limits.respect_gitignore)
            .build();

        let mut matches = Vec::new();
        for entry in walker {
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let relative = entry
                .path()
                .strip_prefix(&resolved.absolute)
                .unwrap_or(entry.path());
            if matcher.is_match(relative) {
                matches.push(relative.display().to_string());
                if matches.len() >= limit {
                    break;
                }
            }
        }

        if matches.is_empty() {
            return Ok(ToolOutput::text(format!("No files matched `{pattern}`"))
                .with_kind(OutputKind::FileList));
        }

        let mut body = format!(
            "{} match{} for `{pattern}`:\n",
            matches.len(),
            if matches.len() == 1 { "" } else { "es" }
        );
        body.push_str(&matches.join("\n"));
        if matches.len() >= limit {
            body.push_str(&format!("\n… truncated at {limit} matches"));
        }
        Ok(
            ToolOutput::text(truncate_output(&body, ctx.limits.max_output_bytes))
                .with_kind(OutputKind::FileList),
        )
    }
}

// ---------------------------------------------------------------------------
// grep
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct Grep;

#[async_trait]
impl Tool for Grep {
    fn name(&self) -> &'static str {
        "grep"
    }

    fn description(&self) -> &'static str {
        "Search file contents for a literal string or regular expression. Returns file, line \
         number and matching line. Respects .gitignore. Use include to filter by glob."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Literal text or regex to search for."},
                "path": {"type": "string", "description": "Directory to search (default: workspace root)."},
                "include": {"type": "string", "description": "Only search files matching this glob (e.g. \"*.rs\")."},
                "regex": {"type": "boolean", "description": "Treat pattern as a regular expression (default false)."},
                "case_sensitive": {"type": "boolean", "description": "Case-sensitive matching (default true)."},
                "limit": {"type": "integer", "minimum": 1, "description": "Maximum matches (default 100)."}
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let pattern = crate::tools::required_str(&args, self.name(), "pattern")?;
        let base = optional_str(&args, "path").unwrap_or_else(|| ".".into());
        let include = optional_str(&args, "include");
        let is_regex = optional_bool(&args, "regex", false);
        let case_sensitive = optional_bool(&args, "case_sensitive", true);
        let limit = optional_usize(&args, "limit").unwrap_or(100);

        let resolved = ctx
            .resolve_read(&base)
            .await
            .map_err(|reason| invalid(self.name(), reason))?;

        if !resolved.exists {
            return Err(ToolError::NotFound(resolved.absolute));
        }

        let matcher = build_matcher(&pattern, is_regex, case_sensitive)
            .map_err(|message| invalid(self.name(), message))?;
        let include_matcher = include
            .as_deref()
            .map(|glob| {
                globset::Glob::new(glob)
                    .map(|glob| glob.compile_matcher())
                    .map_err(|error| invalid(self.name(), format!("invalid include glob: {error}")))
            })
            .transpose()?;

        let walker = ignore::WalkBuilder::new(&resolved.absolute)
            .hidden(false)
            .git_ignore(ctx.limits.respect_gitignore)
            .git_global(ctx.limits.respect_gitignore)
            .build();

        let mut results: Vec<String> = Vec::new();
        let mut total_matches = 0usize;
        let mut truncated = false;

        'walk: for entry in walker {
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let relative = entry
                .path()
                .strip_prefix(&resolved.absolute)
                .unwrap_or(entry.path());
            if let Some(matcher) = &include_matcher {
                if !matcher.is_match(relative) {
                    continue;
                }
            }

            let Ok(contents) = std::fs::read_to_string(entry.path()) else {
                continue;
            };

            for (index, line) in contents.lines().enumerate() {
                if matcher.is_match(line) {
                    total_matches += 1;
                    if results.len() < limit {
                        results.push(format!("{}:{}: {}", relative.display(), index + 1, line));
                    } else {
                        truncated = true;
                        break 'walk;
                    }
                }
            }
        }

        if total_matches == 0 {
            return Ok(ToolOutput::text(format!("No matches for `{pattern}`"))
                .with_kind(OutputKind::Search));
        }

        let mut body = format!(
            "{total_matches} match{} for `{pattern}`:\n",
            if total_matches == 1 { "" } else { "es" }
        );
        body.push_str(&results.join("\n"));
        if truncated {
            body.push_str(&format!("\n… truncated at {limit} matches"));
        }
        Ok(
            ToolOutput::text(truncate_output(&body, ctx.limits.max_output_bytes))
                .with_kind(OutputKind::Search),
        )
    }
}

/// A line matcher that is either a literal substring or a compiled regex.
enum LineMatcher {
    Literal(String),
    Regex(regex::Regex),
}

impl LineMatcher {
    fn is_match(&self, line: &str) -> bool {
        match self {
            LineMatcher::Literal(needle) => line.contains(needle),
            LineMatcher::Regex(regex) => regex.is_match(line),
        }
    }
}

fn build_matcher(
    pattern: &str,
    is_regex: bool,
    case_sensitive: bool,
) -> Result<LineMatcher, String> {
    if is_regex {
        let mut builder = regex::RegexBuilder::new(pattern);
        builder.case_insensitive(!case_sensitive);
        builder
            .build()
            .map(LineMatcher::Regex)
            .map_err(|error| format!("invalid regex: {error}"))
    } else if case_sensitive {
        Ok(LineMatcher::Literal(pattern.to_string()))
    } else {
        Ok(LineMatcher::Literal(pattern.to_lowercase()))
    }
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
    async fn glob_finds_matching_files() {
        let (ctx, dir) = context();
        std::fs::create_dir_all(dir.path().join("src")).expect("mkdir");
        std::fs::write(dir.path().join("src/main.rs"), "").expect("write");
        std::fs::write(dir.path().join("src/lib.rs"), "").expect("write");
        std::fs::write(dir.path().join("README.md"), "").expect("write");

        let output = run(&ctx, Arc::new(Glob), json!({"pattern": "src/*.rs"})).await;
        assert!(output.content.contains("src/main.rs"));
        assert!(output.content.contains("src/lib.rs"));
        assert!(!output.content.contains("README.md"));
    }

    #[tokio::test]
    async fn glob_reports_no_matches() {
        let (ctx, _dir) = context();
        let output = run(&ctx, Arc::new(Glob), json!({"pattern": "*.nope"})).await;
        assert!(output.content.contains("No files matched"));
    }

    #[tokio::test]
    async fn grep_finds_literal_matches() {
        let (ctx, dir) = context();
        std::fs::write(dir.path().join("a.rs"), "fn main() {}\n// TODO: fix\n").expect("write");

        let output = run(&ctx, Arc::new(Grep), json!({"pattern": "TODO"})).await;
        assert!(output.content.contains("a.rs:2:"));
        assert!(output.content.contains("TODO"));
    }

    #[tokio::test]
    async fn grep_supports_regex() {
        let (ctx, dir) = context();
        std::fs::write(dir.path().join("a.rs"), "let x = 42;\nlet y = 7;\n").expect("write");

        let output = run(
            &ctx,
            Arc::new(Grep),
            json!({"pattern": "let \\w+ = \\d+", "regex": true}),
        )
        .await;
        assert!(output.content.contains("a.rs:1:"));
        assert!(output.content.contains("a.rs:2:"));
    }

    #[tokio::test]
    async fn grep_respects_include_filter() {
        let (ctx, dir) = context();
        std::fs::write(dir.path().join("a.rs"), "needle").expect("write");
        std::fs::write(dir.path().join("b.txt"), "needle").expect("write");

        let output = run(
            &ctx,
            Arc::new(Grep),
            json!({"pattern": "needle", "include": "*.rs"}),
        )
        .await;
        assert!(output.content.contains("a.rs"));
        assert!(!output.content.contains("b.txt"));
    }

    #[test]
    fn literal_matcher_is_case_sensitive_by_default() {
        let matcher = build_matcher("Foo", false, true).expect("matcher");
        assert!(matcher.is_match("Foo bar"));
        assert!(!matcher.is_match("foo bar"));
    }
}
