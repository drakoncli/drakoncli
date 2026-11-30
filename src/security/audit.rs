//! Tool execution audit log.
//!
//! Every permission decision is recorded. The log is append-only JSON Lines, so
//! it stays readable with standard tools and cheap to write. A bounded in-memory
//! ring is kept for the TUI's activity view; the durable file is the source of
//! truth.

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use super::ApprovalRequest;

/// What the permission engine decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditOutcome {
    /// Allowed by static policy without asking.
    Allowed,
    /// Allowed because the human approved it.
    Approved,
    /// Refused by policy or by the human.
    Denied,
}

impl AuditOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            AuditOutcome::Allowed => "allowed",
            AuditOutcome::Approved => "approved",
            AuditOutcome::Denied => "denied",
        }
    }
}

/// One recorded decision.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEntry {
    /// Seconds since the Unix epoch.
    pub timestamp: i64,
    pub capability: String,
    pub risk: String,
    pub action: String,
    pub detail: String,
    pub outcome: AuditOutcome,
}

const RING_CAPACITY: usize = 256;

/// Append-only audit log with a bounded in-memory tail.
#[derive(Debug)]
pub struct AuditLog {
    path: Option<PathBuf>,
    entries: Mutex<std::collections::VecDeque<AuditEntry>>,
}

impl AuditLog {
    /// Open (or create) a durable audit log.
    ///
    /// Failure to open the file is not fatal: the log falls back to memory so a
    /// read-only home directory does not disable the agent. The error is logged
    /// once via tracing.
    pub fn open(path: PathBuf) -> Self {
        let writable = match Self::prepare(&path) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %error,
                    "audit log could not be opened; keeping entries in memory only"
                );
                false
            }
        };
        Self {
            path: writable.then_some(path),
            entries: Mutex::new(std::collections::VecDeque::with_capacity(RING_CAPACITY)),
        }
    }

    /// Memory-only log, used in tests and when persistence is disabled.
    pub fn in_memory() -> Self {
        Self {
            path: None,
            entries: Mutex::new(std::collections::VecDeque::with_capacity(RING_CAPACITY)),
        }
    }

    fn prepare(path: &PathBuf) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        let _ = file.flush();
        Ok(())
    }

    pub fn path(&self) -> Option<&std::path::Path> {
        self.path.as_deref()
    }

    /// Record a decision. Never panics and never blocks on I/O failure.
    pub fn record(&self, request: &ApprovalRequest, outcome: AuditOutcome) {
        let entry = AuditEntry {
            timestamp: now_seconds(),
            capability: request.capability.as_str().to_string(),
            risk: request.risk.as_str().to_string(),
            action: request.action.clone(),
            detail: request.detail.clone(),
            outcome,
        };

        if let Some(path) = &self.path {
            if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
                if let Ok(line) = serde_json::to_string(&entry) {
                    let _ = writeln!(file, "{line}");
                }
            }
        }

        if let Ok(mut entries) = self.entries.lock() {
            if entries.len() == RING_CAPACITY {
                entries.pop_front();
            }
            entries.push_back(entry);
        }
    }

    /// Snapshot of the recent in-memory tail, oldest first.
    pub fn entries(&self) -> Vec<AuditEntry> {
        self.entries
            .lock()
            .map(|entries| entries.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Read the full durable log.
    pub fn read_all(&self) -> Vec<AuditEntry> {
        let Some(path) = &self.path else {
            return self.entries();
        };
        let Ok(contents) = fs::read_to_string(path) else {
            return self.entries();
        };
        contents
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }
}

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::{Capability, RiskLevel};

    fn request(action: &str) -> ApprovalRequest {
        ApprovalRequest::new(Capability::Shell, RiskLevel::High, action, "ls -la")
    }

    #[test]
    fn in_memory_log_retains_entries() {
        let log = AuditLog::in_memory();
        log.record(&request("run shell command"), AuditOutcome::Allowed);
        log.record(&request("run shell command"), AuditOutcome::Denied);

        let entries = log.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].outcome, AuditOutcome::Denied);
    }

    #[test]
    fn durable_log_round_trips_json_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested/audit.log");
        let log = AuditLog::open(path.clone());

        log.record(&request("run shell command"), AuditOutcome::Approved);
        log.record(&request("write file"), AuditOutcome::Denied);

        let contents = fs::read_to_string(&path).expect("read log");
        assert_eq!(contents.lines().count(), 2);

        let entries = log.read_all();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].outcome, AuditOutcome::Approved);
    }

    #[test]
    fn ring_is_bounded() {
        let log = AuditLog::in_memory();
        for index in 0..(RING_CAPACITY + 50) {
            log.record(&request(&format!("action {index}")), AuditOutcome::Allowed);
        }
        assert_eq!(log.entries().len(), RING_CAPACITY);
    }
}
