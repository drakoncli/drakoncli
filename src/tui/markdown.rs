//! Streaming Markdown renderer with lightweight syntax highlighting.
//!
//! Converts Markdown (including partial/in-flight streaming text with unclosed
//! code fences) into styled `ratatui::text::Line`s using `pulldown-cmark`.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

use super::theme;

/// Render Markdown text into styled terminal lines.
pub fn render_markdown(input: &str) -> Vec<Line<'static>> {
    if input.is_empty() {
        return Vec::new();
    }

    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TABLES);

    let parser = Parser::new_ext(input, options);
    let mut renderer = Renderer::default();
    for event in parser {
        renderer.push(event);
    }
    renderer.finish()
}

#[derive(Default)]
struct Renderer {
    lines: Vec<Line<'static>>,
    current: Vec<Span<'static>>,
    style_stack: Vec<Style>,
    in_code_block: bool,
    code_lang: String,
    code_buffer: String,
    list_depth: usize,
    ordered_index: Vec<Option<u64>>,
    blockquote: bool,
}

impl Renderer {
    fn active_style(&self) -> Style {
        let mut style = Style::default().fg(theme::TEXT);
        for s in &self.style_stack {
            style = style.patch(*s);
        }
        style
    }

    fn flush_line(&mut self) {
        let mut spans = std::mem::take(&mut self.current);
        if self.blockquote && !spans.is_empty() {
            spans.insert(0, Span::styled("│ ", Style::default().fg(theme::ACCENT)));
        }
        self.lines.push(Line::from(spans));
    }

    fn push_blank_if_needed(&mut self) {
        if !self.current.is_empty() {
            self.flush_line();
        }
        if self.lines.last().is_some_and(|l| !l.spans.is_empty()) {
            self.lines.push(Line::default());
        }
    }

