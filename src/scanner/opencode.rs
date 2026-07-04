//! OpenCode adapter (experimental): read-only SQLite. Incremental via the
//! monotonic session_message.seq. cwd = session.directory.
use crate::scanner::quiet::detect_state;
use crate::scanner::{
    ClientId, Cursor, HistoryReader, Message, Role, SessionRef, SessionState, ToolResult, ToolUse,
};
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OpenFlags};
use std::path::PathBuf;

pub struct OpenCodeReader {
    db_path: PathBuf,
}

impl OpenCodeReader {
    pub fn new(db_path: PathBuf) -> Self {
        Self { db_path }
    }

    /// Locate opencode.db under $XDG_DATA_HOME/opencode (or ~/.local/share/opencode).
    /// Falls back to any opencode-<channel>.db. Returns None if nothing found.
    pub fn from_home() -> Result<Option<Self>> {
        let base = std::env::var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                let home = std::env::var("HOME").unwrap_or_default();
                PathBuf::from(home).join(".local").join("share")
            })
            .join("opencode");
        let primary = base.join("opencode.db");
        if primary.exists() {
            return Ok(Some(Self::new(primary)));
        }
        if base.is_dir() {
            for entry in std::fs::read_dir(&base)? {
                let p = entry?.path();
                if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                    if name.starts_with("opencode-") && name.ends_with(".db") {
                        return Ok(Some(Self::new(p)));
                    }
                }
            }
        }
        Ok(None)
    }

    fn open(&self) -> Result<Connection> {
        Connection::open_with_flags(&self.db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("open read-only {}", self.db_path.display()))
    }
}

impl HistoryReader for OpenCodeReader {
    fn client_id(&self) -> ClientId {
        ClientId::OpenCode
    }

    fn discover_sessions(&self) -> Result<Vec<SessionRef>> {
        let conn = self.open()?;
        let mut stmt = conn.prepare(
            "SELECT id FROM session ORDER BY time_updated DESC",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let id = row?;
            out.push(SessionRef {
                client: ClientId::OpenCode,
                session_id: id,
                path: self.db_path.clone(),
            });
        }
        Ok(out)
    }

    fn read_incremental(
        &self,
        session: &SessionRef,
        cursor: &Cursor,
        now_ms: i64,
    ) -> Result<(Vec<Message>, Cursor, SessionState)> {
        read_incremental_impl(self, session, cursor, now_ms)
    }
}

fn read_incremental_impl(
    reader: &OpenCodeReader,
    session: &SessionRef,
    cursor: &Cursor,
    now_ms: i64,
) -> Result<(Vec<Message>, Cursor, SessionState)> {
    let conn = reader.open()?;

    // Session cwd + last update for completion detection.
    let (cwd, time_updated): (Option<String>, i64) = conn.query_row(
        "SELECT directory, time_updated FROM session WHERE id=?1",
        params![session.session_id],
        |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<i64>>(1)?.unwrap_or(0),
            ))
        },
    )?;

    let mut stmt = conn.prepare(
        "SELECT seq, data FROM session_message WHERE session_id=?1 AND seq > ?2 ORDER BY seq ASC",
    )?;
    let rows = stmt.query_map(params![session.session_id, cursor.last_rowid], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;

    let mut messages = Vec::new();
    let mut max_seq = cursor.last_rowid;
    for row in rows {
        let (seq, data) = row?;
        max_seq = max_seq.max(seq);
        if let Some(msg) = normalize_data(&data, cwd.clone()) {
            messages.push(msg);
        }
    }

    let mut advanced = cursor.clone();
    advanced.last_rowid = max_seq;
    advanced.mtime = time_updated;
    advanced.session_cwd = cwd;
    let state = detect_state(time_updated, now_ms, 14400);
    Ok((messages, advanced, state))
}

