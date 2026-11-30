//! Memory types: kinds, entries and provenance.

use serde::{Deserialize, Serialize};

/// What a memory entry represents.
///
/// The categories are intentionally distinct because they age differently: a
/// task record is historical, while a preference is durable and should keep
/// influencing behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    /// A durable project fact ("this crate uses edition 2024").
    Project,
    /// A technical decision with its rationale.
    Decision,
    /// What a past task did and how it ended.
    Task,
    /// A user preference about how work should be done.
    Preference,
    /// A verified constraint discovered by running something.
    Constraint,
}

impl MemoryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryKind::Project => "project",
            MemoryKind::Decision => "decision",
            MemoryKind::Task => "task",
            MemoryKind::Preference => "preference",
            MemoryKind::Constraint => "constraint",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "project" | "fact" => Some(MemoryKind::Project),
            "decision" | "adr" => Some(MemoryKind::Decision),
            "task" | "session" => Some(MemoryKind::Task),
            "preference" | "pref" => Some(MemoryKind::Preference),
            "constraint" => Some(MemoryKind::Constraint),
            _ => None,
        }
    }

    /// Lower is more likely to be recalled into a prompt.
    pub fn recall_priority(self) -> u8 {
        match self {
            MemoryKind::Preference => 0,
            MemoryKind::Constraint => 1,
            MemoryKind::Decision => 2,
            MemoryKind::Project => 3,
            MemoryKind::Task => 4,
        }
    }
}

/// Where a memory entry came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provenance {
    /// Written by the agent while working a task.
    Agent,
    /// Written explicitly by the user.
    User,
    /// Derived from running a command and observing the result.
    Verified,
    /// Imported from an external source.
    Imported,
}

impl Provenance {
    pub fn as_str(&self) -> &'static str {
        match self {
            Provenance::Agent => "agent",
            Provenance::User => "user",
            Provenance::Verified => "verified",
            Provenance::Imported => "imported",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "user" => Provenance::User,
            "verified" => Provenance::Verified,
            "imported" => Provenance::Imported,
            _ => Provenance::Agent,
        }
    }
}

/// A stored memory entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub id: i64,
    pub kind: MemoryKind,
    pub content: String,
    /// Optional additional context (file, symbol, command).
    pub detail: Option<String>,
    pub provenance: Provenance,
    /// Unix seconds.
    pub created_at: i64,
    pub updated_at: i64,
    /// Normalized hash used for deduplication.
    pub fingerprint: String,
    /// Search rank; lower is better when produced by FTS5.
    pub rank: f64,
}

impl MemoryEntry {
    /// One-line rendering for prompt injection.
    pub fn recall_line(&self) -> String {
        match &self.detail {
            Some(detail) if !detail.is_empty() => {
                format!("[{}] {} ({})", self.kind.as_str(), self.content, detail)
            }
            _ => format!("[{}] {}", self.kind.as_str(), self.content),
        }
    }
}

/// Compute a stable deduplication fingerprint.
///
/// Two entries are considered duplicates when their kind and normalized content
/// match, so re-learning the same fact does not create noise.
pub fn fingerprint(kind: MemoryKind, content: &str) -> String {
    let normalized: String = content
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "{:x}",
        md5_like(format!("{}|{}", kind.as_str(), normalized).as_bytes())
    )
}

/// A small non-cryptographic hash. Memory deduplication does not need
/// collision resistance, only stability across runs.
fn md5_like(bytes: &[u8]) -> u64 {
    // FNV-1a, 64-bit.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_round_trips() {
        for kind in [
            MemoryKind::Project,
            MemoryKind::Decision,
            MemoryKind::Task,
            MemoryKind::Preference,
            MemoryKind::Constraint,
        ] {
            assert_eq!(MemoryKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(MemoryKind::parse("bogus"), None);
    }

    #[test]
    fn preferences_outrank_tasks_for_recall() {
        assert!(MemoryKind::Preference.recall_priority() < MemoryKind::Task.recall_priority());
    }

    #[test]
    fn fingerprint_ignores_case_and_spacing() {
        let a = fingerprint(MemoryKind::Project, "Uses  Rust   stable");
        let b = fingerprint(MemoryKind::Project, "uses rust stable");
        assert_eq!(a, b);
    }

    #[test]
    fn fingerprint_differs_by_kind() {
        let a = fingerprint(MemoryKind::Project, "same text");
        let b = fingerprint(MemoryKind::Decision, "same text");
        assert_ne!(a, b);
    }

    #[test]
    fn recall_line_includes_detail_when_present() {
        let entry = MemoryEntry {
            id: 1,
            kind: MemoryKind::Decision,
            content: "Use SQLite for memory".into(),
            detail: Some("src/memory/db.rs".into()),
            provenance: Provenance::Agent,
            created_at: 0,
            updated_at: 0,
            fingerprint: "x".into(),
            rank: 0.0,
        };
        assert!(entry.recall_line().contains("src/memory/db.rs"));
    }
}
