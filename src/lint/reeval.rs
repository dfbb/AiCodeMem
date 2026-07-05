//! Improvement re-eval: does a projected pitfall reduce repeat mistakes? Compare
//! a signal pattern's cross-session frequency before vs after projection time.
//! Heuristic-only (no LLM). Markers live in SQLite, never in wiki body.
use crate::db::Db;
use crate::extractor::signals::SignalKind;
use anyhow::Result;
use rusqlite::params;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Marker { Improved, Unchanged, Regressed }

impl Marker {
    pub fn as_str(&self) -> &'static str {
        match self {
            Marker::Improved => "improved",
            Marker::Unchanged => "unchanged",
            Marker::Regressed => "regressed",
        }
    }
}

fn kind_str(k: SignalKind) -> &'static str {
    // Mirror the SignalKind::as_str from plan 03.
    match k {
        SignalKind::RepeatedCommand => "repeated_command",
        SignalKind::ErrorThenFix => "error_then_fix",
        SignalKind::RetryStorm => "retry_storm",
        SignalKind::Rejection => "rejection",
        SignalKind::Interrupt => "interrupt",
        SignalKind::Clarification => "clarification",
    }
}

pub fn signal_frequency_in_window(
    db: &Db,
    kind: SignalKind,
    pattern: &str,
    from_ms: i64,
    to_ms: i64,
) -> Result<u32> {
    let n: i64 = db.conn().query_row(
        "SELECT count(*) FROM signals WHERE kind=?1 AND pattern=?2 AND created_at >= ?3 AND created_at < ?4",
        params![kind_str(kind), pattern, from_ms, to_ms],
        |r| r.get(0),
    )?;
    Ok(n as u32)
}

/// Compare equal-length windows before and after `projected_at`.
pub fn evaluate_page(
    db: &Db,
    _page_path: &str,
    kind: SignalKind,
    pattern: &str,
    projected_at_ms: i64,
    now_ms: i64,
) -> Result<Marker> {
    let window = (now_ms - projected_at_ms).max(1);
    let before = signal_frequency_in_window(db, kind, pattern, projected_at_ms - window, projected_at_ms)?;
    let after = signal_frequency_in_window(db, kind, pattern, projected_at_ms, now_ms)?;
    Ok(if after < before {
        Marker::Improved
    } else if after > before {
        Marker::Regressed
    } else {
        Marker::Unchanged
    })
}

pub fn record_marker(db: &Db, page_path: &str, marker: Marker, now_ms: i64) -> Result<()> {
    db.conn().execute(
        "INSERT INTO reeval (page_path, marker, evaluated_at) VALUES (?1,?2,?3) \
         ON CONFLICT(page_path) DO UPDATE SET marker=?2, evaluated_at=?3",
        params![page_path, marker.as_str(), now_ms],
    )?;
    Ok(())
}

pub fn markers_summary(db: &Db) -> Result<(u32, u32, u32)> {
    let count = |m: &str| -> Result<u32> {
        let n: i64 = db.conn().query_row(
            "SELECT count(*) FROM reeval WHERE marker=?1",
            params![m],
            |r| r.get(0),
        )?;
        Ok(n as u32)
    };
    Ok((count("improved")?, count("unchanged")?, count("regressed")?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::extractor::signals::SignalKind;
    use rusqlite::params;

    fn add_signal(db: &Db, kind: &str, pattern: &str, at_ms: i64) {
        // Use created_at as the session_id to satisfy the UNIQUE index
        // (client_id, session_id, kind, pattern): each timestamp is a distinct
        // session, which mirrors real cross-session frequency semantics.
        db.conn().execute(
            "INSERT INTO signals (client_id, session_id, kind, pattern, evidence, created_at) \
             VALUES ('codex',?1,?2,?3,'',?1)",
            params![at_ms, kind, pattern],
        ).unwrap();
    }

    #[test]
    fn frequency_counts_within_window() {
        let db = Db::open_in_memory().unwrap();
        add_signal(&db, "rejection", "p1", 100);
        add_signal(&db, "rejection", "p1", 200);
        add_signal(&db, "rejection", "p1", 5000);
        let n = signal_frequency_in_window(&db, SignalKind::Rejection, "p1", 0, 1000).unwrap();
        assert_eq!(n, 2);
    }

    #[test]
    fn evaluate_marks_improved_when_frequency_drops() {
        let db = Db::open_in_memory().unwrap();
        // before window [0,1000): 3 hits; after [1000,2000): 0 hits
        for t in [100, 200, 300] { add_signal(&db, "rejection", "p1", t); }
        let projected_at = 1000;
        let now = 2000;
        let m = evaluate_page(&db, "pitfalls/p1.md", SignalKind::Rejection, "p1", projected_at, now).unwrap();
        assert!(matches!(m, Marker::Improved));
    }

    #[test]
    fn evaluate_marks_regressed_when_frequency_rises() {
        let db = Db::open_in_memory().unwrap();
        // before: 1 hit; after: 3 hits
        add_signal(&db, "rejection", "p1", 500);
        for t in [1100, 1200, 1300] { add_signal(&db, "rejection", "p1", t); }
        let m = evaluate_page(&db, "pitfalls/p1.md", SignalKind::Rejection, "p1", 1000, 2000).unwrap();
        assert!(matches!(m, Marker::Regressed));
    }

    #[test]
    fn record_and_summary() {
        let db = Db::open_in_memory().unwrap();
        record_marker(&db, "a.md", Marker::Improved, 1).unwrap();
        record_marker(&db, "b.md", Marker::Unchanged, 1).unwrap();
        record_marker(&db, "a.md", Marker::Regressed, 2).unwrap(); // upsert
        let (i, u, r) = markers_summary(&db).unwrap();
        assert_eq!((i, u, r), (0, 1, 1));
    }
}