    fn push(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start_tag(tag),
            Event::End(tag) => self.end_tag(tag),
            Event::Text(text) => {
                if self.in_code_block {
                    self.code_buffer.push_str(&text);
                } else {
                    self.push_text(&text);
                }
            }
            Event::Code(code) => {
                let style = Style::default()
                    .bg(theme::SURFACE)
                    .fg(theme::ACCENT)
                    .add_modifier(Modifier::BOLD);
                self.current.push(Span::styled(format!("`{code}`"), style));
            }
            Event::SoftBreak => {
                if self.in_code_block {
                    self.code_buffer.push('\n');
                } else {
                    self.current.push(Span::raw(" "));
                }
            }
            Event::HardBreak => {
                if self.in_code_block {
                    self.code_buffer.push('\n');
                } else {
                    self.flush_line();
                }
            }
            Event::Rule => {
                self.push_blank_if_needed();
                self.lines.push(Line::from(Span::styled(
                    "────────────────────────────────────────",
                    Style::default().fg(theme::DIM),
                )));
                self.lines.push(Line::default());
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                self.push_text(&html);
            }
            Event::TaskListMarker(checked) => {
                let marker = if checked { "[x] " } else { "[ ] " };
                self.current
                    .push(Span::styled(marker, Style::default().fg(theme::ACCENT)));
            }
            _ => {}
        }
    }

    fn start_tag(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {}
            Tag::Heading { level, .. } => {
                self.push_blank_if_needed();
                let color = match level {
                    HeadingLevel::H1 | HeadingLevel::H2 => theme::ACCENT,
                    _ => theme::CYAN,
                };
                self.style_stack
                    .push(Style::default().fg(color).add_modifier(Modifier::BOLD));
            }
            Tag::BlockQuote(_) => {
                self.push_blank_if_needed();
                self.blockquote = true;
                self.style_stack.push(
                    Style::default()
                        .fg(theme::MUTED)
                        .add_modifier(Modifier::ITALIC),
                );
            }
            Tag::CodeBlock(kind) => {
                self.push_blank_if_needed();
                self.in_code_block = true;
                self.code_buffer.clear();
                self.code_lang = match kind {
                    CodeBlockKind::Fenced(lang) => {
                        lang.split_whitespace().next().unwrap_or("").to_string()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
            }
            Tag::List(start) => {
                if self.list_depth == 0 {
                    self.push_blank_if_needed();
                } else if !self.current.is_empty() {
                    self.flush_line();
                }
                self.list_depth += 1;
                self.ordered_index.push(start);
            }
            Tag::Item => {
                if !self.current.is_empty() {
                    self.flush_line();
                }
                let indent = "  ".repeat(self.list_depth.saturating_sub(1));
                let bullet = match self.ordered_index.last_mut() {
                    Some(Some(idx)) => {
                        let out = format!("{indent}{idx}. ");
                        *idx += 1;
                        out
                    }
                    _ => format!("{indent}• "),
                };
                self.current
                    .push(Span::styled(bullet, Style::default().fg(theme::ACCENT)));
            }
            Tag::Emphasis => {
                self.style_stack
                    .push(Style::default().add_modifier(Modifier::ITALIC));
            }
            Tag::Strong => {
                self.style_stack
                    .push(Style::default().add_modifier(Modifier::BOLD));
            }
            Tag::Strikethrough => {
                self.style_stack
                    .push(Style::default().add_modifier(Modifier::CROSSED_OUT));
            }
            Tag::Link { .. } => {
                self.style_stack.push(
                    Style::default()
                        .fg(theme::CYAN)
                        .add_modifier(Modifier::UNDERLINED),
                );
            }
            _ => {}
        }
    }

    fn end_tag(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush_line();
                self.lines.push(Line::default());
            }
            TagEnd::Heading(_) => {
                self.style_stack.pop();
                self.flush_line();
                self.lines.push(Line::default());
            }
            TagEnd::BlockQuote(_) => {
                self.style_stack.pop();
                if !self.current.is_empty() {
                    self.flush_line();
                }
                self.blockquote = false;
                self.lines.push(Line::default());
            }
            TagEnd::CodeBlock => {
                self.flush_code_block();
                self.in_code_block = false;
                self.code_lang.clear();
                self.code_buffer.clear();
                self.lines.push(Line::default());
            }
            TagEnd::List(_) => {
                self.list_depth = self.list_depth.saturating_sub(1);
                self.ordered_index.pop();
                if self.list_depth == 0 {
                    self.lines.push(Line::default());
                }
            }
            TagEnd::Item => {
                if !self.current.is_empty() {
                    self.flush_line();
                }
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link => {
                self.style_stack.pop();
            }
            _ => {}
        }
    }

    fn push_text(&mut self, text: &str) {
        let style = self.active_style();
        for (idx, part) in text.split('\n').enumerate() {
            if idx > 0 {
                self.flush_line();
            }
            if !part.is_empty() {
                self.current.push(Span::styled(part.to_string(), style));
            }
        }
    }

    fn flush_code_block(&mut self) {
        let label = if self.code_lang.is_empty() {
            "code".to_string()
        } else {
            self.code_lang.clone()
        };
        self.lines.push(Line::from(vec![
            Span::styled("┌─ ", Style::default().fg(theme::DIM)),
            Span::styled(
                label,
                Style::default()
                    .fg(theme::ACCENT)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));

        let body = self.code_buffer.trim_end_matches('\n');
        for raw_line in body.lines() {
            let mut spans = vec![Span::styled("│ ", Style::default().fg(theme::DIM))];
            spans.extend(highlight_code_line(raw_line, &self.code_lang));
            self.lines.push(Line::from(spans));
        }

        self.lines.push(Line::from(Span::styled(
            "└─",
            Style::default().fg(theme::DIM),
        )));
    }

    fn finish(mut self) -> Vec<Line<'static>> {
        if self.in_code_block {
            self.flush_code_block();
        } else if !self.current.is_empty() {
            self.flush_line();
        }
        while self.lines.last().is_some_and(|l| l.spans.is_empty()) {
            self.lines.pop();
        }
        self.lines
    }
}

