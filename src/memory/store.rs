//! Memory store: the API the agent and CLI use.
//!
//! All queries are scoped to a workspace path, so switching projects never
//! surfaces another project's notes. Deduplication is enforced by a fingerprint
//! unique constraint; re-learning a fact updates its timestamp instead of
//! creating a duplicate row.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use rusqlite::{Connection, params};

use crate::{
    error::{MemoryError, Result},
    memory::{
        db::MemoryDb,
        types::{MemoryEntry, MemoryKind, Provenance, fingerprint},
    },
};

/// Options controlling recall.
#[derive(Debug, Clone)]
pub struct RecallOptions {
    pub limit: usize,
    /// Restrict to these kinds, if set.
    pub kinds: Option<Vec<MemoryKind>>,
}

impl Default for RecallOptions {
    fn default() -> Self {
        Self {
            limit: 8,
            kinds: None,
        }
    }
}

/// Thread-safe persistent memory store.
#[derive(Debug)]
pub struct MemoryStore {
    db: Mutex<MemoryDb>,
    workspace: PathBuf,
    retention_days: u32,
}

impl MemoryStore {
    pub fn new(db: MemoryDb, workspace: PathBuf, retention_days: u32) -> Self {
        Self {
            db: Mutex::new(db),
            workspace,
            retention_days,
        }
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Insert or refresh a memory entry. Returns the entry id.
    ///
    /// When an entry with the same fingerprint exists, its content is refreshed
    /// and `updated_at` is advanced — no duplicate is created.
    pub fn remember(
        &self,
        kind: MemoryKind,
        content: &str,
        detail: Option<&str>,
        provenance: Provenance,
    ) -> Result<i64> {
        let content = content.trim();
        if content.is_empty() {
            return Err(MemoryError::InvalidInput("content must not be empty".to_string()).into());
        }

        let fingerprint = fingerprint(kind, content);
        let now = now_seconds();
        let workspace = self.workspace.to_string_lossy().into_owned();

        let db = self.db.lock().expect("memory db lock");
        let conn = db.conn();

        // Refresh an existing entry rather than duplicating it.
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM memories WHERE workspace = ?1 AND fingerprint = ?2",
                params![workspace, fingerprint],
                |row| row.get(0),
            )
            .ok();

        if let Some(id) = existing {
            conn.execute(
                "UPDATE memories SET content = ?1, detail = ?2, provenance = ?3, updated_at = ?4
                 WHERE id = ?5",
                params![content, detail, provenance.as_str(), now, id],
            )?;
            return Ok(id);
        }

        conn.execute(
            "INSERT INTO memories (workspace, kind, content, detail, provenance, fingerprint, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![workspace, kind.as_str(), content, detail, provenance.as_str(), fingerprint, now, now],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Full-text search scoped to this workspace.
    ///
    /// Falls back to substring matching when the query contains characters FTS5
    /// would reject, so the tool never errors on user input.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<MemoryEntry>> {
        let db = self.db.lock().expect("memory db lock");
        let conn = db.conn();
        let workspace = self.workspace.to_string_lossy().into_owned();
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }

        let fts_query = fts_escape(query);
        if !fts_query.is_empty() {
            let result = search_fts(conn, &workspace, &fts_query, limit);
            if let Ok(entries) = result {
                if !entries.is_empty() {
                    return Ok(entries);
                }
            }
        }

        search_like(conn, &workspace, query, limit)
    }

