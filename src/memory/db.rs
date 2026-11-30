//! SQLite connection management and schema migration.
//!
//! The schema uses an FTS5 external-content index over the `memories` table so
//! search is fast while the canonical text is stored once. FTS5 is compiled into
//! the bundled SQLite, so no system package is required.
//!
//! Connections are *not* pooled: SQLite with WAL and a single writer is the right
//! trade-off for a CLI, and it keeps memory use bounded on 8 GB machines.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use crate::memory::types::MemoryKind;

/// Current schema version. Bump when the schema changes.
const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS memories (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    workspace   TEXT NOT NULL,
    kind        TEXT NOT NULL,
    content     TEXT NOT NULL,
    detail      TEXT,
    provenance  TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    UNIQUE (workspace, fingerprint)
);

CREATE INDEX IF NOT EXISTS idx_memories_workspace_kind
    ON memories (workspace, kind);

CREATE INDEX IF NOT EXISTS idx_memories_updated
    ON memories (workspace, updated_at DESC);

CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
    content,
    detail,
    content='memories',
    content_rowid='id',
    tokenize='unicode61'
);

CREATE TRIGGER IF NOT EXISTS memories_ai AFTER INSERT ON memories BEGIN
    INSERT INTO memories_fts (rowid, content, detail)
    VALUES (new.id, new.content, COALESCE(new.detail, ''));
END;

CREATE TRIGGER IF NOT EXISTS memories_ad AFTER DELETE ON memories BEGIN
    INSERT INTO memories_fts (memories_fts, rowid, content, detail)
    VALUES ('delete', old.id, old.content, COALESCE(old.detail, ''));
END;

CREATE TRIGGER IF NOT EXISTS memories_au AFTER UPDATE ON memories BEGIN
    INSERT INTO memories_fts (memories_fts, rowid, content, detail)
    VALUES ('delete', old.id, old.content, COALESCE(old.detail, ''));
    INSERT INTO memories_fts (rowid, content, detail)
    VALUES (new.id, new.content, COALESCE(new.detail, ''));
END;
"#;

/// An open memory database.
#[derive(Debug)]
pub struct MemoryDb {
    conn: Connection,
    path: MemoryLocation,
}

#[derive(Debug, Clone)]
enum MemoryLocation {
    File(PathBuf),
    /// Used by tests; the connection is still real SQLite with FTS5.
    InMemory,
}

impl MemoryDb {
    /// Open (or create) the database at `path`.
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let db = Self {
            conn,
            path: MemoryLocation::File(path.to_path_buf()),
        };
        db.configure()?;
        db.migrate()?;
        Ok(db)
    }

    /// Open a private in-memory database. Used by tests.
    pub fn in_memory() -> rusqlite::Result<Self> {
        let conn = Connection::open_in_memory()?;
        let db = Self {
            conn,
            path: MemoryLocation::InMemory,
        };
        db.configure()?;
        db.migrate()?;
        Ok(db)
    }

    pub fn path(&self) -> Option<&Path> {
        match &self.path {
            MemoryLocation::File(path) => Some(path),
            MemoryLocation::InMemory => None,
        }
    }

    /// WAL for concurrency, and a bounded cache to stay small.
    fn configure(&self) -> rusqlite::Result<()> {
        // WAL is unavailable for in-memory databases; ignore the error there.
        let _ = self.conn.pragma_update(None, "journal_mode", "WAL");
        self.conn.pragma_update(None, "synchronous", "NORMAL")?;
        self.conn.pragma_update(None, "foreign_keys", "ON")?;
        // 8 MiB page cache keeps memory predictable.
        self.conn.pragma_update(None, "cache_size", -8192)?;
        self.conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(())
    }

    fn migrate(&self) -> rusqlite::Result<()> {
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
                Some(format!(
                    "memory schema version {version} is newer than supported {SCHEMA_VERSION}"
                )),
            ));
        }
        if version < SCHEMA_VERSION {
            self.conn.execute_batch(SCHEMA)?;
            self.conn
                .pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        Ok(())
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Verify FTS5 is actually available.
    pub fn fts5_available(&self) -> bool {
        self.conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'memories_fts'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|count| count > 0)
            .unwrap_or(false)
    }

    /// Map a stored kind string back to the enum, tolerating unknown values
    /// from a future version by treating them as project facts.
    pub(crate) fn parse_kind(value: &str) -> MemoryKind {
        MemoryKind::parse(value).unwrap_or(MemoryKind::Project)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_creates_tables_and_fts() {
        let db = MemoryDb::in_memory().expect("open");
        assert!(db.fts5_available());

        let version: i64 = db
            .conn()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn migration_is_idempotent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory.db");

        let first = MemoryDb::open(&path).expect("open");
        drop(first);
        let second = MemoryDb::open(&path).expect("reopen");
        assert!(second.fts5_available());
    }

    #[test]
    fn file_database_reports_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested/memory.db");
        let db = MemoryDb::open(&path).expect("open");
        assert_eq!(db.path(), Some(path.as_path()));
        assert!(path.exists());
    }
}
