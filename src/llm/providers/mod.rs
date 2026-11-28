//! Provider adapters.
//!
//! Each adapter translates the gateway's [`Message`]/[`ToolSpec`] vocabulary into
//! a vendor's wire format and back. Adapters share helpers for SSE parsing and
//! HTTP error normalization.
//!
//! Streaming uses a hand-written accumulator state machine driven by a small
//! `try_stream`-like macro-free pattern: each adapter exposes a `next_event`
//! style poller so the gateway can surface partial text without buffering whole
//! turns.

mod anthropic;
mod gemini;
mod openai;

use std::time::Duration;

use bytes::Bytes;

use super::error::GatewayError;

pub use anthropic::AnthropicProvider;
pub use gemini::GeminiProvider;
pub use openai::OpenAiProvider;

/// Incremental SSE parser.
///
/// Feed raw network bytes; complete event payloads come out. Partial events are
/// retained until their terminating blank line arrives.
#[derive(Debug, Default)]
pub struct SseDecoder {
    buffer: Vec<u8>,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append bytes and return any newly completed `data:` payloads.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();

        // Find event terminators: a blank line ("\n\n" or "\r\n\r\n").
        loop {
            let Some(end) = find_event_boundary(&self.buffer) else {
                break;
            };
            let raw: Vec<u8> = self.buffer.drain(..end).collect();
            let text = String::from_utf8_lossy(&raw);
            let mut data_lines: Vec<&str> = Vec::new();
            for line in text.lines() {
                let line = line.trim_end_matches('\r');
                if let Some(rest) = line.strip_prefix("data:") {
                    data_lines.push(rest.trim_start());
                }
            }
            if !data_lines.is_empty() {
                events.push(data_lines.join("\n"));
            }
        }
        events
    }

    /// Flush any trailing event that arrived without a terminator.
    pub fn finish(&mut self) -> Vec<String> {
        if self.buffer.is_empty() {
            return Vec::new();
        }
        let raw = std::mem::take(&mut self.buffer);
        let text = String::from_utf8_lossy(&raw);
        let mut data_lines: Vec<&str> = Vec::new();
        for line in text.lines() {
            let line = line.trim_end_matches('\r');
            if let Some(rest) = line.strip_prefix("data:") {
                data_lines.push(rest.trim_start());
            }
        }
        if data_lines.is_empty() {
            Vec::new()
        } else {
            vec![data_lines.join("\n")]
        }
    }
}

fn find_event_boundary(buffer: &[u8]) -> Option<usize> {
    let mut index = 0;
    while index < buffer.len() {
        if buffer[index] == b'\n' {
            // "\n\n"
            if index + 1 < buffer.len() && buffer[index + 1] == b'\n' {
                return Some(index + 2);
            }
            // "\r\n\r\n" handled by the \r branch below.
            if index + 2 < buffer.len()
                && buffer[index + 1] == b'\r'
                && buffer[index + 2] == b'\n'
                && index + 3 < buffer.len()
                && buffer[index + 3] == b'\r'
            {
                return Some(index + 4);
            }
            // "\n\r\n"
            if index + 2 < buffer.len() && buffer[index + 1] == b'\r' && buffer[index + 2] == b'\n'
            {
                return Some(index + 3);
            }
        }
        index += 1;
    }
    None
}

/// Normalize a non-success HTTP response into a [`GatewayError`].
pub async fn http_error(provider: &str, status: u16, body: Bytes) -> GatewayError {
    let body = String::from_utf8_lossy(&body).into_owned();
    let body = if body.len() > 2000 {
        let truncated: String = body.chars().take(2000).collect();
        format!("{truncated}…")
    } else {
        body
    };
    GatewayError::Http {
        provider: provider.to_string(),
        status,
        body,
    }
}

/// Build a reqwest client with a per-provider timeout.
pub fn build_client(timeout_secs: u64) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .connect_timeout(Duration::from_secs(15))
        .build()
        .expect("reqwest client construction cannot fail with valid options")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_complete_events() {
        let mut decoder = SseDecoder::new();
        let events = decoder.push(b"data: {\"a\":1}\n\ndata: {\"b\":2}\n\n");
        assert_eq!(events, vec!["{\"a\":1}", "{\"b\":2}"]);
    }

    #[test]
    fn retains_partial_events_across_chunks() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.push(b"data: {\"a\":").is_empty());
        let events = decoder.push(b"1}\n\n");
        assert_eq!(events, vec!["{\"a\":1}"]);
    }

    #[test]
    fn handles_crlf_and_multiline_data() {
        let mut decoder = SseDecoder::new();
        let events = decoder.push(b"data: line1\r\ndata: line2\r\n\r\n");
        assert_eq!(events, vec!["line1\nline2"]);
    }

    #[test]
    fn ignores_comments_and_event_fields() {
        let mut decoder = SseDecoder::new();
        let events = decoder.push(b": keep-alive\n\nevent: message\ndata: hello\n\n");
        assert_eq!(events, vec!["hello"]);
    }

    #[test]
    fn finish_flushes_unterminated_event() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.push(b"data: tail").is_empty());
        assert_eq!(decoder.finish(), vec!["tail"]);
    }
}
