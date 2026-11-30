//! Persistent, searchable project memory.
//!
//! Memory is stored in SQLite with an FTS5 index for full-text search. Entries
//! carry provenance and timestamps, and are scoped to a workspace so a project's
//! notes never leak into another. The store is deliberately small: it records
//! decisions, preferences and durable facts — not whole conversations.

pub mod db;
pub mod store;
pub mod types;

pub use db::MemoryDb;
pub use store::{MemoryStore, RecallOptions};
pub use types::{MemoryEntry, MemoryKind, Provenance};
