//! Persist/read `scan_cursors`. Change-detection fields and ingest anchors are
//! written by separate functions so anchors never move outside a committed ingest.
use crate::db::Db;
use crate::scanner::{ClientId, Cursor, SessionState};
use anyhow::Result;
use rusqlite::params;

pub fn load(db: &Db, client: ClientId, session_id: &str) -> Result<Cursor> {
    let row = db.conn().query_row(
        "SELECT mtime, file_size, last_byte_offset, last_rowid, session_cwd, ingested \
         FROM scan_cursors WHERE client_id=?1 AND session_id=?2",
        params![client.as_str(), session_id],
        |r| {
            Ok(Cursor {
                mtime: r.get::<_, Option<i64>>(0)?.unwrap_or(0),
                file_size: r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                last_byte_offset: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                last_rowid: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                session_cwd: r.get::<_, Option<String>>(4)?,
                ingested: r.get::<_, i64>(5)? != 0,
            })
        },
    );
    match row {
        Ok(c) => Ok(c),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(Cursor::default()),
        Err(e) => Err(e.into()),
    }
}

pub fn save_change_detection(
    db: &Db, client: ClientId, session_id: &str,
    mtime: i64, file_size: i64, state: SessionState, now_ms: i64,
) -> Result<()> {
    let state_str = match state { SessionState::InProgress => "in_progress", SessionState::Complete => "complete" };
    db.conn().execute(
        "INSERT INTO scan_cursors (client_id, session_id, mtime, file_size, state, last_scanned_at) \
         VALUES (?1,?2,?3,?4,?5,?6) \
         ON CONFLICT(client_id, session_id) DO UPDATE SET \
           mtime=?3, file_size=?4, state=?5, last_scanned_at=?6",
        params![client.as_str(), session_id, mtime, file_size, state_str, now_ms],
    )?;
    Ok(())
}

pub fn commit_ingest(db: &Db, client: ClientId, session_id: &str, advanced: &Cursor) -> Result<()> {
    // Success (or Skip) clears any prior failure backoff for the session.
    db.conn().execute(
        "INSERT INTO scan_cursors (client_id, session_id, last_byte_offset, last_rowid, session_cwd, ingested, fail_count, next_retry_ms) \
         VALUES (?1,?2,?3,?4,?5,1,0,NULL) \
         ON CONFLICT(client_id, session_id) DO UPDATE SET \
           last_byte_offset=?3, last_rowid=?4, session_cwd=?5, ingested=1, fail_count=0, next_retry_ms=NULL",
        params![client.as_str(), session_id, advanced.last_byte_offset, advanced.last_rowid, advanced.session_cwd],
    )?;
    Ok(())
}

/// Per-session ingest retry state. `fail_count` is consecutive failures;
/// `next_retry_ms` is the earliest ms the session may be retried (None = now).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetryState {
    pub fail_count: u32,
    pub next_retry_ms: Option<i64>,
}

pub fn load_retry(db: &Db, client: ClientId, session_id: &str) -> Result<RetryState> {
    let row = db.conn().query_row(
        "SELECT fail_count, next_retry_ms FROM scan_cursors WHERE client_id=?1 AND session_id=?2",
        params![client.as_str(), session_id],
        |r| Ok(RetryState {
            fail_count: r.get::<_, i64>(0)? as u32,
            next_retry_ms: r.get::<_, Option<i64>>(1)?,
        }),
    );
    match row {
        Ok(s) => Ok(s),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(RetryState::default()),
        Err(e) => Err(e.into()),
    }
}