/// Map the `session_message.data` JSON union to a normalized Message.
/// Ignored: agent-switched, model-switched, compaction.
pub fn normalize_data(json: &str, cwd: Option<String>) -> Option<Message> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let ty = v.get("type")?.as_str()?;
    let ts = v
        .get("time")
        .and_then(|t| t.get("created"))
        .and_then(|c| c.as_i64())
        .unwrap_or(0);
    match ty {
        "user" | "synthetic" | "system" => {
            let role = if ty == "system" || ty == "synthetic" {
                Role::System
            } else {
                Role::User
            };
            let text = v
                .get("text")
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .to_string();
            Some(Message {
                role,
                text,
                timestamp_ms: ts,
                tool_use: None,
                tool_result: None,
                cwd,
            })
        }
        "assistant" => {
            let mut text = String::new();
            let mut tool_use = None;
            let mut tool_result = None;
            if let Some(content) = v.get("content").and_then(|c| c.as_array()) {
                for b in content {
                    match b.get("type").and_then(|t| t.as_str()) {
                        Some("text") => {
                            if let Some(t) = b.get("text").and_then(|t| t.as_str()) {
                                text.push_str(t);
                            }
                        }
                        Some("tool") => {
                            let name = b
                                .get("name")
                                .and_then(|n| n.as_str())
                                .unwrap_or_default()
                                .to_string();
                            let state = b.get("state");
                            let input = state
                                .and_then(|s| s.get("input"))
                                .map(|i| i.to_string())
                                .unwrap_or_default();
                            tool_use = Some(ToolUse { name, input });
                            if let Some(st) =
                                state.and_then(|s| s.get("status")).and_then(|s| s.as_str())
                            {
                                if st == "completed" || st == "error" {
                                    let out = state
                                        .and_then(|s| s.get("content"))
                                        .map(|c| c.to_string())
                                        .unwrap_or_default();
                                    tool_result =
                                        Some(ToolResult { output: out, is_error: st == "error" });
                                }
                            }
                        }
                        _ => {} // reasoning and other blocks dropped
                    }
                }
            }
            Some(Message {
                role: Role::Assistant,
                text,
                timestamp_ms: ts,
                tool_use,
                tool_result,
                cwd,
            })
        }
        "shell" => {
            let command =
                v.get("command").and_then(|c| c.as_str()).unwrap_or_default();
            let output =
                v.get("output").and_then(|o| o.as_str()).unwrap_or_default();
            Some(Message {
                role: Role::Tool,
                text: String::new(),
                timestamp_ms: ts,
                tool_use: Some(ToolUse {
                    name: "shell".into(),
                    input: command.to_string(),
                }),
                tool_result: Some(ToolResult {
                    output: output.to_string(),
                    is_error: false,
                }),
                cwd,
            })
        }
        _ => None, // agent-switched / model-switched / compaction
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::HistoryReader;
    use rusqlite::Connection;
    use tempfile::tempdir;

    fn make_db(path: &std::path::Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER);
             CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, data TEXT, time_created INTEGER, UNIQUE(session_id, seq));
             INSERT INTO session VALUES ('ses_1','/Users/x/proj','t',1000,2000);
             INSERT INTO session_message VALUES ('msg_1','ses_1','user',1,'{\"type\":\"user\",\"text\":\"hi\",\"time\":{\"created\":2000}}',2000);",
        ).unwrap();
    }

    #[test]
    fn discovers_sessions_from_session_table() {
        let tmp = tempdir().unwrap();
        let db = tmp.path().join("opencode.db");
        make_db(&db);
        let reader = OpenCodeReader::new(db);
        let sessions = reader.discover_sessions().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "ses_1");
    }
}

#[cfg(test)]
mod incr_tests {
    use super::*;
    use crate::scanner::{Cursor, HistoryReader, Role};
    use rusqlite::Connection;
    use tempfile::tempdir;

    fn make_db(path: &std::path::Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER);
             CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, data TEXT, time_created INTEGER, UNIQUE(session_id, seq));
             INSERT INTO session VALUES ('ses_1','/Users/x/proj','t',1000,2000);
             INSERT INTO session_message VALUES ('m1','ses_1','user',1,'{\"type\":\"user\",\"text\":\"one\",\"time\":{\"created\":2000}}',2000);
             INSERT INTO session_message VALUES ('m2','ses_1','assistant',2,'{\"type\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"two\"}],\"time\":{\"created\":2100}}',2100);",
        ).unwrap();
    }

    #[test]
    fn reads_new_by_seq_with_cwd() {
        let tmp = tempdir().unwrap();
        let db = tmp.path().join("opencode.db");
        make_db(&db);
        let reader = OpenCodeReader::new(db);
        let s = &reader.discover_sessions().unwrap()[0];
        let (msgs, cur, _) =
            reader.read_incremental(s, &Cursor::default(), 9_000_000_000_000).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, Role::User);
        assert_eq!(msgs[0].text, "one");
        assert_eq!(msgs[0].cwd.as_deref(), Some("/Users/x/proj"));
        assert_eq!(cur.last_rowid, 2, "seq cursor advanced to max seq");

        // no new rows beyond seq 2
        let (m2, _c2, _) =
            reader.read_incremental(s, &cur, 9_000_000_000_000).unwrap();
        assert!(m2.is_empty());
    }

    #[test]
    fn shell_and_tool_normalize() {
        let json = r#"{"type":"shell","command":"cargo build","output":"error[E0308]","time":{"created":5}}"#;
        let m = normalize_data(json, Some("/p".into())).unwrap();
        assert_eq!(m.role, Role::Tool);
        assert!(m.tool_result.as_ref().unwrap().output.contains("error[E0308]"));
    }

    #[test]
    fn ignored_types_return_none() {
        assert!(normalize_data(
            r#"{"type":"compaction","time":{"created":5}}"#,
            None
        )
        .is_none());
        assert!(normalize_data(
            r#"{"type":"model-switched","time":{"created":5}}"#,
            None
        )
        .is_none());
    }
}
