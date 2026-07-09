//! Orchestrate one JSONL scan pass: discover -> load cursor -> read new messages
//! -> persist change-detection fields -> derive completion state. Ingest anchors
//! are advanced only later, by M5, after a successful ingest.
use crate::db::Db;
use crate::scanner::quiet::detect_state;
use crate::scanner::{cursor, Cursor, HistoryReader, Message, SessionRef, SessionState};
use anyhow::Result;

#[derive(Clone)]
pub struct ScanItem {
    pub session: SessionRef,
    pub messages: Vec<Message>,
    pub advanced: Cursor,
    pub state: SessionState,
}

/// True when `session_filter` targets this session. The filter is a
/// comma-separated list of substrings matched against the log's
/// `client:session_id` identifier (e.g. `claude_code:fd25abd8-...` or a bare
/// session id); ANY substring matching selects the session, so a whole batch of
/// failing sessions can be reproduced in one pass. `None` matches everything
/// (normal pass); a filter with no non-empty terms matches nothing.
fn session_targeted(filter: Option<&str>, client: crate::scanner::ClientId, session_id: &str) -> bool {
    match filter {
        None => true,
        Some(f) => {
            let id = format!("{}:{}", client.as_str(), session_id);
            f.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .any(|s| id.contains(s))
        }
    }
}

pub fn scan_jsonl_once(
    db: &Db,
    readers: &[Box<dyn HistoryReader>],
    quiet_period_secs: u64,
    max_ingest_retries: u32,
    now_ms: i64,
    session_filter: Option<&str>,
) -> Result<Vec<ScanItem>> {
    let mut out = Vec::new();
    for reader in readers {
        let client = reader.client_id();
        for session in reader.discover_sessions()? {
            // Explicit-reproduction filter: skip every session but the target.
            if !session_targeted(session_filter, client, &session.session_id) {
                continue;
            }
            // A targeted session bypasses backoff/shelving: reproduction should
            // re-run it now regardless of prior failures. (Its cursor still gates
            // "already ingested" — use a clean sandbox to force a fresh ingest.)
            let targeted = session_filter.is_some();
            let cur = cursor::load(db, client, &session.session_id)?;
            // Retry backoff: a previously-failed ingest is not re-attempted
            // until its backoff window elapses, and is shelved for good once it
            // hits the retry cap — so a session the LLM can't parse doesn't get
            // re-sent (burning tokens) on every pass. Success/Skip clears this.
            if !cur.ingested && !targeted {
                let retry = cursor::load_retry(db, client, &session.session_id)?;
                if retry.fail_count >= max_ingest_retries {
                    continue; // permanently shelved (warned when it was shelved)
                }
                if let Some(next) = retry.next_retry_ms {
                    if now_ms < next {
                        continue; // still inside the backoff window
                    }
                }
            }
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
        let items = scan_jsonl_once(&db, &readers, 14400, 5, 9_000_000_000_000, None).unwrap();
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
        let items = scan_jsonl_once(&db, &readers, 14400, 5, 9_000_000_000_000, None).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].state, SessionState::Complete);
        assert!(items[0].advanced.last_byte_offset > 0, "candidate anchor computed");

        // persisted cursor must still have anchor at 0 (not committed yet)
        let persisted =
            crate::scanner::cursor::load(&db, crate::scanner::ClientId::ClaudeCode, "s").unwrap();
        assert_eq!(persisted.last_byte_offset, 0, "anchor not persisted before ingest");
        assert!(!persisted.ingested);
    }

    #[test]
    fn failed_session_in_backoff_or_over_cap_is_skipped() {
        use crate::scanner::ClientId;
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("projects");
        let pdir = root.join("-Users-x-proj");
        std::fs::create_dir_all(&pdir).unwrap();
        let mut f = std::fs::File::create(pdir.join("s.jsonl")).unwrap();
        writeln!(f, r#"{{"type":"user","sessionId":"s","timestamp":"2020-01-01T00:00:00.000Z","cwd":"/p","message":{{"role":"user","content":"hi"}}}}"#).unwrap();

        let db = Db::open_in_memory().unwrap();
        let now = 9_000_000_000_000i64;

        // 1 failure => next_retry far in the future relative to `now-ish`. Use a
        // now BEFORE the backoff window: session must be skipped.
        crate::scanner::cursor::record_failure(&db, ClientId::ClaudeCode, "s", 300, now).unwrap();
        let readers: Vec<Box<dyn HistoryReader>> = vec![Box::new(ClaudeCodeReader::new(root.clone()))];
        let items = scan_jsonl_once(&db, &readers, 14400, 5, now + 1_000, None).unwrap();
        assert_eq!(items.len(), 0, "within backoff window => skipped");

        // Past the backoff window => eligible again.
        let items = scan_jsonl_once(&db, &readers, 14400, 5, now + 300_000 + 1, None).unwrap();
        assert_eq!(items.len(), 1, "after backoff => retried");

        // At/over the retry cap => permanently shelved regardless of window.
        for _ in 0..5 {
            crate::scanner::cursor::record_failure(&db, ClientId::ClaudeCode, "s", 300, now).unwrap();
        }
        let items = scan_jsonl_once(&db, &readers, 14400, 5, now + 10_000_000_000, None).unwrap();
        assert_eq!(items.len(), 0, "over cap => shelved even long after backoff");

        // Explicit session filter bypasses both backoff and the retry cap: a
        // targeted reproduction re-runs the shelved session immediately.
        let items = scan_jsonl_once(&db, &readers, 14400, 5, now + 1_000, Some("claude_code:s")).unwrap();
        assert_eq!(items.len(), 1, "targeted session bypasses shelving");
        // A filter that matches no session yields nothing.
        let items = scan_jsonl_once(&db, &readers, 14400, 5, now + 10_000_000_000, Some("nomatch")).unwrap();
        assert_eq!(items.len(), 0, "non-matching filter selects nothing");
    }

    #[test]
    fn session_targeted_matches_full_id_and_bare_id() {
        use crate::scanner::ClientId;
        let c = ClientId::ClaudeCode;
        assert!(session_targeted(None, c, "abc"), "no filter matches all");
        assert!(session_targeted(Some("claude_code:abc"), c, "abc"), "full identifier");
        assert!(session_targeted(Some("abc"), c, "abc"), "bare session id substring");
        assert!(!session_targeted(Some("codex:abc"), c, "abc"), "wrong client");
        assert!(!session_targeted(Some("xyz"), c, "abc"), "no match");
        // Comma-separated batch: any term matching selects the session.
        assert!(session_targeted(Some("xyz, abc, qqq"), c, "abc"), "one of several terms matches");
        assert!(!session_targeted(Some("xyz, qqq"), c, "abc"), "no term matches");
        assert!(!session_targeted(Some(" , "), c, "abc"), "all-empty terms match nothing");
    }
}
