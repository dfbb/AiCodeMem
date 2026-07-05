//! Daemon scheduler + one-pass orchestration.
pub mod progress;
pub mod reset;

use crate::config::Settings;
use crate::crypto::MasterKey;
use crate::db::Db;
use crate::extractor::signals::{detect_signals, should_promote};
use crate::extractor::tiering::{decide_tier, IngestTier};
use crate::llm::LlmClient;
use crate::paths::Paths;
use crate::retrieval::fts::reindex_all;
use crate::scanner::run::scan_jsonl_once;
use crate::scanner::HistoryReader;
use anyhow::Result;
use std::time::Duration;

pub struct ScanSummary { pub sessions: usize, pub ingested: usize, pub new: usize }

/// One full pass with injected readers + optional LLM (testable seam).
pub fn run_once_with(
    paths: &Paths,
    settings: &Settings,
    _mk: &MasterKey,
    now_ms: i64,
    readers: Vec<Box<dyn HistoryReader>>,
    llm: Option<&dyn LlmClient>,
) -> Result<ScanSummary> {
    run_once_inner(paths, settings, _mk, now_ms, readers, llm, None)
}

/// Core one-pass body. `projection_home` overrides where global projections are
/// written; `None` uses the real `$HOME` (production). `scan --testrun` passes a
/// sandbox dir so it never touches real `~/.claude/CLAUDE.md` etc.
fn run_once_inner(
    paths: &Paths,
    settings: &Settings,
    _mk: &MasterKey,
    now_ms: i64,
    readers: Vec<Box<dyn HistoryReader>>,
    llm: Option<&dyn LlmClient>,
    projection_home: Option<std::path::PathBuf>,
) -> Result<ScanSummary> {
    let mut db = Db::open(&paths.db())?;
    // Crash recovery first.
    crate::wiki::journal::recover_pending(&mut db, paths)?;

    let items = scan_jsonl_once(&db, &readers, settings.scan.quiet_period_secs, now_ms)?;
    let sessions = items.len();
    let mut ingested = 0;
    // First negative-signal pattern seen this pass, linked to the projection
    // row so plan 10's re-eval can compare before/after frequency.
    let mut projection_signal: Option<String> = None;

    for item in &items {
        let signals = detect_signals(&item.messages, &settings.extract);
        let mut has_high_freq_negative = false;
        for s in signals.iter().filter(|s| s.kind.is_negative()) {
            if should_promote(&db, s.kind, &s.pattern, s.project.as_deref(), &settings.extract)? {
                has_high_freq_negative = true;
                break;
            }
        }
        let tier = decide_tier(&signals, has_high_freq_negative, &settings.extract);
        if matches!(tier, IngestTier::Skip) {
            // Zero-token path: advance the cursor only (same as ingest_session Skip).
            crate::scanner::cursor::commit_ingest(&db, item.session.client, &item.session.session_id, &item.advanced)?;
            continue;
        }
        if let Some(llm) = llm {
            // A single session's ingest failure (e.g. a malformed LLM reply)
            // must not abort the whole pass and abandon every remaining session.
            // On failure the cursor is left unadvanced, so the session is retried
            // on a later pass. persist_signals runs only AFTER a successful
            // ingest+commit, so a failed/retried session never double-counts.
            if let Err(e) = crate::extractor::ingest::ingest_session(
                &mut db, paths, llm, item, &signals, tier, &settings.extract, now_ms) {
                tracing::warn!(
                    "ingest failed for {}:{} — will retry next pass: {e}",
                    item.session.client.as_str(), item.session.session_id);
                continue;
            }
            crate::extractor::signals::persist_signals(
                &db, item.session.client, &item.session.session_id, &signals, now_ms)?;
            ingested += 1;
            if projection_signal.is_none() {
                projection_signal = signals.iter()
                    .find(|s| s.kind.is_negative())
                    .map(|s| s.pattern.clone());
            }
        }
        // No LLM configured: leave the anchor unadvanced; the session is
        // retried on a later pass once the LLM is available.
    }

    // Run projections once per pass (not per session): project the wiki index
    // to the global per-client targets. Idempotent via content hash.
    if ingested > 0 {
        let home = projection_home.clone()
            .or_else(|| std::env::var("HOME").ok().map(std::path::PathBuf::from));
        if let Some(home) = home {
            let body = std::fs::read_to_string(paths.wiki_dir().join("index.md"))
                .unwrap_or_default();
            if let Err(e) = crate::projector::run_projections(
                &db, &home, &body, projection_signal.as_deref(), now_ms,
            ) {
                tracing::warn!("run_projections failed: {e}");
            }
        }
    }

    // Rebuild FTS from the (possibly updated) wiki.
    reindex_all(&db, paths)?;
    // Decay sweep, gated by `[decay].sweep_interval_secs` (default daily) with
    // its last-run time persisted in `meta` so restarts don't reset the clock.
    if interval_elapsed(&db, "last_sweep_ms", settings.decay.sweep_interval_secs, now_ms)? {
        crate::decay::sweep::forget_sweep(&db, paths, &settings.decay, now_ms)?;
        set_meta_ms(&db, "last_sweep_ms", now_ms)?;
    }

    Ok(ScanSummary { sessions, ingested, new: ingested })
}

