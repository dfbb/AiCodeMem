//! Orchestrate one JSONL scan pass: discover -> load cursor -> read new messages
//! -> persist change-detection fields -> derive completion state. Ingest anchors
//! are advanced only later, by M5, after a successful ingest.
use crate::db::Db;
use crate::scanner::quiet::detect_state;
use crate::scanner::{cursor, Cursor, HistoryReader, Message, SessionRef, SessionState};
use anyhow::Result;

pub struct ScanItem {
    pub session: SessionRef,
    pub messages: Vec<Message>,
    pub advanced: Cursor,
    pub state: SessionState,
}

pub fn scan_jsonl_once(
    db: &Db,
    readers: &[Box<dyn HistoryReader>],
    quiet_period_secs: u64,
    now_ms: i64,
) -> Result<Vec<ScanItem>> {
    let mut out = Vec::new();
    for reader in readers {
        let client = reader.client_id();
        for session in reader.discover_sessions()? {
            let cur = cursor::load(db, client, &session.session_id)?;
            if cur.ingested && (cur.last_byte_offset > 0 || cur.last_rowid > 0) {
                // Already ingested: byte-offset clients skip unless the file grew.
                // Seq-cursor clients (opencode, plan 11) keep file_size at 0 and
                // fall through to a cheap `seq > last_seq` read.
                let meta = std::fs::metadata(&session.path).ok();
                let len = meta.map(|m| m.len() as i64);
                // Session files are append-only by contract; a file now SHORTER
                // than the ingest anchor was truncated/rewritten. Reading would
                // seek past EOF (0 bytes) forever — surface it instead of
                // silently skipping until the end of time.
                if let Some(len) = len {
                    if len < cur.last_byte_offset {
                        tracing::warn!(
                            "{}:{} shrank below its ingest anchor ({} < {}); \
                             file was truncated/rewritten — skipping (reset the cursor to re-ingest)",
                            client.as_str(), session.session_id, len, cur.last_byte_offset);
                        continue;
                    }
                }
                let grown = len.map(|l| l > cur.file_size).unwrap_or(false);
                if cur.last_byte_offset > 0 && !grown {
                    continue;
                }
            }
            let (messages, advanced, _adapter_state) =
                reader.read_incremental(&session, &cur, now_ms)?;
            let state = detect_state(advanced.mtime, now_ms, quiet_period_secs);
            cursor::save_change_detection(
                db,
                client,
                &session.session_id,
                advanced.mtime,
                advanced.file_size,
                state,
                now_ms,
            )?;
            // Only hand the Extractor sessions that actually have new content:
            // fresh messages or an advanced anchor (unparseable-but-consumed
            // bytes still move the anchor so they are not re-read forever).
            let has_new = !messages.is_empty()
                || advanced.last_byte_offset > cur.last_byte_offset
                || advanced.last_rowid > cur.last_rowid;
            if state == SessionState::Complete && has_new {
                out.push(ScanItem { session, messages, advanced, state });
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::scanner::claude_code::ClaudeCodeReader;
    use crate::scanner::opencode::OpenCodeReader;
    use crate::scanner::{HistoryReader, SessionState};
    use rusqlite::Connection;
    use std::io::Write;
    use tempfile::tempdir;

    #[test]
    fn opencode_reader_integrates_with_scan_jsonl_once() {
        let tmp = tempdir().unwrap();
        let db_path = tmp.path().join("opencode.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER);
             CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, data TEXT, time_created INTEGER, UNIQUE(session_id, seq));
             INSERT INTO session VALUES ('oc1','/Users/x/proj','t',1000,2000);
             INSERT INTO session_message VALUES ('m1','oc1','user',1,'{\"type\":\"user\",\"text\":\"hello\",\"time\":{\"created\":2000}}',2000);",
        ).unwrap();
        drop(conn);

        let db = Db::open_in_memory().unwrap();
        let readers: Vec<Box<dyn HistoryReader>> = vec![Box::new(OpenCodeReader::new(db_path))];
        // now far in the future => quiet period elapsed => Complete
        let items = scan_jsonl_once(&db, &readers, 14400, 9_000_000_000_000).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].state, SessionState::Complete);
        assert_eq!(items[0].advanced.last_rowid, 1, "seq cursor advanced");
        assert_eq!(items[0].messages.len(), 1);
    }

    #[test]
    fn scan_returns_complete_items_without_advancing_persisted_anchor() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("projects");
        let pdir = root.join("-Users-x-proj");
        std::fs::create_dir_all(&pdir).unwrap();
        let mut f = std::fs::File::create(pdir.join("s.jsonl")).unwrap();
        writeln!(f, r#"{{"type":"user","sessionId":"s","timestamp":"2020-01-01T00:00:00.000Z","cwd":"/p","message":{{"role":"user","content":"hi"}}}}"#).unwrap();

        let db = Db::open_in_memory().unwrap();
        let readers: Vec<Box<dyn HistoryReader>> = vec![Box::new(ClaudeCodeReader::new(root))];
        // now far in the future => quiet period elapsed => Complete
        let items = scan_jsonl_once(&db, &readers, 14400, 9_000_000_000_000).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].state, SessionState::Complete);
        assert!(items[0].advanced.last_byte_offset > 0, "candidate anchor computed");

        // persisted cursor must still have anchor at 0 (not committed yet)
        let persisted =
            crate::scanner::cursor::load(&db, crate::scanner::ClientId::ClaudeCode, "s").unwrap();
        assert_eq!(persisted.last_byte_offset, 0, "anchor not persisted before ingest");
        assert!(!persisted.ingested);
    }
}