/// Record an ingest failure: bump `fail_count` and set the next retry time via
/// exponential backoff (`base · 2^(fail_count-1)`, capped at 24h). Does NOT
/// touch the ingest anchor — the session stays unadvanced so it re-ingests
/// once the backoff elapses. Returns the new fail_count.
pub fn record_failure(
    db: &Db, client: ClientId, session_id: &str,
    base_secs: u64, now_ms: i64,
) -> Result<u32> {
    let prev = load_retry(db, client, session_id)?;
    let n = prev.fail_count + 1;
    // base * 2^(n-1), saturating, capped at 24h.
    let backoff_secs = base_secs
        .saturating_mul(1u64.checked_shl(n - 1).unwrap_or(u64::MAX))
        .min(86_400);
    let next = now_ms.saturating_add((backoff_secs as i64).saturating_mul(1000));
    db.conn().execute(
        "INSERT INTO scan_cursors (client_id, session_id, fail_count, next_retry_ms) \
         VALUES (?1,?2,?3,?4) \
         ON CONFLICT(client_id, session_id) DO UPDATE SET fail_count=?3, next_retry_ms=?4",
        params![client.as_str(), session_id, n as i64, next],
    )?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::scanner::{ClientId, Cursor, SessionState};

    #[test]
    fn load_default_then_change_detection_does_not_touch_anchor() {
        let db = Db::open_in_memory().unwrap();
        let c0 = load(&db, ClientId::Codex, "s1").unwrap();
        assert_eq!(c0.last_byte_offset, 0);
        assert!(!c0.ingested);
        save_change_detection(&db, ClientId::Codex, "s1", 111, 222, SessionState::InProgress, 999).unwrap();
        let c1 = load(&db, ClientId::Codex, "s1").unwrap();
        assert_eq!(c1.mtime, 111);
        assert_eq!(c1.file_size, 222);
        assert_eq!(c1.last_byte_offset, 0, "anchor must not move on change-detection");
    }

    #[test]
    fn commit_ingest_advances_anchor_and_marks_ingested() {
        let db = Db::open_in_memory().unwrap();
        let adv = Cursor { last_byte_offset: 4096, session_cwd: Some("/proj".into()), ..Default::default() };
        commit_ingest(&db, ClientId::Codex, "s1", &adv).unwrap();
        let c = load(&db, ClientId::Codex, "s1").unwrap();
        assert_eq!(c.last_byte_offset, 4096);
        assert_eq!(c.session_cwd.as_deref(), Some("/proj"));
        assert!(c.ingested);
    }

    #[test]
    fn record_failure_bumps_count_and_backs_off_exponentially() {
        let db = Db::open_in_memory().unwrap();
        // base=300s: 1st failure => +300s, 2nd => +600s, 3rd => +1200s.
        let n1 = record_failure(&db, ClientId::ClaudeCode, "s1", 300, 1_000_000).unwrap();
        assert_eq!(n1, 1);
        let r1 = load_retry(&db, ClientId::ClaudeCode, "s1").unwrap();
        assert_eq!(r1.next_retry_ms, Some(1_000_000 + 300_000));

        let n2 = record_failure(&db, ClientId::ClaudeCode, "s1", 300, 2_000_000).unwrap();
        assert_eq!(n2, 2);
        let r2 = load_retry(&db, ClientId::ClaudeCode, "s1").unwrap();
        assert_eq!(r2.next_retry_ms, Some(2_000_000 + 600_000));
        assert_eq!(r2.fail_count, 2);
    }

    #[test]
    fn backoff_is_capped_at_24h() {
        let db = Db::open_in_memory().unwrap();
        // Many failures: backoff must not exceed 86_400s.
        let mut last = 0;
        for _ in 0..20 {
            record_failure(&db, ClientId::ClaudeCode, "s1", 300, 0).unwrap();
            last = load_retry(&db, ClientId::ClaudeCode, "s1").unwrap().next_retry_ms.unwrap();
        }
        assert_eq!(last, 86_400 * 1000, "capped at 24h");
    }

    #[test]
    fn commit_ingest_clears_failure_state() {
        let db = Db::open_in_memory().unwrap();
        record_failure(&db, ClientId::ClaudeCode, "s1", 300, 1_000).unwrap();
        record_failure(&db, ClientId::ClaudeCode, "s1", 300, 2_000).unwrap();
        assert_eq!(load_retry(&db, ClientId::ClaudeCode, "s1").unwrap().fail_count, 2);
        // A later success resets the backoff so the session isn't stuck.
        commit_ingest(&db, ClientId::ClaudeCode, "s1", &Cursor { last_byte_offset: 100, ..Default::default() }).unwrap();
        let r = load_retry(&db, ClientId::ClaudeCode, "s1").unwrap();
        assert_eq!(r.fail_count, 0);
        assert_eq!(r.next_retry_ms, None);
    }
}
