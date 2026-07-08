//! Generic `file_ops_journal` commit protocol, shared by ingest (this plan)
//! and Lint (M11). Protocol (design doc lines 411–422):
//!   1. deterministic `op_id` per batch
//!   2. journal the full op list as `pending` (single tx) BEFORE any file op
//!   3. apply: atomic upsert, idempotent append (per-op markers)
//!   4. commit: `state='committed'` + (ingest only) cursor advance, ONE tx
//!   5. startup: replay `pending` entries (steps 3–4 are idempotent)
use crate::db::Db;
use crate::paths::Paths;
use crate::scanner::{ClientId, Cursor};
use crate::wiki::{append_idempotent, validate_wiki_path, FileOp};
use anyhow::{Context, Result};
use rusqlite::{params, OptionalExtension};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

fn hex_prefix(bytes: &[u8], chars: usize) -> String {
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    hex[..chars.min(hex.len())].to_string()
}

/// Deterministic ingest batch id: same `(client, session, range)` always
/// hashes to the same id, so a crashed-then-retried ingest converges on the
/// journal row instead of duplicating (design doc line 415).
pub fn op_id_for_ingest(client: ClientId, session_id: &str, ingest_range: (i64, i64)) -> String {
    let seed = format!(
        "ingest:{}:{}:{}-{}",
        client.as_str(),
        session_id,
        ingest_range.0,
        ingest_range.1
    );
    format!("ing-{}", hex_prefix(&Sha256::digest(seed.as_bytes()), 16))
}

/// Lint batch id: `lint` + round timestamp + ops-content hash (design doc
/// line 415). Not deterministic across rounds — lint re-derives its fixes.
pub fn op_id_for_lint(now_ms: i64, ops_json: &str) -> String {
    let seed = format!("lint:{now_ms}:{ops_json}");
    format!("lint-{}", hex_prefix(&Sha256::digest(seed.as_bytes()), 16))
}

/// Execute a validated op list: atomic upsert writes content verbatim;
/// idempotent appends use a per-op marker `{op_id}#{index}` so two appends
/// to the same file within one batch both land, while replay of the same
/// batch is a no-op.
/// Pure pre-flight validation of an op batch against the wiki rules — NO
/// filesystem writes. Returns each op's resolved absolute path (in order).
/// Callers MUST run this before journaling a batch as `pending`, so a batch
/// that is illegal from the start (bad path, reserved-page upsert) is rejected
/// outright instead of leaving a zombie `pending` row that `recover_pending`
/// re-fails on every subsequent startup.
pub fn validate_ops<'a>(wiki: &Path, ops: &'a [FileOp]) -> Result<Vec<(usize, &'a FileOp, PathBuf)>> {
    let mut resolved: Vec<(usize, &FileOp, PathBuf)> = Vec::with_capacity(ops.len());
    for (idx, op) in ops.iter().enumerate() {
        let rel = match op {
            FileOp::Upsert { path, .. } => path.as_str(),
            FileOp::Append { path, .. } => path.as_str(),
        };
        // Root special pages are append-only for LLM ops: an Upsert would
        // silently wipe the master index / log / schema the whole wiki
        // navigates by. (The ingest prompt only ever asks for appends here.)
        if matches!(op, FileOp::Upsert { .. })
            && matches!(rel, "index.md" | "log.md" | "schema.md")
        {
            anyhow::bail!("op[{idx}] may not overwrite reserved page {rel}; use append");
        }
        let abs = validate_wiki_path(wiki, rel)
            .with_context(|| format!("validate path for op[{idx}]: {rel}"))?;
        resolved.push((idx, op, abs));
    }
    Ok(resolved)
}

pub fn apply_ops(paths: &Paths, op_id: &str, ops: &[FileOp]) -> Result<()> {
    let wiki = paths.wiki_dir();
    // Validate everything before writing anything.
    let resolved = validate_ops(&wiki, ops)?;

    // Apply in order.
    for (idx, op, abs) in resolved {
        match op {
            FileOp::Upsert { content, .. } => {
                crate::wiki::atomic_write(&abs, content)
                    .with_context(|| format!("atomic_write for op[{idx}]: {}", abs.display()))?;
            }
            FileOp::Append { content, .. } => {
                let marker = format!("{op_id}#{idx}");
                // Ensure parent exists for append targets that may be new.
                if let Some(parent) = abs.parent() {
                    std::fs::create_dir_all(parent)
                        .with_context(|| format!("create dir for append op[{idx}]"))?;
                }
                append_idempotent(&abs, content, &marker)
                    .with_context(|| format!("append_idempotent for op[{idx}]: {}", abs.display()))?;
            }
        }
    }
    Ok(())
}