/// True when `interval_secs` have elapsed since the ms timestamp stored under
/// `key` in `meta` (missing key = elapsed).
fn interval_elapsed(db: &Db, key: &str, interval_secs: u64, now_ms: i64) -> Result<bool> {
    use rusqlite::OptionalExtension;
    let last: Option<i64> = db.conn()
        .query_row("SELECT CAST(value AS INTEGER) FROM meta WHERE key=?1", [key], |r| r.get(0))
        .optional()?;
    Ok(match last {
        Some(last) => now_ms - last >= (interval_secs as i64) * 1000,
        None => true,
    })
}

fn set_meta_ms(db: &Db, key: &str, now_ms: i64) -> Result<()> {
    db.conn().execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
        rusqlite::params![key, now_ms.to_string()],
    )?;
    Ok(())
}

/// Convenience wrapper used by the CLI: builds real readers + real LLM.
/// The boxed client is wrapped in `WithDefaultModel` (plan 05) so the empty
/// `ChatRequest.model` that `ingest_session`/`run_lint` send gets filled from
/// `LlmSettings.model`. (Plan 04 provides `impl LlmClient for Box<dyn LlmClient>`.)
pub fn run_once(paths: &Paths, settings: &Settings, mk: &MasterKey, now_ms: i64) -> Result<ScanSummary> {
    let readers = build_home_readers(settings);
    let llm = build_gated_llm(settings, mk);
    run_once_with(paths, settings, mk, now_ms, readers,
        llm.as_ref().map(|l| l as &dyn LlmClient))
}

fn build_home_readers(settings: &Settings) -> Vec<Box<dyn HistoryReader>> {
    let mut readers: Vec<Box<dyn HistoryReader>> = Vec::new();
    if settings.scan.clients.iter().any(|c| c == "claude_code") {
        if let Ok(r) = crate::scanner::claude_code::ClaudeCodeReader::from_home() { readers.push(Box::new(r)); }
    }
    if settings.scan.clients.iter().any(|c| c == "codex") {
        if let Ok(r) = crate::scanner::codex::CodexReader::from_home() { readers.push(Box::new(r)); }
    }
    if settings.scan.clients.iter().any(|c| c == "opencode") {
        if let Ok(Some(r)) = crate::scanner::opencode::OpenCodeReader::from_home() { readers.push(Box::new(r)); }
    }
    readers
}

/// Build the LLM client ONLY if `[extract].llm_privacy` allows egress to the
/// configured endpoint (design doc lines 394–398: the policy governs EVERY
/// outbound path — ingest included, not just lint/embedding). `None` means
/// sessions are scanned but not ingested; cursors stay unadvanced for retry.
fn build_gated_llm(
    settings: &Settings,
    mk: &MasterKey,
) -> Option<crate::extractor::ingest::WithDefaultModel<Box<dyn LlmClient>>> {
    let privacy = crate::llm::LlmPrivacy::parse(&settings.extract.llm_privacy).ok()?;
    if !crate::llm::egress_allowed(privacy, &settings.llm.base_url) {
        tracing::info!(
            "llm_privacy={} blocks egress to {} — scanning without ingest",
            settings.extract.llm_privacy, settings.llm.base_url);
        return None;
    }
    crate::llm::build_client(&settings.llm, mk).ok().map(|inner| {
        crate::extractor::ingest::WithDefaultModel { inner, model: settings.llm.model.clone() }
    })
}