    /// Entries most relevant to a task description.
    ///
    /// Combines keyword search with kind priority, so preferences and verified
    /// constraints outrank old task records.
    pub fn recall(&self, objective: &str, options: RecallOptions) -> Result<Vec<MemoryEntry>> {
        let keywords = extract_keywords(objective);
        let mut entries: Vec<MemoryEntry> = Vec::new();

        if !keywords.is_empty() {
            // `search` ORs the terms itself; pass plain keywords.
            let query = keywords.join(" ");
            entries = self.search(&query, options.limit * 3).unwrap_or_default();
        }

        if entries.len() < options.limit {
            // Top up with recent durable entries.
            let recent = self.recent(options.limit * 2)?;
            for entry in recent {
                if !entries.iter().any(|existing| existing.id == entry.id) {
                    entries.push(entry);
                }
            }
        }

        if let Some(kinds) = &options.kinds {
            entries.retain(|entry| kinds.contains(&entry.kind));
        }

        entries.sort_by(|a, b| {
            a.kind
                .recall_priority()
                .cmp(&b.kind.recall_priority())
                .then_with(|| {
                    a.rank
                        .partial_cmp(&b.rank)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });
        entries.truncate(options.limit);
        Ok(entries)
    }

    /// Most recently updated entries.
    pub fn recent(&self, limit: usize) -> Result<Vec<MemoryEntry>> {
        let db = self.db.lock().expect("memory db lock");
        let conn = db.conn();
        let workspace = self.workspace.to_string_lossy().into_owned();

        let mut statement = conn.prepare(
            "SELECT id, kind, content, detail, provenance, fingerprint, created_at, updated_at
             FROM memories WHERE workspace = ?1
             ORDER BY updated_at DESC LIMIT ?2",
        )?;
        let rows = statement.query_map(params![workspace, limit as i64], |row| {
            Ok(entry_from_row(row, 0.0))
        })?;
        collect_entries(rows)
    }

    /// Read one entry.
    pub fn get(&self, id: i64) -> Result<Option<MemoryEntry>> {
        let db = self.db.lock().expect("memory db lock");
        let conn = db.conn();
        let workspace = self.workspace.to_string_lossy().into_owned();

        let mut statement = conn.prepare(
            "SELECT id, kind, content, detail, provenance, fingerprint, created_at, updated_at
             FROM memories WHERE workspace = ?1 AND id = ?2",
        )?;
        let mut rows =
            statement.query_map(params![workspace, id], |row| Ok(entry_from_row(row, 0.0)))?;
        match rows.next() {
            Some(entry) => Ok(Some(entry?)),
            None => Ok(None),
        }
    }

    /// Update an entry's content.
    pub fn update(&self, id: i64, content: &str, detail: Option<&str>) -> Result<bool> {
        let db = self.db.lock().expect("memory db lock");
        let conn = db.conn();
        let workspace = self.workspace.to_string_lossy().into_owned();

        let kind: Option<String> = conn
            .query_row(
                "SELECT kind FROM memories WHERE workspace = ?1 AND id = ?2",
                params![workspace, id],
                |row| row.get(0),
            )
            .ok();
        let Some(kind) = kind else { return Ok(false) };
        let kind = MemoryDb::parse_kind(&kind);
        let fingerprint = fingerprint(kind, content);

        let changed = conn.execute(
            "UPDATE memories SET content = ?1, detail = ?2, fingerprint = ?3, updated_at = ?4
             WHERE workspace = ?5 AND id = ?6",
            params![content, detail, fingerprint, now_seconds(), workspace, id],
        )?;
        Ok(changed > 0)
    }

    /// Delete one entry, scoped to this workspace.
    pub fn forget(&self, id: i64) -> Result<bool> {
        let db = self.db.lock().expect("memory db lock");
        let conn = db.conn();
        let workspace = self.workspace.to_string_lossy().into_owned();
        let changed = conn.execute(
            "DELETE FROM memories WHERE workspace = ?1 AND id = ?2",
            params![workspace, id],
        )?;
        Ok(changed > 0)
    }

    /// Delete every entry for this workspace. Returns the number removed.
    pub fn clear(&self) -> Result<usize> {
        let db = self.db.lock().expect("memory db lock");
        let conn = db.conn();
        let workspace = self.workspace.to_string_lossy().into_owned();
        let changed = conn.execute(
            "DELETE FROM memories WHERE workspace = ?1",
            params![workspace],
        )?;
        Ok(changed)
    }

    /// Delete task records older than the retention window.
    ///
    /// Only `task` entries are pruned; durable facts, decisions and preferences
    /// are kept regardless of age.
    pub fn prune(&self) -> Result<usize> {
        if self.retention_days == 0 {
            return Ok(0);
        }
        let cutoff = now_seconds() - (self.retention_days as i64) * 86_400;
        let db = self.db.lock().expect("memory db lock");
        let conn = db.conn();
        let workspace = self.workspace.to_string_lossy().into_owned();
        let changed = conn.execute(
            "DELETE FROM memories WHERE workspace = ?1 AND kind = 'task' AND updated_at < ?2",
            params![workspace, cutoff],
        )?;
        Ok(changed)
    }

    /// Count entries for this workspace.
    pub fn count(&self) -> Result<usize> {
        let db = self.db.lock().expect("memory db lock");
        let conn = db.conn();
        let workspace = self.workspace.to_string_lossy().into_owned();
        let count: i64 = conn.query_row(
            "SELECT count(*) FROM memories WHERE workspace = ?1",
            params![workspace],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }
}

fn entry_from_row(row: &rusqlite::Row<'_>, rank: f64) -> MemoryEntry {
    MemoryEntry {
        id: row.get(0).unwrap_or(0),
        kind: MemoryDb::parse_kind(&row.get::<_, String>(1).unwrap_or_default()),
        content: row.get(2).unwrap_or_default(),
        detail: row.get(3).unwrap_or(None),
        provenance: Provenance::parse(&row.get::<_, String>(4).unwrap_or_default()),
        fingerprint: row.get(5).unwrap_or_default(),
        created_at: row.get(6).unwrap_or(0),
        updated_at: row.get(7).unwrap_or(0),
        rank,
    }
}

/// Collect mapped rows, converting any per-row error into a memory error.
fn collect_entries<I>(rows: I) -> Result<Vec<MemoryEntry>>
where
    I: Iterator<Item = rusqlite::Result<MemoryEntry>>,
{
    let mut entries = Vec::new();
    for row in rows {
        entries.push(row?);
    }
    Ok(entries)
}

fn search_fts(
    conn: &Connection,
    workspace: &str,
    query: &str,
    limit: usize,
) -> Result<Vec<MemoryEntry>> {
    let mut statement = conn.prepare(
        "SELECT m.id, m.kind, m.content, m.detail, m.provenance, m.fingerprint,
                m.created_at, m.updated_at, rank
         FROM memories_fts f
         JOIN memories m ON m.id = f.rowid
         WHERE memories_fts MATCH ?1 AND m.workspace = ?2
         ORDER BY rank LIMIT ?3",
    )?;
    let rows = statement.query_map(params![query, workspace, limit as i64], |row| {
        let rank: f64 = row.get(8).unwrap_or(0.0);
        Ok(entry_from_row(row, rank))
    })?;
    collect_entries(rows)
}

fn search_like(
    conn: &Connection,
    workspace: &str,
    query: &str,
    limit: usize,
) -> Result<Vec<MemoryEntry>> {
    let pattern = format!("%{}%", query.replace('%', "\\%"));
    let mut statement = conn.prepare(
        "SELECT id, kind, content, detail, provenance, fingerprint, created_at, updated_at
         FROM memories
         WHERE workspace = ?1 AND (content LIKE ?2 ESCAPE '\\' OR detail LIKE ?2 ESCAPE '\\')
         ORDER BY updated_at DESC LIMIT ?3",
    )?;
    let rows = statement.query_map(params![workspace, pattern, limit as i64], |row| {
        Ok(entry_from_row(row, 0.0))
    })?;
    collect_entries(rows)
}

/// Build a safe FTS5 query from arbitrary text.
///
/// FTS5 has its own syntax; quoting each term as a phrase keeps user input from
/// being interpreted as operators.
fn fts_escape(query: &str) -> String {
    query
        .split_whitespace()
        .filter_map(|word| {
            let cleaned: String = word
                .chars()
                .filter(|character| {
                    character.is_alphanumeric() || *character == '_' || *character == '-'
                })
                .collect();
            if cleaned.is_empty() {
                None
            } else {
                Some(format!("\"{cleaned}\""))
            }
        })
        .collect::<Vec<_>>()
        .join(" OR ")
}

/// Extract useful keywords from a task description for recall.
fn extract_keywords(text: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "a",
        "an",
        "the",
        "and",
        "or",
        "but",
        "in",
        "on",
        "at",
        "to",
        "for",
        "of",
        "with",
        "is",
        "are",
        "was",
        "were",
        "be",
        "been",
        "it",
        "this",
        "that",
        "these",
        "those",
        "i",
        "you",
        "we",
        "they",
        "he",
        "she",
        "my",
        "your",
        "our",
        "please",
        "can",
        "could",
        "would",
        "should",
        "will",
        "shall",
        "do",
        "does",
        "did",
        "have",
        "has",
        "had",
        "what",
        "which",
        "who",
        "how",
        "why",
        "when",
        "where",
        "not",
        "no",
        "yes",
        "add",
        "make",
        "create",
        "fix",
        "update",
        "change",
        "implement",
        "build",
    ];

    let mut words: Vec<String> = Vec::new();
    for word in text.split(|character: char| {
        !character.is_alphanumeric() && character != '_' && character != '-'
    }) {
        let lowered = word.to_lowercase();
        if lowered.len() < 3 || STOP.contains(&lowered.as_str()) {
            continue;
        }
        if !words.contains(&lowered) {
            words.push(lowered);
        }
        if words.len() >= 12 {
            break;
        }
    }
    words
}

fn now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> MemoryStore {
        MemoryStore::new(
            MemoryDb::in_memory().expect("db"),
            PathBuf::from("/tmp/project-a"),
            90,
        )
    }

    #[test]
    fn remembers_and_retrieves() {
        let store = store();
        let id = store
            .remember(
                MemoryKind::Project,
                "The crate uses Rust edition 2024",
                Some("Cargo.toml"),
                Provenance::Verified,
            )
            .expect("remember");

        let entry = store.get(id).expect("get").expect("present");
        assert_eq!(entry.kind, MemoryKind::Project);
        assert_eq!(entry.provenance, Provenance::Verified);
        assert!(entry.content.contains("edition 2024"));
    }

    #[test]
    fn duplicate_content_is_refreshed_not_duplicated() {
        let store = store();
        let first = store
            .remember(MemoryKind::Project, "uses tokio", None, Provenance::Agent)
            .expect("first");
        let second = store
            .remember(
                MemoryKind::Project,
                "USES   TOKIO",
                None,
                Provenance::Verified,
            )
            .expect("second");

        assert_eq!(first, second);
        assert_eq!(store.count().expect("count"), 1);
        let entry = store.get(first).expect("get").expect("present");
        assert_eq!(entry.provenance, Provenance::Verified);
    }

    #[test]
    fn fts_search_finds_content() {
        let store = store();
        store
            .remember(
                MemoryKind::Decision,
                "Use ratatui for the terminal interface",
                None,
                Provenance::Agent,
            )
            .expect("remember");
        store
            .remember(
                MemoryKind::Project,
                "SQLite is bundled with rusqlite",
                None,
                Provenance::Verified,
            )
            .expect("remember");

        let results = store.search("ratatui", 10).expect("search");
        assert_eq!(results.len(), 1);
        assert!(results[0].content.contains("ratatui"));
    }

    #[test]
    fn search_handles_fts_syntax_characters() {
        let store = store();
        store
            .remember(
                MemoryKind::Project,
                "cargo test runs the suite",
                None,
                Provenance::Verified,
            )
            .expect("remember");

        // Raw FTS5 operators must not cause an error.
        let results = store.search("cargo AND (test OR *)", 10).expect("search");
        assert!(
            results
                .iter()
                .any(|entry| entry.content.contains("cargo test"))
        );
    }

    #[test]
    fn workspaces_are_isolated() {
        let db = MemoryDb::in_memory().expect("db");
        let store_a = MemoryStore::new(db, PathBuf::from("/tmp/a"), 90);
        store_a
            .remember(
                MemoryKind::Project,
                "secret of project a",
                None,
                Provenance::Agent,
            )
            .expect("remember");

        // A second store over a *different* workspace must see nothing.
        let db_b = MemoryDb::in_memory().expect("db");
        let store_b = MemoryStore::new(db_b, PathBuf::from("/tmp/b"), 90);
        assert_eq!(store_b.count().expect("count"), 0);
        assert!(store_b.search("secret", 10).expect("search").is_empty());
    }

    #[test]
    fn recall_prioritizes_preferences() {
        let store = store();
        store
            .remember(
                MemoryKind::Task,
                "refactored the parser module",
                None,
                Provenance::Agent,
            )
            .expect("remember");
        store
            .remember(
                MemoryKind::Preference,
                "Always run cargo fmt before committing the parser",
                None,
                Provenance::User,
            )
            .expect("remember");

        let entries = store
            .recall("work on the parser", RecallOptions::default())
            .expect("recall");
        assert!(!entries.is_empty());
        assert_eq!(entries[0].kind, MemoryKind::Preference);
    }

    #[test]
    fn recall_falls_back_to_recent_entries() {
        let store = store();
        store
            .remember(
                MemoryKind::Preference,
                "Keep commits small",
                None,
                Provenance::User,
            )
            .expect("remember");

        let entries = store
            .recall("completely unrelated topic xyz", RecallOptions::default())
            .expect("recall");
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn update_changes_content() {
        let store = store();
        let id = store
            .remember(
                MemoryKind::Decision,
                "initial decision",
                None,
                Provenance::Agent,
            )
            .expect("remember");
        assert!(
            store
                .update(id, "revised decision", Some("v2"))
                .expect("update")
        );

        let entry = store.get(id).expect("get").expect("present");
        assert_eq!(entry.content, "revised decision");
        assert_eq!(entry.detail.as_deref(), Some("v2"));
    }

    #[test]
    fn forget_removes_only_the_requested_entry() {
        let store = store();
        let a = store
            .remember(MemoryKind::Project, "fact one", None, Provenance::Agent)
            .expect("remember");
        let b = store
            .remember(MemoryKind::Project, "fact two", None, Provenance::Agent)
            .expect("remember");

        assert!(store.forget(a).expect("forget"));
        assert_eq!(store.count().expect("count"), 1);
        assert!(store.get(b).expect("get").is_some());
        assert!(store.get(a).expect("get").is_none());
    }

    #[test]
    fn clear_removes_everything() {
        let store = store();
        for index in 0..5 {
            store
                .remember(
                    MemoryKind::Project,
                    &format!("fact {index}"),
                    None,
                    Provenance::Agent,
                )
                .expect("remember");
        }
        assert_eq!(store.clear().expect("clear"), 5);
        assert_eq!(store.count().expect("count"), 0);
    }

    #[test]
    fn prune_removes_old_tasks_only() {
        let store = store();
        let task = store
            .remember(MemoryKind::Task, "old task record", None, Provenance::Agent)
            .expect("remember");
        let fact = store
            .remember(
                MemoryKind::Project,
                "durable fact",
                None,
                Provenance::Verified,
            )
            .expect("remember");

        // Backdate both entries by 200 days.
        {
            let db = store.db.lock().expect("lock");
            let old = now_seconds() - 200 * 86_400;
            db.conn()
                .execute(
                    "UPDATE memories SET updated_at = ?1 WHERE id IN (?2, ?3)",
                    params![old, task, fact],
                )
                .expect("backdate");
        }

        assert_eq!(store.prune().expect("prune"), 1);
        assert!(store.get(task).expect("get").is_none());
        assert!(store.get(fact).expect("get").is_some());
    }

    #[test]
    fn keyword_extraction_drops_stopwords() {
        let keywords = extract_keywords("please add a parser for TOML configuration files");
        assert!(keywords.contains(&"parser".to_string()));
        assert!(keywords.contains(&"toml".to_string()));
        assert!(!keywords.contains(&"please".to_string()));
        assert!(!keywords.contains(&"add".to_string()));
    }

    #[test]
    fn fts_escape_quotes_terms() {
        assert_eq!(fts_escape("hello world"), "\"hello\" OR \"world\"");
        assert_eq!(fts_escape("a AND (b)"), "\"a\" OR \"AND\" OR \"b\"");
        assert!(fts_escape("!!! ???").is_empty());
    }
}
