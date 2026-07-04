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
    db.conn().execute(
        "INSERT INTO scan_cursors (client_id, session_id, last_byte_offset, last_rowid, session_cwd, ingested) \
         VALUES (?1,?2,?3,?4,?5,1) \
         ON CONFLICT(client_id, session_id) DO UPDATE SET \
           last_byte_offset=?3, last_rowid=?4, session_cwd=?5, ingested=1",
        params![client.as_str(), session_id, advanced.last_byte_offset, advanced.last_rowid, advanced.session_cwd],
    )?;
    Ok(())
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
        let mut adv = Cursor::default();
        adv.last_byte_offset = 4096;
        adv.session_cwd = Some("/proj".into());
        commit_ingest(&db, ClientId::Codex, "s1", &adv).unwrap();
        let c = load(&db, ClientId::Codex, "s1").unwrap();
        assert_eq!(c.last_byte_offset, 4096);
        assert_eq!(c.session_cwd.as_deref(), Some("/proj"));
        assert!(c.ingested);
    }
}
