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
                &mut db, paths, llm, item, &signals, tier, now_ms) {
                tracing::warn!(
                    "ingest failed for {}:{} — will retry next pass: {e}",
                    item.session.client.as_str(), item.session.session_id);
                continue;
            }
            crate::extractor::signals::persist_signals(
                &db, item.session.client, &item.session.session_id, &signals, now_ms)?;
            ingested += 1;

            // Run projections: project wiki index to global per-client targets.
            let home = projection_home.clone()
                .or_else(|| std::env::var("HOME").ok().map(std::path::PathBuf::from));
            if let Some(home) = home {
                let body = std::fs::read_to_string(paths.wiki_dir().join("index.md"))
                    .unwrap_or_default();
                let signal_pattern = signals.iter()
                    .find(|s| s.kind.is_negative())
                    .map(|s| s.pattern.as_str());
                if let Err(e) = crate::projector::run_projections(
                    &db, &home, &body, signal_pattern, now_ms,
                ) {
                    tracing::warn!("run_projections failed: {e}");
                }
            }
        }
        // No LLM configured: leave the anchor unadvanced; the session is
        // retried on a later pass once the LLM is available.
    }

    // Rebuild FTS from the (possibly updated) wiki.
    reindex_all(&db, paths)?;
    // Decay sweep.
    crate::decay::sweep::forget_sweep(&db, paths, &settings.decay, now_ms)?;

    Ok(ScanSummary { sessions, ingested, new: ingested })
}

/// Convenience wrapper used by the CLI: builds real readers + real LLM.
/// The boxed client is wrapped in `WithDefaultModel` (plan 05) so the empty
/// `ChatRequest.model` that `ingest_session`/`run_lint` send gets filled from
/// `LlmSettings.model`. (Plan 04 provides `impl LlmClient for Box<dyn LlmClient>`.)
pub fn run_once(paths: &Paths, settings: &Settings, mk: &MasterKey, now_ms: i64) -> Result<ScanSummary> {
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
    let llm = crate::llm::build_client(&settings.llm, mk).ok().map(|inner| {
        crate::extractor::ingest::WithDefaultModel { inner, model: settings.llm.model.clone() }
    });
    run_once_with(paths, settings, mk, now_ms, readers,
        llm.as_ref().map(|l| l as &dyn LlmClient))
}

/// `scan --testrun`: read REAL machine history via `from_home()` readers, but
/// write everything (db, wiki, logs) under `paths` (a sandbox root) and redirect
/// global projections into `paths.root` so no real `~/.claude/CLAUDE.md`,
/// `~/.codex/AGENTS.md`, etc. are ever touched.
pub fn run_once_testrun(paths: &Paths, settings: &Settings, mk: &MasterKey, now_ms: i64) -> Result<ScanSummary> {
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
    let llm = crate::llm::build_client(&settings.llm, mk).ok().map(|inner| {
        crate::extractor::ingest::WithDefaultModel { inner, model: settings.llm.model.clone() }
    });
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
    let lint_interval_ms = (settings.lint.interval_secs as i64) * 1000;
    let mut last_lint_ms: i64 = 0;
    loop {
        // now_ms injected from the real clock here only (top of the loop).
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        match run_once(&paths, &settings, &mk, now_ms) {
            Ok(s) => tracing::info!("scan pass: {} sessions, {} ingested", s.sessions, s.ingested),
            Err(e) => tracing::error!("scan pass failed: {e}"),
        }
        // Interval-gated lint pass (plan 10): index.md + sampled pages -> LLM
        // fix ops, privacy-gated inside run_lint itself.
        if now_ms - last_lint_ms >= lint_interval_ms {
            last_lint_ms = now_ms;
            if let Err(e) = run_lint_pass(&paths, &settings, &mk, now_ms) {
                tracing::error!("lint pass failed: {e}");
            }
        }
        tokio::time::sleep(interval).await;
    }
}

/// One lint pass: read index.md, sample up to 5 wiki pages, run plan 10's
/// privacy-gated `run_lint` with the wrapped (default-model) client.
fn run_lint_pass(paths: &Paths, settings: &Settings, mk: &MasterKey, now_ms: i64) -> Result<()> {
    let mut db = Db::open(&paths.db())?;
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

    // Improvement re-eval: for each projection with a signal_pattern, compare
    // before/after frequency and record a marker. Heuristic only, no LLM.
    let projections: Vec<(String, String, String, i64)> = {
        let mut stmt = db.conn().prepare(
            "SELECT target_file, signal_pattern, \
             COALESCE((SELECT kind FROM signals WHERE pattern=projections.signal_pattern LIMIT 1), 'rejection'), \
             projected_at \
             FROM projections WHERE signal_pattern IS NOT NULL"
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
                &format!("seed-{i}"), &[sig.clone()], i as i64).unwrap();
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
