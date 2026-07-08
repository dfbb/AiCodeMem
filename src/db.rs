//! SQLite handle: opens in WAL mode, foreign keys on, applies the v1 schema.
use anyhow::{Context, Result};
use rusqlite::Connection;
use std::path::Path;

pub const SCHEMA_VERSION: i64 = 1;
const SCHEMA_SQL: &str = include_str!("db/schema.sql");

pub struct Db {
    conn: Connection,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        // Wiki content lands in pages_fts; keep the db owner-only (defense in
        // depth on top of the 0700 ~/.aicodemem root).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(path) {
                let mut perms = meta.permissions();
                if perms.mode() & 0o077 != 0 {
                    perms.set_mode(0o600);
                    let _ = std::fs::set_permissions(path, perms);
                }
            }
        }
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.execute_batch(SCHEMA_SQL).context("apply schema")?;
        Self::migrate(&conn).context("apply migrations")?;
        conn.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('schema_version', ?1)",
            [SCHEMA_VERSION.to_string()],
        )?;
        Ok(Self { conn })
    }

    /// Additive migrations for columns that `CREATE TABLE IF NOT EXISTS` won't
    /// add to a pre-existing table. Each guarded by a column-existence check so
    /// it is idempotent (ADD COLUMN would otherwise error if already present).
    fn migrate(conn: &Connection) -> Result<()> {
        for (table, col, decl) in [
            // Retry backoff for failed ingests (avoids re-sending every failed
            // session to the LLM on every pass).
            ("scan_cursors", "fail_count", "INTEGER NOT NULL DEFAULT 0"),
            ("scan_cursors", "next_retry_ms", "INTEGER"),
        ] {
            if !Self::column_exists(conn, table, col)? {
                conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col} {decl};"))
                    .with_context(|| format!("add column {table}.{col}"))?;
            }
        }
        Ok(())
    }

    fn column_exists(conn: &Connection, table: &str, col: &str) -> Result<bool> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let found = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(|r| r.ok())
            .any(|name| name == col);
        Ok(found)
    }

    pub fn conn(&self) -> &Connection { &self.conn }
    pub fn conn_mut(&mut self) -> &mut Connection { &mut self.conn }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_creates_all_tables() {
        let db = Db::open_in_memory().unwrap();
        let names: Vec<String> = db
            .conn()
            .prepare("SELECT name FROM sqlite_master WHERE type IN ('table','view')")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        for t in [
            "scan_cursors", "signals", "file_ops_journal",
            "page_embeddings", "projections", "reeval", "meta",
            "projection_direction_cache", "projection_body_cache",
            "active_projects",
        ] {
            assert!(names.iter().any(|n| n == t), "missing table {t}");
        }
    }

    #[test]
    fn fts_table_exists_and_queryable() {
        let db = Db::open_in_memory().unwrap();
        db.conn()
            .execute("INSERT INTO pages_fts(path, body) VALUES ('p.md', 'hello world')", [])
            .unwrap();
        let n: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM pages_fts WHERE pages_fts MATCH 'hello'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn schema_version_recorded() {
        let db = Db::open_in_memory().unwrap();
        let v: i64 = db
            .conn()
            .query_row("SELECT CAST(value AS INTEGER) FROM meta WHERE key='schema_version'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
    }

    #[test]
    fn signals_dedup_migration_converges_counts() {
        use rusqlite::params;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aicodemem.db");
        // 先建一个"旧库"：只有 signals 基表、无唯一索引，插入重复行。
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE signals (id INTEGER PRIMARY KEY AUTOINCREMENT, client_id TEXT NOT NULL,\
                 session_id TEXT NOT NULL, kind TEXT NOT NULL, pattern TEXT NOT NULL, project TEXT,\
                 evidence TEXT, created_at INTEGER NOT NULL);").unwrap();
            for _ in 0..3 {
                conn.execute("INSERT INTO signals(client_id,session_id,kind,pattern,project,evidence,created_at)\
                    VALUES ('claude_code','s1','rejection','p',NULL,'e',1)", params![]).unwrap();
            }
        }
        // 再用 Db::open 应用完整 schema（含迁移）——不得报错。
        let db = Db::open(&path).unwrap();
        let n: i64 = db.conn().query_row(
            "SELECT count(*) FROM signals WHERE session_id='s1' AND pattern='p'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "3 duplicate rows converge to 1 (min id kept)");
    }
}
