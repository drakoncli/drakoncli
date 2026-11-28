//! Network tools.
//!
//! Outgoing requests are a capability like any other: they can exfiltrate data
//! and trigger side effects on remote systems, so they go through
//! `permissions.network` before the request is made.
//!
//! Fetching is deliberately text-only: HTML is stripped to readable text and the
//! response is size-capped, so a fetch cannot flood the context window. Browser
//! automation lives in its own module.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::{
    error::ToolError,
    tools::{
        Tool,
        context::ToolContext,
        invalid, optional_usize,
        output::{OutputKind, ToolOutput},
        required_str, truncate_output,
    },
};

pub fn tools() -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(FetchUrl)]
}

#[derive(Debug)]
struct FetchUrl;

#[async_trait]
impl Tool for FetchUrl {
    fn name(&self) -> &'static str {
        "fetch_url"
    }

    fn description(&self) -> &'static str {
        "Fetch an HTTP(S) URL and return its body as text. HTML is converted to readable \
         text. Subject to the network permission policy. For interactive pages, use the \
         browser tools instead."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "Absolute http:// or https:// URL."},
                "max_bytes": {"type": "integer", "minimum": 1024, "description": "Response size cap (default 256 KiB)."}
            },
            "required": ["url"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let url = required_str(&args, self.name(), "url")?;

        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(invalid(
                self.name(),
                "only absolute http:// and https:// URLs are supported",
            ));
        }

        ctx.permissions
            .check_network(&url)
            .await
            .map_err(ToolError::Denied)?;

        let cap = optional_usize(&args, "max_bytes")
            .unwrap_or(ctx.limits.max_output_bytes)
            .min(ctx.limits.max_output_bytes);

        let client = reqwest::Client::builder()
            .timeout(ctx.timeout)
            .user_agent(concat!("drakon/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|source| ToolError::Execution {
                tool: self.name().into(),
                message: source.to_string(),
            })?;

        let response = client
            .get(&url)
            .send()
            .await
            .map_err(|source| ToolError::Execution {
                tool: self.name().into(),
                message: if source.is_timeout() {
                    format!("request timed out after {}s", ctx.timeout.as_secs())
                } else {
                    source.to_string()
                },
            })?;

        let status = response.status();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();

        let bytes = response
            .bytes()
            .await
            .map_err(|source| ToolError::Execution {
                tool: self.name().into(),
                message: source.to_string(),
            })?;

        let truncated = bytes.len() > cap;
        let body = String::from_utf8_lossy(&bytes[..bytes.len().min(cap)]).into_owned();

        let body = if content_type.contains("html") {
            html_to_text(&body)
        } else {
            body
        };

        let mut header = format!("{} {} ({content_type})", status.as_u16(), url);
        if truncated {
            header.push_str(&format!(" [truncated at {cap} bytes]"));
        }

        let output = format!("{header}\n\n{}", truncate_output(&body.trim(), cap));
        Ok(ToolOutput::text(output).with_kind(OutputKind::Text))
    }
}

/// Strip HTML to readable text: drop script/style, decode common entities and
/// collapse whitespace. Not a full parser; good enough for documentation pages.
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut chars = html.chars().peekable();
    let mut skip_until: Option<&str> = None;

    while let Some(character) = chars.next() {
        if character == '<' {
            let mut tag = String::new();
            for next in chars.by_ref() {
                if next == '>' {
                    break;
                }
                tag.push(next);
            }
            let lowered = tag.trim().to_ascii_lowercase();
            if skip_until.is_none()
                && (lowered.starts_with("script") || lowered.starts_with("style"))
            {
                skip_until = Some(if lowered.starts_with("script") {
                    "</script"
                } else {
                    "</style"
                });
            }
            if let Some(end) = skip_until {
                // Consume until the matching close tag.
                let mut window = String::new();
                while let Some(next) = chars.next() {
                    window.push(next);
                    if window.ends_with(end) {
                        break;
                    }
                    if window.len() > end.len() + 16 {
                        window.remove(0);
                    }
                }
                skip_until = None;
                continue;
            }
            // Block-level tags become newlines so text stays readable.
            if matches!(
                lowered.split_whitespace().next().unwrap_or(""),
                "p" | "div"
                    | "br"
                    | "li"
                    | "tr"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "/p"
                    | "/div"
                    | "/li"
                    | "/tr"
            ) {
                out.push('\n');
            }
            continue;
        }
        if character == '&' {
            let mut entity = String::new();
            let mut consumed = 0;
            while consumed < 10 {
                match chars.peek() {
                    Some(';') => {
                        chars.next();
                        break;
                    }
                    Some(next) => {
                        entity.push(*next);
                        chars.next();
                        consumed += 1;
                    }
                    None => break,
                }
            }
            let decoded = match entity.as_str() {
                "amp" => "&",
                "lt" => "<",
                "gt" => ">",
                "quot" => "\"",
                "apos" | "#39" => "'",
                "nbsp" => " ",
                other => {
                    if let Some(code) = other.strip_prefix('#') {
                        if let Ok(value) = code.parse::<u32>() {
                            if let Some(character) = char::from_u32(value) {
                                out.push(character);
                            }
                        }
                    }
                    ""
                }
            };
            out.push_str(decoded);
            continue;
        }
        out.push(character);
    }

    // Collapse runs of blank lines and trailing spaces.
    let mut cleaned = String::with_capacity(out.len());
    let mut blank_run = 0;
    for line in out.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run > 1 {
                continue;
            }
        } else {
            blank_run = 0;
        }
        cleaned.push_str(line);
        cleaned.push('\n');
    }
    cleaned.trim().to_string()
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

    #[test]
    fn strips_tags_and_scripts() {
        let html = "<html><head><style>body{}</style></head><body><h1>Title</h1>\
                    <p>Hello &amp; welcome</p><script>alert(1)</script></body></html>";
        let text = html_to_text(html);
        assert!(text.contains("Title"));
        assert!(text.contains("Hello & welcome"));
        assert!(!text.contains("alert"));
        assert!(!text.contains("body{}"));
    }

    #[test]
    fn collapses_blank_lines() {
        let text = html_to_text("<p>a</p><p></p><p></p><p>b</p>");
        assert!(!text.contains("\n\n\n"));
    }

    #[tokio::test]
    async fn rejects_non_http_schemes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().canonicalize().expect("canonical");
        let engine = Arc::new(PermissionEngine::new(
            Config::default().permissions,
            ApprovalMode::Auto,
            Arc::new(AutoApprover),
            Arc::new(AuditLog::in_memory()),
            workspace.clone(),
        ));
        let ctx = ToolContext::new(
            workspace,
            engine,
            Config::default().tools,
            CancellationToken::new(),
        );

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(FetchUrl));
        let call = ToolCall {
            id: "c1".into(),
            name: "fetch_url".into(),
            arguments: json!({"url": "file:///etc/passwd"}),
            raw_arguments: None,
        };
        let output = registry
            .dispatch(&ctx, &call)
            .await
            .expect("dispatch")
            .output;
        assert!(output.is_error);
        assert!(output.content.contains("http"));
    }
}