/// `scan --testrun`: read REAL machine history via `from_home()` readers, but
/// write everything (db, wiki, logs) under `paths` (a sandbox root) and redirect
/// global projections into `paths.root` so no real `~/.claude/CLAUDE.md`,
/// `~/.codex/AGENTS.md`, etc. are ever touched.
pub fn run_once_testrun(paths: &Paths, settings: &Settings, mk: &MasterKey, now_ms: i64) -> Result<ScanSummary> {
    let readers = build_home_readers(settings);
    let llm = build_gated_llm(settings, mk);
    // Projections land under the sandbox root (paths.root/projected/{.claude,...}).
    let projection_home = paths.root.join("projected");
    run_once_inner(paths, settings, mk, now_ms, readers,
        llm.as_ref().map(|l| l as &dyn LlmClient),
        Some(projection_home))
}

/// The resident loop: spawn the web server, then scan on an interval, with an
/// interval-gated lint pass. `foreground` only affects how logging was
/// initialized (caller decides); the loop is identical.
pub async fn run_daemon(paths: Paths, settings: Settings, _foreground: bool) -> Result<()> {
    let mk = MasterKey::load_or_create(&paths.master_key())?;
    crate::wiki::init_wiki(&paths)?;

    // Web server on its own task.
    {
        let wp = Paths::new(paths.root.clone());
        let ws = settings.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::web::server::serve(wp, ws).await {
                tracing::error!("web server stopped: {e}");
            }
        });
    }

    let interval = Duration::from_secs(settings.scan.interval_secs.max(1));
    loop {
        // now_ms injected from the real clock here only (top of the loop).
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        // run_once / run_lint_pass are synchronous and call blocking reqwest
        // internally — they must not run on the async runtime's core threads.
        let pass = {
            let paths = Paths::new(paths.root.clone());
            let settings = settings.clone();
            let mk = mk.clone();
            tokio::task::spawn_blocking(move || {
                let scan = run_once(&paths, &settings, &mk, now_ms);
                // Interval-gated lint pass (plan 10); the gate is persisted in
                // `meta` inside run_lint_pass so restarts don't retrigger it.
                let lint = run_lint_pass(&paths, &settings, &mk, now_ms);
                (scan, lint)
            })
            .await
        };
        match pass {
            Ok((scan, lint)) => {
                match scan {
                    Ok(s) => tracing::info!("scan pass: {} sessions, {} ingested", s.sessions, s.ingested),
                    Err(e) => tracing::error!("scan pass failed: {e}"),
                }
                if let Err(e) = lint {
                    tracing::error!("lint pass failed: {e}");
                }
            }
            Err(e) => tracing::error!("scan task panicked: {e}"),
        }
        tokio::time::sleep(interval).await;
    }
}

