//! Structured tool results.
//!
//! Tools return human-readable text for the model *and* optional structured
//! metadata the UI uses to render diffs, file references and status. Keeping
//! both in one type avoids a second round of parsing in the TUI.

use serde::{Deserialize, Serialize};

/// A single line replacement, used to render diffs in the TUI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FileEdit {
    pub path: String,
    pub before: String,
    pub after: String,
}

/// Rendering hint for the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OutputKind {
    #[default]
    Text,
    Diff,
    Command,
    Search,
    FileList,
}

/// The result of running a tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolOutput {
    /// Text handed back to the model.
    pub content: String,
    /// How the UI should render `content`.
    #[serde(default)]
    pub kind: OutputKind,
    /// Optional diff for display only; the model sees `content`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edits: Vec<FileEdit>,
    /// Files the tool touched, for change tracking.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub touched_files: Vec<String>,
    /// Whether the result is an error report the model should react to.
    #[serde(default)]
    pub is_error: bool,
    /// Exit status for command-like tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

impl ToolOutput {
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            kind: OutputKind::Text,
            edits: Vec::new(),
            touched_files: Vec::new(),
            is_error: false,
            exit_code: None,
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            kind: OutputKind::Text,
            edits: Vec::new(),
            touched_files: Vec::new(),
            is_error: true,
            exit_code: None,
        }
    }

    pub fn with_kind(mut self, kind: OutputKind) -> Self {
        self.kind = kind;
        self
    }

    pub fn with_edits(mut self, edits: Vec<FileEdit>) -> Self {
        self.kind = OutputKind::Diff;
        self.edits = edits;
        self
    }

    pub fn touching(mut self, path: impl Into<String>) -> Self {
        self.touched_files.push(path.into());
        self
    }

    pub fn with_exit_code(mut self, code: Option<i32>) -> Self {
        self.exit_code = code;
        self
    }
}

/// A compact diff preview, computed by the UI from two text snapshots.
pub struct DiffPreview {
    pub before: String,
    pub after: String,
}

impl DiffPreview {
    pub fn new(before: impl Into<String>, after: impl Into<String>) -> Self {
        Self {
            before: before.into(),
            after: after.into(),
        }
    }

    /// Unified-diff-like summary with `+`/`-` lines and a small context window.
    ///
    /// This is intentionally simple: it is for terminal display, not for patch
    /// application. The model receives the exact new content separately.
    pub fn render(&self, context: usize) -> String {
        let diff = similar::TextDiff::from_lines(&self.before, &self.after);
        let mut out = String::new();
        for change in diff.iter_all_changes() {
            let sign = match change.tag() {
                similar::ChangeTag::Delete => "-",
                similar::ChangeTag::Insert => "+",
                similar::ChangeTag::Equal => " ",
            };
            if change.tag() == similar::ChangeTag::Equal && context == 0 {
                continue;
            }
            out.push_str(sign);
            out.push_str(change.value());
            if !change.value().ends_with('\n') {
                out.push('\n');
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_output_is_not_an_error() {
        let output = ToolOutput::text("ok");
        assert!(!output.is_error);
        assert_eq!(output.kind, OutputKind::Text);
    }

    #[test]
    fn edits_set_diff_kind() {
        let output = ToolOutput::text("done").with_edits(vec![FileEdit {
            path: "a.txt".into(),
            before: "x".into(),
            after: "y".into(),
        }]);
        assert_eq!(output.kind, OutputKind::Diff);
        assert_eq!(output.edits.len(), 1);
    }

    #[test]
    fn diff_render_marks_additions_and_removals() {
        let preview = DiffPreview::new("a\nb\n", "a\nc\n");
        let rendered = preview.render(1);
        assert!(rendered.contains("-b"));
        assert!(rendered.contains("+c"));
    }
}