/// The full two-phase commit protocol.
///
/// `ingest_commit` carries the cursor advance that must land atomically with
/// the journal commit. `None` for lint batches.
pub fn commit_file_ops(
    db: &mut Db,
    paths: &Paths,
    op_id: &str,
    source: &str,
    ops: &[FileOp],
    ingest_commit: Option<(ClientId, String, Cursor)>,
    now_ms: i64,
) -> Result<()> {
    // Check whether this op_id is already committed.
    let existing: Option<String> = db
        .conn()
        .query_row(
            "SELECT state FROM file_ops_journal WHERE op_id=?1",
            [op_id],
            |r| r.get(0),
        )
        .optional()
        .context("check journal state")?;

    if existing.as_deref() != Some("committed") {
        // Pre-flight: reject an illegal batch BEFORE it ever hits the journal.
        // Journaling first (as this used to) left a `pending` row that could
        // never apply, so every subsequent `recover_pending` re-failed it and
        // logged an ERROR. Validation is pure (no writes), so bailing here is
        // safe and leaves the journal untouched.
        validate_ops(&paths.wiki_dir(), ops)?;

        // Step 2 of the protocol: journal BEFORE any file op.
        let ops_json = serde_json::to_string(ops).context("serialize ops for journal")?;
        db.conn()
            .execute(
                "INSERT OR REPLACE INTO file_ops_journal(op_id, source, ops_json, state, created_at)
                 VALUES (?1, ?2, ?3, 'pending', ?4)",
                params![op_id, source, ops_json, now_ms],
            )
            .context("journal pending insert")?;

        // Steps 3–4: apply (idempotent, crash-safe per file).
        apply_ops(paths, op_id, ops)?;
    }

    // Step 5: one transaction — journal commit + ingest anchor advance.
    db.conn()
        .execute_batch("BEGIN IMMEDIATE")
        .context("BEGIN IMMEDIATE")?;
    let outcome = (|| -> Result<()> {
        db.conn()
            .execute(
                "UPDATE file_ops_journal SET state='committed' WHERE op_id=?1",
                [op_id],
            )
            .context("mark committed")?;
        if let Some((client, session_id, advanced)) = &ingest_commit {
            crate::scanner::cursor::commit_ingest(db, *client, session_id, advanced)
                .context("commit_ingest inside tx")?;
        }
        Ok(())
    })();
    match outcome {
        Ok(()) => {
            db.conn()
                .execute_batch("COMMIT")
                .context("COMMIT journal+cursor")?;
            Ok(())
        }
        Err(e) => {
            let _ = db.conn().execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// Startup crash recovery: replay every `pending` journal entry in insertion
/// order, then mark it `committed`. Safe to run every start — apply is
/// idempotent (atomic overwrite / marker-deduped append). Ingest anchors are
/// NOT re-advanced on recovery (the cursor may already be ahead from a
/// previous successful run; re-advancing is a no-op but requires the caller
/// to pass cursor data we no longer have here).
pub fn recover_pending(db: &mut Db, paths: &Paths) -> Result<()> {
    // Collect all pending entries first (avoid borrowing db.conn() across
    // the apply_ops calls which may also use the filesystem).
    let pending: Vec<(String, String, String)> = {
        let conn = db.conn();
        let mut stmt = conn
            .prepare(
                "SELECT op_id, source, ops_json FROM file_ops_journal
                 WHERE state='pending' ORDER BY rowid ASC",
            )
            .context("prepare recover_pending")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .context("query pending rows")?
            .collect::<rusqlite::Result<_>>()
            .context("collect pending rows")?;
        rows
    };

    for (op_id, _source, ops_json) in pending {
        // A single unrecoverable row (corrupt JSON, path rejected by rules
        // tightened since it was written) must not wedge every future pass:
        // mark it `failed` and move on instead of returning Err forever.
        let replay = serde_json::from_str::<Vec<FileOp>>(&ops_json)
            .map_err(anyhow::Error::from)
            .and_then(|ops| apply_ops(paths, &op_id, &ops));
        match replay {
            Ok(()) => {
                db.conn()
                    .execute(
                        "UPDATE file_ops_journal SET state='committed' WHERE op_id=?1",
                        [op_id.as_str()],
                    )
                    .with_context(|| format!("mark committed for {op_id}"))?;
            }
            Err(e) => {
                tracing::error!("recover_pending: replay of {op_id} failed, marking failed: {e}");
                db.conn()
                    .execute(
                        "UPDATE file_ops_journal SET state='failed' WHERE op_id=?1",
                        [op_id.as_str()],
                    )
                    .with_context(|| format!("mark failed for {op_id}"))?;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::ClientId;
    use crate::wiki::FileOp;
    use tempfile::tempdir;

    fn setup() -> (tempfile::TempDir, Paths, Db) {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().to_path_buf());
        paths.ensure_layout().unwrap();
        crate::wiki::init_wiki(&paths).unwrap();
        (tmp, paths, Db::open_in_memory().unwrap())
    }

    fn sample_ops() -> Vec<FileOp> {
        vec![
            FileOp::Upsert {
                path: "pitfalls/p.md".into(),
                tier: "episodic".into(),
                content: "---\ntier: episodic\nsources:\n---\n\nbody\n".into(),
                overlap: "low".into(),
                target_path: None,
            },
            FileOp::Append {
                path: "index.md".into(),
                content: "- [p](pitfalls/p.md)".into(),
            },
        ]
    }

    fn journal_state(db: &Db, op_id: &str) -> Option<String> {
        db.conn()
            .query_row(
                "SELECT state FROM file_ops_journal WHERE op_id=?1",
                [op_id],
                |r| r.get(0),
            )
            .optional()
            .unwrap()
    }

    // -- op_id tests --

    #[test]
    fn ingest_op_id_is_deterministic() {
        let a = op_id_for_ingest(ClientId::ClaudeCode, "sess-1", (0, 1024));
        let b = op_id_for_ingest(ClientId::ClaudeCode, "sess-1", (0, 1024));
        assert_eq!(a, b);
        assert!(a.starts_with("ing-"));
    }

    #[test]
    fn ingest_op_id_differs_for_different_inputs() {
        let base = op_id_for_ingest(ClientId::ClaudeCode, "sess-1", (0, 1024));
        assert_ne!(base, op_id_for_ingest(ClientId::Codex, "sess-1", (0, 1024)));
        assert_ne!(base, op_id_for_ingest(ClientId::ClaudeCode, "sess-2", (0, 1024)));
        assert_ne!(base, op_id_for_ingest(ClientId::ClaudeCode, "sess-1", (0, 2048)));
    }

    #[test]
    fn lint_op_id_varies_with_time_and_content() {
        let a = op_id_for_lint(1000, r#"[{"op":"append"}]"#);
        assert_ne!(a, op_id_for_lint(2000, r#"[{"op":"append"}]"#));
        assert_ne!(a, op_id_for_lint(1000, r#"[{"op":"upsert"}]"#));
        assert!(a.starts_with("lint-"));
    }

    // -- apply_ops tests --

    fn test_paths() -> (tempfile::TempDir, Paths) {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().to_path_buf());
        paths.ensure_layout().unwrap();
        crate::wiki::init_wiki(&paths).unwrap();
        (tmp, paths)
    }

    #[test]
    fn apply_ops_upserts_and_appends_with_per_op_markers() {
        let (_tmp, paths) = test_paths();
        let ops = vec![
            FileOp::Upsert {
                path: "pitfalls/p.md".into(),
                tier: "episodic".into(),
                content: "---\ntier: episodic\nsources:\n---\n\nbody\n".into(),
                overlap: "low".into(),
                target_path: None,
            },
            FileOp::Append {
                path: "index.md".into(),
                content: "- [p](pitfalls/p.md)".into(),
            },
        ];
        apply_ops(&paths, "batch-1", &ops).unwrap();
        assert!(paths.wiki_dir().join("pitfalls/p.md").is_file());
        let idx = std::fs::read_to_string(paths.wiki_dir().join("index.md")).unwrap();
        assert!(idx.contains("- [p](pitfalls/p.md)"));
        assert!(idx.contains("<!-- op:batch-1#1 -->"));
    }

    #[test]
    fn apply_ops_is_idempotent_on_replay() {
        let (_tmp, paths) = test_paths();
        let ops = vec![FileOp::Append {
            path: "log.md".into(),
            content: "entry".into(),
        }];
        apply_ops(&paths, "batch-2", &ops).unwrap();
        apply_ops(&paths, "batch-2", &ops).unwrap();
        let log = std::fs::read_to_string(paths.wiki_dir().join("log.md")).unwrap();
        assert_eq!(log.matches("entry").count(), 1);
    }

    // -- commit_file_ops / recover_pending tests --

    #[test]
    fn commit_happy_path_marks_committed_and_advances_cursor() {
        let (_tmp, paths, mut db) = setup();
        let adv = Cursor { last_byte_offset: 100, file_size: 100, ..Default::default() };
        commit_file_ops(
            &mut db,
            &paths,
            "op-1",
            "ingest",
            &sample_ops(),
            Some((ClientId::ClaudeCode, "s1".to_string(), adv)),
            1_000,
        )
        .unwrap();
        assert!(paths.wiki_dir().join("pitfalls/p.md").is_file());
        assert_eq!(
            journal_state(&db, "op-1").as_deref(),
            Some("committed")
        );
        let cur = crate::scanner::cursor::load(&db, ClientId::ClaudeCode, "s1").unwrap();
        assert_eq!(cur.last_byte_offset, 100, "anchor advanced atomically with commit");
        assert!(cur.ingested);
    }

    #[test]
    fn lint_batch_commits_without_cursor() {
        let (_tmp, paths, mut db) = setup();
        let ops = vec![FileOp::Append {
            path: "log.md".into(),
            content: "lint note".into(),
        }];
        commit_file_ops(&mut db, &paths, "lint-1", "lint", &ops, None, 500).unwrap();
        assert_eq!(journal_state(&db, "lint-1").as_deref(), Some("committed"));
    }

    #[test]
    fn already_committed_op_id_skips_reapply_but_still_commits_cursor() {
        let (_tmp, paths, mut db) = setup();
        commit_file_ops(&mut db, &paths, "op-2", "ingest", &sample_ops(), None, 1_000).unwrap();
        // Second run: must not duplicate the append, must still advance the cursor.
        let adv = Cursor { last_byte_offset: 100, ..Default::default() };
        commit_file_ops(
            &mut db,
            &paths,
            "op-2",
            "ingest",
            &sample_ops(),
            Some((ClientId::ClaudeCode, "s1".to_string(), adv)),
            1_500,
        )
        .unwrap();
        let index = std::fs::read_to_string(paths.wiki_dir().join("index.md")).unwrap();
        assert_eq!(index.matches("- [p](pitfalls/p.md)").count(), 1);
        let cur = crate::scanner::cursor::load(&db, ClientId::ClaudeCode, "s1").unwrap();
        assert!(cur.ingested, "cursor still committed on retry of a committed batch");
    }

    #[test]
    fn recover_pending_replays_partial_batch_without_duplicates() {
        let (_tmp, paths, mut db) = setup();
        let ops = sample_ops();
        let ops_json = serde_json::to_string(&ops).unwrap();
        // Simulate a crash: journal row is pending, only the upsert landed.
        db.conn()
            .execute(
                "INSERT INTO file_ops_journal(op_id, source, ops_json, state, created_at)
                 VALUES ('op-3', 'ingest', ?1, 'pending', 500)",
                [&ops_json],
            )
            .unwrap();
        // Apply only the upsert (simulate partial crash after upsert but before append).
        if let FileOp::Upsert { path, content, .. } = &ops[0] {
            let abs = crate::wiki::validate_wiki_path(&paths.wiki_dir(), path).unwrap();
            crate::wiki::atomic_write(&abs, content).unwrap();
        }

        recover_pending(&mut db, &paths).unwrap();

        // After recovery: both ops must have landed once.
        assert!(paths.wiki_dir().join("pitfalls/p.md").is_file());
        let index = std::fs::read_to_string(paths.wiki_dir().join("index.md")).unwrap();
        assert_eq!(index.matches("- [p](pitfalls/p.md)").count(), 1);
        assert_eq!(journal_state(&db, "op-3").as_deref(), Some("committed"));
    }

    #[test]
    fn illegal_batch_is_rejected_before_journaling_no_zombie_pending() {
        // Regression: an op batch that is illegal from the start (upsert to a
        // reserved page) must NOT leave a `pending` journal row. Otherwise
        // recover_pending re-fails it on every startup and logs an ERROR.
        let (_tmp, paths, mut db) = setup();
        let ops = vec![
            FileOp::Upsert {
                path: "pitfalls/ok.md".into(),
                tier: "episodic".into(),
                content: "body".into(),
                overlap: "low".into(),
                target_path: None,
            },
            FileOp::Upsert {
                path: "index.md".into(), // illegal: reserved page
                tier: "episodic".into(),
                content: "wiped".into(),
                overlap: "low".into(),
                target_path: None,
            },
        ];
        let op_id = "ing-illegal";
        let err = commit_file_ops(&mut db, &paths, op_id, "ingest", &ops, None, 1_000);
        assert!(err.is_err(), "illegal batch must be rejected");
        assert_eq!(journal_state(&db, op_id), None, "no journal row must be created");
        assert!(!paths.wiki_dir().join("pitfalls/ok.md").exists(),
            "no file from the batch may have landed");

        // And a fresh recover_pending must find nothing to replay (no zombie).
        recover_pending(&mut db, &paths).unwrap();
        assert_eq!(journal_state(&db, op_id), None);
    }

    #[test]
    fn upsert_to_reserved_root_pages_is_rejected() {
        let (_tmp, paths, _db) = setup();
        for page in ["index.md", "log.md", "schema.md"] {
            let ops = vec![FileOp::Upsert {
                path: page.into(),
                tier: "episodic".into(),
                content: "wiped".into(),
                overlap: "low".into(),
                target_path: None,
            }];
            assert!(apply_ops(&paths, "op-x", &ops).is_err(), "{page} must not be upsertable");
        }
        // Appends to the same pages stay allowed (the ingest protocol needs them).
        let ops = vec![FileOp::Append { path: "index.md".into(), content: "- line".into() }];
        apply_ops(&paths, "op-y", &ops).unwrap();
    }
}
