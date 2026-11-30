//! Loop detection.
//!
//! An autonomous loop can waste a whole context window repeating itself. The
//! guard tracks recent tool calls and detects two failure modes:
//!
//! * **Exact repetition** — the same tool called with identical arguments several
//!   times in a row. Usually means the model is stuck on a failing command.
//! * **Futile repetition** — the same call repeated where every previous result
//!   was an error. Escalates faster.
//!
//! Detection produces a *nudge*, not a hard stop: the runtime injects a message
//! into the conversation telling the model what it is repeating, which is often
//! enough to make it change approach. A hard stop happens only if the pattern
//! continues after the nudge.

use std::collections::HashMap;

use crate::llm::ToolCall;

/// A detected repetition.
#[derive(Debug, Clone)]
pub struct Repetition {
    pub tool: String,
    pub count: usize,
    pub failed: bool,
}

impl Repetition {
    pub fn description(&self) -> String {
        format!(
            "`{}` called {} times with identical arguments{}",
            self.tool,
            self.count,
            if self.failed {
                ", every time failing"
            } else {
                ""
            }
        )
    }
}

/// Tracks tool calls to detect unproductive repetition.
#[derive(Debug)]
pub struct LoopGuard {
    /// Number of identical consecutive calls tolerated before nudging.
    nudge_threshold: usize,
    /// Number after which the task is aborted.
    abort_threshold: usize,
    counts: HashMap<String, usize>,
    /// Whether each signature has only ever produced errors.
    failures: HashMap<String, bool>,
    order: Vec<String>,
    /// Whether a nudge has already been delivered for the current signature.
    nudged: Option<String>,
}

impl Default for LoopGuard {
    fn default() -> Self {
        Self::new(3, 6)
    }
}

impl LoopGuard {
    pub fn new(nudge_threshold: usize, abort_threshold: usize) -> Self {
        Self {
            nudge_threshold: nudge_threshold.max(2),
            abort_threshold: abort_threshold.max(nudge_threshold + 1),
            counts: HashMap::new(),
            failures: HashMap::new(),
            order: Vec::new(),
            nudged: None,
        }
    }

    /// Stable signature for a tool call: name plus canonicalized arguments.
    fn signature(call: &ToolCall) -> String {
        format!("{}:{}", call.name, canonical(&call.arguments))
    }

    /// Record a call, returning a repetition when a pattern is detected.
    pub fn observe(&mut self, call: &ToolCall) -> Option<Repetition> {
        let signature = Self::signature(call);
        let count = {
            let entry = self.counts.entry(signature.clone()).or_insert(0);
            *entry += 1;
            *entry
        };
        self.order.push(signature.clone());
        // Bound memory: only the last 64 calls matter for loop detection.
        if self.order.len() > 64 {
            let oldest = self.order.remove(0);
            let drop_entry = self.counts.get(&oldest).is_some_and(|count| *count <= 1);
            if drop_entry {
                self.counts.remove(&oldest);
                self.failures.remove(&oldest);
            }
        }

        let failed = *self.failures.get(&signature).unwrap_or(&false);

        if count >= self.nudge_threshold && self.nudged.as_deref() != Some(&signature) {
            self.nudged = Some(signature.clone());
            return Some(Repetition {
                tool: call.name.clone(),
                count,
                failed,
            });
        }
        None
    }

    /// Record the outcome of a call so futility can be tracked.
    pub fn record_outcome(&mut self, call: &ToolCall, is_error: bool) {
        let signature = Self::signature(call);
        let entry = self.failures.entry(signature).or_insert(true);
        *entry = *entry && is_error;
    }

    /// Whether the pattern has escalated past the abort threshold and the task
    /// should stop. Only applies to signatures that only ever failed.
    pub fn should_abort(&self, call: &ToolCall) -> bool {
        let signature = Self::signature(call);
        let count = self.counts.get(&signature).copied().unwrap_or(0);
        let failed = self.failures.get(&signature).copied().unwrap_or(false);
        failed && count >= self.abort_threshold
    }

    /// Clear the nudge flag so a *different* pattern can be reported later.
    pub fn reset_nudge(&mut self) {
        self.nudged = None;
    }
}

/// Canonical JSON so argument key order never affects the signature.
fn canonical(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|key| format!("{key}={}", canonical(&map[key])))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        serde_json::Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical).collect();
            format!("[{}]", parts.join(","))
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "c".into(),
            name: name.into(),
            arguments: args,
            raw_arguments: None,
        }
    }

    #[test]
    fn signature_is_key_order_independent() {
        let a = call("shell", json!({"command": "ls", "cwd": "."}));
        let b = call("shell", json!({"cwd": ".", "command": "ls"}));
        assert_eq!(LoopGuard::signature(&a), LoopGuard::signature(&b));
    }

    #[test]
    fn different_arguments_are_different_signatures() {
        let a = call("shell", json!({"command": "ls"}));
        let b = call("shell", json!({"command": "pwd"}));
        assert_ne!(LoopGuard::signature(&a), LoopGuard::signature(&b));
    }

    #[test]
    fn repeated_calls_are_detected_once() {
        let mut guard = LoopGuard::new(3, 6);
        let call = call("shell", json!({"command": "cargo test"}));

        assert!(guard.observe(&call).is_none());
        assert!(guard.observe(&call).is_none());
        let repetition = guard.observe(&call).expect("third call should nudge");
        assert_eq!(repetition.count, 3);
        assert!(!repetition.failed);
        // The same pattern is not reported twice.
        assert!(guard.observe(&call).is_none());
    }

    #[test]
    fn abort_only_after_repeated_failures() {
        let mut guard = LoopGuard::new(3, 5);
        let call = call("shell", json!({"command": "false"}));
        for _ in 0..4 {
            guard.record_outcome(&call, true);
            let _ = guard.observe(&call);
        }
        assert!(!guard.should_abort(&call));

        guard.record_outcome(&call, true);
        let _ = guard.observe(&call);
        assert!(guard.should_abort(&call));
    }

    #[test]
    fn success_prevents_abort() {
        let mut guard = LoopGuard::new(3, 4);
        let call = call("shell", json!({"command": "true"}));
        for _ in 0..10 {
            guard.record_outcome(&call, false);
            let _ = guard.observe(&call);
        }
        assert!(!guard.should_abort(&call));
    }

    #[test]
    fn distinct_calls_do_not_trigger() {
        let mut guard = LoopGuard::new(2, 4);
        assert!(guard.observe(&call("a", json!({}))).is_none());
        assert!(guard.observe(&call("b", json!({}))).is_none());
        assert!(guard.observe(&call("c", json!({}))).is_none());
    }
}