/// Lightweight token-based syntax highlighting for fenced code blocks.
pub fn highlight_code_line(line: &str, lang: &str) -> Vec<Span<'static>> {
    let trimmed = line.trim_start();
    let comment_prefix = match lang.to_ascii_lowercase().as_str() {
        "python" | "py" | "bash" | "sh" | "zsh" | "toml" | "yaml" | "yml" => Some("#"),
        "sql" => Some("--"),
        _ => Some("//"),
    };

    if let Some(prefix) = comment_prefix
        && trimmed.starts_with(prefix)
    {
        return vec![Span::styled(
            line.to_string(),
            Style::default()
                .fg(theme::SYN_COMMENT)
                .add_modifier(Modifier::ITALIC),
        )];
    }

    let mut spans = Vec::new();
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];

        // String literal
        if ch == '"' || ch == '\'' {
            let quote = ch;
            let start = i;
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 2;
                    continue;
                }
                if chars[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            let text: String = chars[start..i].iter().collect();
            spans.push(Span::styled(text, Style::default().fg(theme::SYN_STRING)));
            continue;
        }

        // Inline trailing comment
        if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            let text: String = chars[i..].iter().collect();
            spans.push(Span::styled(
                text,
                Style::default()
                    .fg(theme::SYN_COMMENT)
                    .add_modifier(Modifier::ITALIC),
            ));
            break;
        }

        // Numbers
        if ch.is_ascii_digit() {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '.')
            {
                i += 1;
            }
            let text: String = chars[start..i].iter().collect();
            spans.push(Span::styled(text, Style::default().fg(theme::SYN_NUMBER)));
            continue;
        }

        // Identifiers / keywords / types
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            let style = if is_keyword(&word) {
                Style::default()
                    .fg(theme::SYN_KEYWORD)
                    .add_modifier(Modifier::BOLD)
            } else if word.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                Style::default().fg(theme::SYN_TYPE)
            } else {
                Style::default().fg(theme::TEXT)
            };
            spans.push(Span::styled(word, style));
            continue;
        }

        // Punctuation / whitespace
        let start = i;
        while i < chars.len()
            && !chars[i].is_ascii_alphanumeric()
            && chars[i] != '_'
            && chars[i] != '"'
            && chars[i] != '\''
            && !(chars[i] == '/' && i + 1 < chars.len() && chars[i + 1] == '/')
        {
            i += 1;
        }
        let text: String = chars[start..i].iter().collect();
        spans.push(Span::styled(text, Style::default().fg(theme::MUTED)));
    }

    spans
}

fn is_keyword(word: &str) -> bool {
    matches!(
        word,
        "fn" | "let"
            | "mut"
            | "const"
            | "pub"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "for"
            | "while"
            | "loop"
            | "if"
            | "else"
            | "match"
            | "return"
            | "async"
            | "await"
            | "use"
            | "mod"
            | "crate"
            | "self"
            | "Self"
            | "true"
            | "false"
            | "def"
            | "class"
            | "import"
            | "from"
            | "function"
            | "export"
            | "type"
            | "where"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_headings_lists_and_code_blocks() {
        let md = "# Title\n\n- item one\n- `inline`\n\n```rust\nlet x = 42;\n```\n";
        let lines = render_markdown(md);
        let text: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Title"));
        assert!(text.contains("• item one"));
        assert!(text.contains("┌─ rust"));
        assert!(text.contains("let x = 42;"));
    }

    #[test]
    fn renders_unclosed_streaming_code_fence() {
        let md = "Working:\n\n```rust\nfn main() {";
        let lines = render_markdown(md);
        let text: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("┌─ rust"));
        assert!(text.contains("fn main() {"));
    }
}