/// One lint pass: read index.md, sample up to 5 wiki pages, run plan 10's
/// privacy-gated `run_lint` with the wrapped (default-model) client. Gated by
/// `[lint].interval_secs` with the last-run time persisted in `meta`.
fn run_lint_pass(paths: &Paths, settings: &Settings, mk: &MasterKey, now_ms: i64) -> Result<()> {
    let mut db = Db::open(&paths.db())?;
    if !interval_elapsed(&db, "last_lint_ms", settings.lint.interval_secs, now_ms)? {
        return Ok(());
    }
    set_meta_ms(&db, "last_lint_ms", now_ms)?;
    let index_md = std::fs::read_to_string(paths.wiki_dir().join("index.md")).unwrap_or_default();
    // Sample pages: first 5 tree entries excluding the root special files.
    let mut sampled: Vec<(String, String)> = Vec::new();
    for rel in crate::web::routes::wiki_tree(paths)? {
        if matches!(rel.as_str(), "index.md" | "log.md" | "schema.md") { continue; }
        if let Ok(body) = std::fs::read_to_string(paths.wiki_dir().join(&rel)) {
            sampled.push((rel, body));
        }
        if sampled.len() >= 5 { break; }
    }
    let llm = crate::llm::build_client(&settings.llm, mk).ok().map(|inner| {
        crate::extractor::ingest::WithDefaultModel { inner, model: settings.llm.model.clone() }
    });
    let n = crate::lint::run_lint(
        &mut db, paths,
        llm.as_ref().map(|l| l as &dyn crate::llm::LlmClient),
        &settings.extract.llm_privacy, &settings.llm.base_url,
        &index_md, &sampled, now_ms,
    )?;
    tracing::info!("lint pass applied {n} ops");

    // Improvement re-eval: for each projection target's LATEST row with a
    // signal_pattern, compare before/after frequency and record a marker.
    // Heuristic only, no LLM. (projections is append-only — older rows for
    // the same target are superseded, not re-evaluated.)
    let projections: Vec<(String, String, String, i64)> = {
        let mut stmt = db.conn().prepare(
            "SELECT p.target_file, p.signal_pattern, \
             COALESCE((SELECT kind FROM signals WHERE pattern=p.signal_pattern \
                       ORDER BY created_at DESC LIMIT 1), 'rejection'), \
             p.projected_at \
             FROM projections p \
             JOIN (SELECT target_file, MAX(id) AS max_id FROM projections \
                   WHERE signal_pattern IS NOT NULL GROUP BY target_file) latest \
               ON p.id = latest.max_id"
        )?;
        let rows: Vec<_> = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?
        .filter_map(|r| r.ok())
        .collect();
        rows
    };
    for (target_file, signal_pattern, kind_str, projected_at) in projections {
        use crate::extractor::signals::SignalKind;
        let kind = match kind_str.as_str() {
            "rejection"        => SignalKind::Rejection,
            "repeated_command" => SignalKind::RepeatedCommand,
            "error_then_fix"   => SignalKind::ErrorThenFix,
            "retry_storm"      => SignalKind::RetryStorm,
            "interrupt"        => SignalKind::Interrupt,
            "clarification"    => SignalKind::Clarification,
            _                  => SignalKind::Rejection,
        };
        match crate::lint::reeval::evaluate_page(
            &db, &target_file, kind, &signal_pattern, projected_at, now_ms,
        ) {
            Ok(marker) => {
                if let Err(e) = crate::lint::reeval::record_marker(&db, &target_file, marker, now_ms) {
                    tracing::warn!("reeval record_marker failed for {target_file}: {e}");
                }
            }
            Err(e) => tracing::warn!("reeval evaluate_page failed for {target_file}: {e}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;
    use crate::crypto::MasterKey;
    use crate::paths::Paths;
    use crate::llm::{ChatRequest, ChatResponse, LlmClient};
    use tempfile::tempdir;
    use std::io::Write;

    struct FakeLlm;
    impl LlmClient for FakeLlm {
        fn chat(&self, _r: &ChatRequest) -> anyhow::Result<ChatResponse> {
            Ok(ChatResponse {
                content: "[{\"op\":\"append\",\"path\":\"log.md\",\"content\":\"## ingested\"}]".into()
            })
        }
    }

    #[test]
    fn run_once_scans_ingests_and_reindexes() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        crate::wiki::init_wiki(&paths).unwrap();
        let mk = MasterKey::load_or_create(&paths.master_key()).unwrap();

        // seed a claude session with a repeated-command signal
        let croot = tmp.path().join("claude/projects/-p");
        std::fs::create_dir_all(&croot).unwrap();
        let mut f = std::fs::File::create(croot.join("s.jsonl")).unwrap();
        for _ in 0..4 {
            writeln!(f, r#"{{"type":"assistant","sessionId":"s","timestamp":"2020-01-01T00:00:00Z","cwd":"/p","message":{{"role":"assistant","content":[{{"type":"tool_use","name":"bash","input":{{"cmd":"ls"}}}}]}}}}"#).unwrap();
        }

        let settings = Settings::default();
        // run_once takes injected readers + llm for testability
        let summary = run_once_with(&paths, &settings, &mk, 9_000_000_000_000,
            vec![Box::new(crate::scanner::claude_code::ClaudeCodeReader::new(tmp.path().join("claude/projects")))],
            Some(&FakeLlm)).unwrap();
        assert!(summary.sessions >= 1);
        // log.md got the ingest append
        let log = std::fs::read_to_string(paths.wiki_dir().join("log.md")).unwrap();
        assert!(log.contains("ingested"));
    }

    #[test]
    fn run_once_with_no_llm_does_not_ingest() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        crate::wiki::init_wiki(&paths).unwrap();
        let mk = MasterKey::load_or_create(&paths.master_key()).unwrap();

        let croot = tmp.path().join("claude/projects/-p2");
        std::fs::create_dir_all(&croot).unwrap();
        let mut f = std::fs::File::create(croot.join("s2.jsonl")).unwrap();
        for _ in 0..4 {
            writeln!(f, r#"{{"type":"assistant","sessionId":"s2","timestamp":"2020-01-01T00:00:00Z","cwd":"/p","message":{{"role":"assistant","content":[{{"type":"tool_use","name":"bash","input":{{"cmd":"ls"}}}}]}}}}"#).unwrap();
        }

        let settings = Settings::default();
        let summary = run_once_with(&paths, &settings, &mk, 9_000_000_000_000,
            vec![Box::new(crate::scanner::claude_code::ClaudeCodeReader::new(tmp.path().join("claude/projects")))],
            None).unwrap();
        assert!(summary.sessions >= 1);
        assert_eq!(summary.ingested, 0, "no LLM => no ingest");
    }

    #[test]
    fn gated_llm_none_when_privacy_disabled_or_remote_local_only() {
        // H1 regression: llm_privacy must gate the INGEST egress path too.
        let tmp = tempdir().unwrap();
        let mk = MasterKey::load_or_create(&tmp.path().join("master.key")).unwrap();

        let mut s = Settings::default(); // base_url = api.openai.com (remote)
        s.extract.llm_privacy = "disabled".into();
        assert!(build_gated_llm(&s, &mk).is_none(), "disabled => never build a client");

        s.extract.llm_privacy = "confirm".into();
        assert!(build_gated_llm(&s, &mk).is_none(), "unconfirmed => skip");

        s.extract.llm_privacy = "local_only".into();
        assert!(build_gated_llm(&s, &mk).is_none(), "local_only + remote endpoint => skip");

        s.llm.base_url = "http://127.0.0.1:11434/v1".into();
        assert!(build_gated_llm(&s, &mk).is_some(), "local_only + local endpoint => allowed");

        s.extract.llm_privacy = "redact".into();
        s.llm.base_url = "https://api.openai.com/v1".into();
        assert!(build_gated_llm(&s, &mk).is_some(), "redact => allowed");
    }

    #[test]
    fn has_high_freq_negative_promotes_tier() {
        use crate::extractor::signals::{persist_signals, Signal, SignalKind};
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        crate::wiki::init_wiki(&paths).unwrap();
        let mk = MasterKey::load_or_create(&paths.master_key()).unwrap();

        // Pre-seed 3 rejection signals (threshold = 3) to trigger promotion.
        let db = Db::open(&paths.db()).unwrap();
        let sig = Signal {
            kind: SignalKind::Rejection,
            pattern: "wrong approach".into(),
            project: Some("/p".into()),
            evidence: "user said no".into(),
        };
        for i in 0..3u64 {
            persist_signals(&db, crate::scanner::ClientId::ClaudeCode,
                &format!("seed-{i}"), std::slice::from_ref(&sig), i as i64).unwrap();
        }
        drop(db);

        // Session with a rejection signal that should now be promoted.
        let croot = tmp.path().join("claude/projects/-p3");
        std::fs::create_dir_all(&croot).unwrap();
        let mut f = std::fs::File::create(croot.join("s3.jsonl")).unwrap();
        // rejection keyword to trigger signal
        writeln!(f, r#"{{"type":"assistant","sessionId":"s3","timestamp":"2020-01-01T00:00:00Z","cwd":"/p","message":{{"role":"assistant","content":[{{"type":"text","text":"done"}}]}}}}"#).unwrap();
        writeln!(f, r#"{{"type":"user","sessionId":"s3","timestamp":"2020-01-02T00:00:00Z","cwd":"/p","message":{{"role":"user","content":"不对, wrong approach"}}}}"#).unwrap();

        let settings = Settings::default();
        // The pass must complete without error; promotion logic runs inside.
        let result = run_once_with(&paths, &settings, &mk, 9_000_000_000_000,
            vec![Box::new(crate::scanner::claude_code::ClaudeCodeReader::new(tmp.path().join("claude/projects")))],
            Some(&FakeLlm));
        assert!(result.is_ok(), "run_once_with with promoted signal must not error: {:?}", result.err());
    }
}
