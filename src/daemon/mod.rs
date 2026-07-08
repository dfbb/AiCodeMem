//! Daemon scheduler + one-pass orchestration.
pub mod gate;
pub mod progress;
pub mod reset;

use crate::config::Settings;
use crate::crypto::MasterKey;
use crate::db::Db;
use crate::extractor::signals::{detect_signals, should_promote};
use crate::extractor::tiering::{decide_tier, IngestTier};
use crate::daemon::gate::{AimdGate, Settlement, MAX_CONCURRENCY};
use crate::llm::{ChatResponse, LlmClient, LlmErrorKind, LlmMetrics};
use crate::paths::Paths;
use crate::retrieval::fts::reindex_all;
use crate::scanner::run::scan_jsonl_once;
use crate::scanner::HistoryReader;
use anyhow::Result;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 被限流的 session 最多重排次数；超过后记为失败。
const MAX_THROTTLE_REQUEUE: usize = 3;

/// 并发段一个 session 的产出：prepared 回配 + chat 结果分类 + 本 session 聚合 metrics。
struct ChatOutcome {
    prepared: crate::extractor::ingest::PreparedSession,
    result: std::result::Result<ChatResponse, LlmErrorKind>,
    metrics: LlmMetrics,
}

/// 把 LlmErrorKind 映射到 gate 结算分类。
fn settlement_for(kind: LlmErrorKind) -> Settlement {
    match kind {
        LlmErrorKind::Throttled => Settlement::Throttled,
        LlmErrorKind::Content => Settlement::Other, // 内容错误不降 limit
    }
}

/// 并发跑所有 prepared 的 chat，含限流重排（复用同一 prompt，最多
/// MAX_THROTTLE_REQUEUE 次）。只做网络往返 + gate，绝不碰 Db。返回顺序与输入一致。
/// prepared 不 move 进 task（只 move chat 所需的 ChatRequest），留外层按序回配，
/// 使 task panic（JoinError）也能拿回 prepared 走 record_failure。
async fn ingest_all(
    gate: Arc<AimdGate>,
    client: Arc<dyn LlmClient>,
    prepared: Vec<crate::extractor::ingest::PreparedSession>,
) -> Vec<ChatOutcome> {
    use crate::extractor::ingest::build_ingest_chat_request;
    // prompt 是 chat 唯一所需输入；clone 出来 move 进 task，prepared 留外层。
    let reqs: Vec<crate::llm::ChatRequest> =
        prepared.iter().map(|p| build_ingest_chat_request(&p.prompt)).collect();

    let mut handles = Vec::with_capacity(reqs.len());
    for req in reqs {
        let gate = gate.clone();
        let client = client.clone();
        handles.push(tokio::spawn(async move {
            let mut metrics = LlmMetrics::default();
            loop {
                let permit = gate.acquire().await;
                let client2 = client.clone();
                let req2 = req.clone();
                // permit move 进 blocking 闭包：与 chat 同生命周期。
                let (res, dur) = tokio::task::spawn_blocking(move || {
                    let start = Instant::now();
                    let r = client2.chat(&req2);
                    let s = match &r {
                        Ok(_) => Settlement::Ok,
                        Err(e) => settlement_for(crate::llm::llm_error_kind(e)),
                    };
                    permit.settle(s);
                    (r, start.elapsed())
                }).await.expect("chat blocking task panicked");
                metrics.calls += 1;
                metrics.duration += dur;
                match res {
                    Ok(resp) => {
                        metrics.input_tokens += resp.usage.input_tokens;
                        metrics.output_tokens += resp.usage.output_tokens;
                        return (Ok(resp), metrics);
                    }
                    Err(e) => {
                        let kind = crate::llm::llm_error_kind(&e);
                        if kind == LlmErrorKind::Throttled && metrics.calls <= MAX_THROTTLE_REQUEUE {
                            continue;
                        }
                        return (Err(kind), metrics);
                    }
                }
            }
        }));
    }

    let mut outcomes = Vec::with_capacity(prepared.len());
    for (prep, handle) in prepared.into_iter().zip(handles) {
        let (result, metrics) = match handle.await {
            Ok(t) => t,
            // 外层 async task 本身 panic（罕见）：记为 Content，提交段 record_failure。
            Err(_join) => (Err(LlmErrorKind::Content), LlmMetrics::default()),
        };
        outcomes.push(ChatOutcome { prepared: prep, result, metrics });
    }
    outcomes
}

/// Outcome of processing one session this pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOutcome {
    /// Tier decided Skip — cursor advanced, no LLM call.
    Skipped,
    /// LLM ingest succeeded and wrote pages.
    Ingested,
    /// LLM call or op parsing/validation failed — will retry next pass.
    Failed(String),
}

/// Per-session scan detail, collected for diagnostics (`scan --testrun`).
#[derive(Clone)]
pub struct SessionScan {
    pub client: String,
    pub session_id: String,
    pub path: String,
    pub messages: usize,
    pub tier: String,
    pub outcome: SessionOutcome,
}

impl SessionScan {
    pub fn ingested(&self) -> bool {
        self.outcome == SessionOutcome::Ingested
    }
}

pub struct ScanSummary {
    pub sessions: usize,
    pub ingested: usize,
    pub new: usize,
    /// One entry per session touched this pass (which client, how many messages,
    /// decided tier, and whether it was ingested).
    pub scanned: Vec<SessionScan>,
    /// Wiki-relative paths written by ingest this pass (upsert + append targets),
    /// in write order. Distinguishes freshly-generated pages from pre-existing ones.
    pub pages_written: Vec<String>,
}

/// One full pass with injected readers + optional LLM (testable seam).
pub fn run_once_with(
    paths: &Paths,
    settings: &Settings,
    _mk: &MasterKey,
    now_ms: i64,
    readers: Vec<Box<dyn HistoryReader>>,
    llm: Option<Arc<dyn LlmClient>>,
) -> Result<ScanSummary> {
    run_once_inner(paths, settings, _mk, now_ms, readers, llm, None, None, None, None)
}

/// Called after each session is processed, for live progress. Args: the
/// session's scan detail, its 1-based index, and the total session count.
pub type ProgressFn<'a> = dyn Fn(&SessionScan, usize, usize) + 'a;

/// Core one-pass body. `projection_home` overrides where global projections are
/// written; `None` uses the real `$HOME` (production). `scan --testrun` passes a
/// sandbox dir so it never touches real `~/.claude/CLAUDE.md` etc.
fn run_once_inner(
    paths: &Paths,
    settings: &Settings,
    _mk: &MasterKey,
    now_ms: i64,
    readers: Vec<Box<dyn HistoryReader>>,
    llm: Option<Arc<dyn LlmClient>>,
    projection_home: Option<std::path::PathBuf>,
    progress: Option<&ProgressFn>,
    session_filter: Option<&str>,
    session_metrics: Option<&mut Vec<Option<crate::llm::LlmMetrics>>>,
) -> Result<ScanSummary> {
    let mut db = Db::open(&paths.db())?;
    // Crash recovery first.
    crate::wiki::journal::recover_pending(&mut db, paths)?;

    let items = scan_jsonl_once(&db, &readers, settings.scan.quiet_period_secs,
        settings.scan.max_ingest_retries, now_ms, session_filter)?;

    // === 准备段（主线程，占 db）===
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let gate = AimdGate::new(MAX_CONCURRENCY);

    let sessions = items.len();
    let mut ingested = 0;
    let mut pages_written: Vec<String> = Vec::new();

    // prepared 为 Some 表示该 session 进并发池；None 表示已就地处理（Skip/llm=None/prepare 失败）。
    struct Slot { detail: SessionScan, prepared: Option<crate::extractor::ingest::PreparedSession> }
    let mut slots: Vec<Slot> = Vec::with_capacity(items.len());

    for item in items.into_iter() {
        let signals = detect_signals(&item.messages, &settings.extract);
        // Persist BEFORE tiering so cross-session frequency (and this very session)
        // is visible to should_promote. INSERT OR IGNORE => retry never double-counts.
        crate::extractor::signals::persist_signals(
            &db, item.session.client, &item.session.session_id, &signals, now_ms)?;
        // 采集活跃项目：从会话消息的 cwd 向父级找项目根。
        for m in &item.messages {
            if let Some(cwd) = &m.cwd {
                if let Some((root, kind)) = crate::projector::active::find_project_root(std::path::Path::new(cwd)) {
                    crate::projector::active::record_active_project(&db, &root, kind, now_ms)?;
                }
            }
        }
        let mut has_high_freq_negative = false;
        for s in signals.iter().filter(|s| s.kind.is_negative()) {
            if should_promote(&db, s.kind, &s.pattern, s.project.as_deref(), &settings.extract)? {
                has_high_freq_negative = true;
                break;
            }
        }
        let tier = decide_tier(&signals, has_high_freq_negative, &settings.extract);
        let mut detail = SessionScan {
            client: item.session.client.as_str().to_string(),
            session_id: item.session.session_id.clone(),
            path: item.session.path.display().to_string(),
            messages: item.messages.len(),
            tier: format!("{tier:?}"),
            outcome: SessionOutcome::Skipped,
        };
        if matches!(tier, IngestTier::Skip) {
            crate::scanner::cursor::commit_ingest(&db, item.session.client, &item.session.session_id, &item.advanced)?;
            slots.push(Slot { detail, prepared: None });
        } else if llm.is_some() {
            // 准备：per-session 失败 → record_failure + Failed + 继续（不中止 pass）。
            match crate::extractor::ingest::prepare_ingest(
                &db, paths, item, signals, tier, &settings.extract) {
                Ok(prep) => slots.push(Slot { detail, prepared: Some(prep) }),
                Err(e) => {
                    let n = crate::scanner::cursor::record_failure(
                        &db, crate::scanner::ClientId::parse(&detail.client).unwrap(),
                        &detail.session_id, settings.scan.ingest_retry_base_secs, now_ms)?;
                    tracing::warn!("prepare failed for {}:{} ({n}) — {e:#}", detail.client, detail.session_id);
                    detail.outcome = SessionOutcome::Failed(format!("{e:#}"));
                    slots.push(Slot { detail, prepared: None });
                }
            }
        } else {
            // llm=None 且非 Skip：不 prepare、不推进 anchor、不记失败，等后续 pass。
            slots.push(Slot { detail, prepared: None });
        }
    }

    // === 并发段（block_on，只做 chat）===
    let mut run_slot_idx: Vec<usize> = Vec::new();
    let mut to_run: Vec<crate::extractor::ingest::PreparedSession> = Vec::new();
    for (i, slot) in slots.iter_mut().enumerate() {
        if let Some(p) = slot.prepared.take() {
            run_slot_idx.push(i);
            to_run.push(p);
        }
    }
    let outcomes = if to_run.is_empty() {
        Vec::new()
    } else {
        let client = llm.clone().expect("llm present when to_run non-empty");
        rt.block_on(ingest_all(gate.clone(), client, to_run))
    };

    // === 提交段（主线程，占 &mut Db）===
    // per-session metrics 暂存，供 Task 09 的 testrun 回调用；本任务先只驱动 outcome。
    let mut per_session_metrics: Vec<(usize, LlmMetrics)> = Vec::new();
    for (slot_i, outcome) in run_slot_idx.iter().zip(outcomes.into_iter()) {
        let detail = &mut slots[*slot_i].detail;
        let client_id = crate::scanner::ClientId::parse(&detail.client).unwrap();
        match outcome.result {
            Ok(resp) => {
                match crate::extractor::ingest::commit_ingest_result(
                    &mut db, paths, &outcome.prepared, &resp, now_ms) {
                    Ok(written) => {
                        pages_written.extend(written);
                        ingested += 1;
                        detail.outcome = SessionOutcome::Ingested;
                    }
                    Err(e) => {
                        let n = crate::scanner::cursor::record_failure(
                            &db, client_id, &detail.session_id,
                            settings.scan.ingest_retry_base_secs, now_ms)?;
                        tracing::warn!("commit(parse) failed for {}:{} ({n}) — {e:#}", detail.client, detail.session_id);
                        detail.outcome = SessionOutcome::Failed(format!("{e:#}"));
                    }
                }
            }
            Err(_kind) => {
                // Throttled 用尽重排 或 Content 或 panic → record_failure。
                let n = crate::scanner::cursor::record_failure(
                    &db, client_id, &detail.session_id,
                    settings.scan.ingest_retry_base_secs, now_ms)?;
                tracing::warn!("ingest chat failed for {}:{} ({n})", detail.client, detail.session_id);
                detail.outcome = SessionOutcome::Failed("llm call failed".into());
            }
        }
        per_session_metrics.push((*slot_i, outcome.metrics));
    }
    // 按 slot 顺序构建 per-session metrics 向量，写入调用方 sink。
    let mut by_slot: Vec<Option<crate::llm::LlmMetrics>> = (0..slots.len()).map(|_| None).collect();
    for (slot_i, m) in per_session_metrics.into_iter() {
        by_slot[slot_i] = Some(m);
    }
    if let Some(sink) = session_metrics {
        *sink = by_slot;
    }

    // === 进度回调（按 session 顺序）===
    let mut scanned: Vec<SessionScan> = Vec::with_capacity(slots.len());
    for (i, slot) in slots.iter().enumerate() {
        if let Some(cb) = progress {
            cb(&slot.detail, i + 1, sessions);
        }
        scanned.push(slot.detail.clone());
    }

    // 投影 pass：全局 digest + 项目投影 + 超期回收。stale reclaim / reconcile 每轮都做；
    // LLM 提炼/浓缩受 projection_interval_secs 门控。
    {
        let home = projection_home.clone()
            .or_else(|| std::env::var("HOME").ok().map(std::path::PathBuf::from));
        if let Some(home) = home {
            let gate_open = interval_elapsed(&db, "last_projection_ms",
                settings.projector.projection_interval_secs, now_ms)?;
            // 投影 pass 仍同步调用 LLM（Task 11 才 fan-out 并发化）。此处用
            // catch_unwind 兜住其 chat panic，使一次投影 panic 不炸掉整趟 pass，
            // 与并发段「panic 走 record_failure、不中止 pass」的语义保持一致。
            let projected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::projector::run_projection_pass(
                    &db, paths, &home, llm.as_ref().map(|l| &**l as &dyn crate::llm::LlmClient),
                    &settings.projector, gate_open, now_ms)
            }));
            match projected {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::warn!("projection pass failed: {e}"),
                Err(_) => tracing::warn!("projection pass panicked; skipped this round"),
            }
            if gate_open { set_meta_ms(&db, "last_projection_ms", now_ms)?; }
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

    Ok(ScanSummary { sessions, ingested, new: ingested, scanned, pages_written })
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

/// 供 CLI 使用的便利包装：构建真实读取器 + 真实 LLM。
/// boxed client 被包裹在 `WithDefaultModel` 中（plan 05），使得
/// `ingest_session`/`run_lint` 发送的空 `ChatRequest.model` 会从
/// `LlmSettings.model` 中填充。（Plan 04 提供 `impl LlmClient for Box<dyn LlmClient>`。）
pub fn run_once(paths: &Paths, settings: &Settings, mk: &MasterKey, now_ms: i64) -> Result<ScanSummary> {
    let readers = build_home_readers(settings);
    let llm = build_llm(settings, mk);
    run_once_with(paths, settings, mk, now_ms, readers, llm)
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

/// 构建配置的 LLM client。返回 `Arc<dyn LlmClient>` 以便并发段 `spawn_blocking`
/// 捕获（`'static` 共享）。`None` 仅当无法构建 client（如坏 provider）。
fn build_llm(
    settings: &Settings,
    mk: &MasterKey,
) -> Option<Arc<dyn LlmClient>> {
    crate::llm::build_client(&settings.llm, mk).ok().map(|inner| {
        let wrapped = crate::extractor::ingest::WithDefaultModel {
            inner,
            model: settings.llm.model.clone(),
        };
        Arc::new(wrapped) as Arc<dyn LlmClient>
    })
}

/// `scan --testrun`: read REAL machine history via `from_home()` readers, but
/// write everything (db, wiki, logs) under `paths` (a sandbox root) and redirect
/// global projections into `paths.root` so no real `~/.claude/CLAUDE.md`,
/// `~/.codex/AGENTS.md`, etc. are ever touched.
/// Also returns [`LlmMetrics`] (call count, tokens, wall-clock) so the CLI can
/// report LLM cost — the metering wrapper only lives on the testrun path.
/// `progress` fires once per session (live), receiving the session detail, its
/// 1-based index, the total, and the LLM cost *incurred by that session* (delta
/// against the running metered total).
pub fn run_once_testrun(
    paths: &Paths, settings: &Settings, mk: &MasterKey, now_ms: i64,
    progress: Option<&TestrunProgressFn>,
    session_filter: Option<&str>,
) -> Result<(ScanSummary, crate::llm::LlmMetrics)> {
    let readers = build_home_readers(settings);
    // concrete 句柄用于最终 snapshot；clone coerce 成 trait object 传入编排。
    let metered = crate::llm::build_client(&settings.llm, mk).ok().map(|inner| {
        std::sync::Arc::new(crate::llm::MeteredLlm::new(crate::extractor::ingest::WithDefaultModel {
            inner, model: settings.llm.model.clone(),
        }))
    });
    let client: Option<Arc<dyn crate::llm::LlmClient>> =
        metered.clone().map(|m| m as Arc<dyn crate::llm::LlmClient>);
    let projection_home = paths.root.join("projected");

    // 收集 per-session 精确 metrics，跑完后按顺序触发 testrun 回调。
    let mut sink: Vec<Option<crate::llm::LlmMetrics>> = Vec::new();
    let summary = run_once_inner(paths, settings, mk, now_ms, readers,
        client, Some(projection_home), None, session_filter, Some(&mut sink))?;

    if let Some(emit) = progress {
        for (i, scan) in summary.scanned.iter().enumerate() {
            let m = sink.get(i).and_then(|o| o.clone()).unwrap_or_default();
            emit(scan, i + 1, summary.scanned.len(), &m);
        }
    }
    let metrics = metered.map(|m| m.snapshot()).unwrap_or_default();
    Ok((summary, metrics))
}

/// Testrun-only progress callback: session detail, 1-based index, total, and
/// the LLM cost attributable to this session.
pub type TestrunProgressFn<'a> = dyn Fn(&SessionScan, usize, usize, &crate::llm::LlmMetrics) + 'a;

/// The resident loop: spawn the web server, then scan on an interval, with an
/// interval-gated lint pass. `foreground` only affects how logging was
/// initialized (caller decides); the loop is identical.
pub async fn run_daemon(paths: Paths, settings: Settings, _foreground: bool) -> Result<()> {
    let mk = MasterKey::load_or_create(&paths.master_key())?;
    crate::wiki::init_wiki(&paths)?;

    let runtime = crate::web::WebRuntime::new(settings);

    // Web server on its own task, sharing the runtime handle.
    {
        let wp = Paths::new(paths.root.clone());
        let rt = runtime.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::web::server::serve(wp, rt).await {
                tracing::error!("web server stopped: {e}");
            }
        });
    }

    loop {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let interval = Duration::from_secs(
            runtime.settings_snapshot().scan.interval_secs.max(1));

        runtime.scan_in_progress.store(true, std::sync::atomic::Ordering::SeqCst);
        let pass = {
            let paths = Paths::new(paths.root.clone());
            let settings = runtime.settings_snapshot(); // per-round snapshot
            let mk = mk.clone();
            tokio::task::spawn_blocking(move || {
                let scan = run_once(&paths, &settings, &mk, now_ms);
                let lint = run_lint_pass(&paths, &settings, &mk, now_ms);
                (scan, lint)
            })
            .await
        };
        runtime.scan_in_progress.store(false, std::sync::atomic::Ordering::SeqCst);
        match pass {
            Ok((scan, lint)) => {
                match scan {
                    Ok(s) => tracing::info!("scan pass: {} sessions, {} ingested", s.sessions, s.ingested),
                    Err(e) => tracing::error!("scan pass failed: {e}"),
                }
                if let Err(e) = lint { tracing::error!("lint pass failed: {e}"); }
            }
            Err(e) => tracing::error!("scan task panicked: {e}"),
        }
        // Wake on interval OR manual trigger, whichever first.
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = runtime.scan_notify.notified() => {
                tracing::info!("manual scan trigger received");
            }
        }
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
    let llm = build_llm(settings, mk);
    let n = crate::lint::run_lint(
        &mut db, paths,
        llm.as_ref().map(|l| &**l as &dyn crate::llm::LlmClient),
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
                content: "[{\"op\":\"append\",\"path\":\"log.md\",\"content\":\"## ingested\"}]".into(),
                ..Default::default()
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
        let llm: Arc<dyn LlmClient> = Arc::new(FakeLlm);
        let summary = run_once_with(&paths, &settings, &mk, 9_000_000_000_000,
            vec![Box::new(crate::scanner::claude_code::ClaudeCodeReader::new(tmp.path().join("claude/projects")))],
            Some(llm)).unwrap();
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
        let llm: Arc<dyn LlmClient> = Arc::new(FakeLlm);
        let result = run_once_with(&paths, &settings, &mk, 9_000_000_000_000,
            vec![Box::new(crate::scanner::claude_code::ClaudeCodeReader::new(tmp.path().join("claude/projects")))],
            Some(llm));
        assert!(result.is_ok(), "run_once_with with promoted signal must not error: {:?}", result.err());
    }

    #[test]
    fn current_session_counts_toward_its_own_promotion() {
        use crate::extractor::signals::{persist_signals, Signal, SignalKind};
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        crate::wiki::init_wiki(&paths).unwrap();
        let mk = MasterKey::load_or_create(&paths.master_key()).unwrap();
        let db = Db::open(&paths.db()).unwrap();
        let sig = Signal { kind: SignalKind::Rejection, pattern: "wrong approach".into(),
            project: Some("/p".into()), evidence: "e".into() };
        // 只 seed 2 个历史会话（阈值 3）——单靠历史不够升格。
        for i in 0..2u64 {
            persist_signals(&db, crate::scanner::ClientId::ClaudeCode,
                &format!("seed-{i}"), std::slice::from_ref(&sig), i as i64).unwrap();
        }
        drop(db);
        let croot = tmp.path().join("claude/projects/-p");
        std::fs::create_dir_all(&croot).unwrap();
        let mut f = std::fs::File::create(croot.join("s.jsonl")).unwrap();
        writeln!(f, r#"{{"type":"user","sessionId":"s","timestamp":"2020-01-01T00:00:00Z","cwd":"/p","message":{{"role":"user","content":"不对, wrong approach"}}}}"#).unwrap();
        let settings = Settings::default();
        let llm: Arc<dyn LlmClient> = Arc::new(FakeLlm);
        let r = run_once_with(&paths, &settings, &mk, 9_000_000_000_000,
            vec![Box::new(crate::scanner::claude_code::ClaudeCodeReader::new(tmp.path().join("claude/projects")))],
            Some(llm));
        assert!(r.is_ok(), "current session persist-before-tiering makes freq reach threshold: {:?}", r.err());
    }

    #[test]
    fn scan_collects_active_project_from_cwd() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        crate::wiki::init_wiki(&paths).unwrap();
        let mk = MasterKey::load_or_create(&paths.master_key()).unwrap();
        // 造一个真实项目根，会话 cwd 指向其子目录。
        let proj = tmp.path().join("myproj");
        std::fs::create_dir_all(proj.join("src")).unwrap();
        std::fs::write(proj.join("Cargo.toml"), "[package]").unwrap();
        let croot = tmp.path().join("claude/projects/-p");
        std::fs::create_dir_all(&croot).unwrap();
        let mut f = std::fs::File::create(croot.join("s.jsonl")).unwrap();
        let cwd = proj.join("src");
        writeln!(f, r#"{{"type":"user","sessionId":"s","timestamp":"2020-01-01T00:00:00Z","cwd":"{}","message":{{"role":"user","content":"hi"}}}}"#, cwd.display()).unwrap();
        let settings = Settings::default();
        let llm: Arc<dyn LlmClient> = Arc::new(FakeLlm);
        run_once_with(&paths, &settings, &mk, 9_000_000_000_000,
            vec![Box::new(crate::scanner::claude_code::ClaudeCodeReader::new(tmp.path().join("claude/projects")))],
            Some(llm)).unwrap();
        let db = Db::open(&paths.db()).unwrap();
        let root: String = db.conn().query_row(
            "SELECT root FROM active_projects LIMIT 1", [], |r| r.get(0)).unwrap();
        assert_eq!(std::path::PathBuf::from(root), std::fs::canonicalize(&proj).unwrap(),
            "cwd subdir walked up to project root");
    }

    // 一个按调用序返回不同结果的 LLM：前 N 次 Throttled，之后成功。
    struct ThrottleThenOk { throttle_times: std::sync::Mutex<usize> }
    impl LlmClient for ThrottleThenOk {
        fn chat(&self, _r: &ChatRequest) -> anyhow::Result<ChatResponse> {
            let mut n = self.throttle_times.lock().unwrap();
            if *n > 0 { *n -= 1; return Err(crate::llm::LlmError::throttled("429").into()); }
            Ok(ChatResponse {
                content: "[{\"op\":\"append\",\"path\":\"log.md\",\"content\":\"## ok\"}]".into(),
                ..Default::default()
            })
        }
    }

    #[test]
    fn throttled_session_requeues_and_eventually_ingests() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        crate::wiki::init_wiki(&paths).unwrap();
        let mk = MasterKey::load_or_create(&paths.master_key()).unwrap();
        let croot = tmp.path().join("claude/projects/-p");
        std::fs::create_dir_all(&croot).unwrap();
        let mut f = std::fs::File::create(croot.join("s.jsonl")).unwrap();
        for _ in 0..4 {
            writeln!(f, r#"{{"type":"assistant","sessionId":"s","timestamp":"2020-01-01T00:00:00Z","cwd":"/p","message":{{"role":"assistant","content":[{{"type":"tool_use","name":"bash","input":{{"cmd":"ls"}}}}]}}}}"#).unwrap();
        }
        let settings = Settings::default();
        let llm: std::sync::Arc<dyn LlmClient> =
            std::sync::Arc::new(ThrottleThenOk { throttle_times: std::sync::Mutex::new(2) });
        let summary = run_once_with(&paths, &settings, &mk, 9_000_000_000_000,
            vec![Box::new(crate::scanner::claude_code::ClaudeCodeReader::new(tmp.path().join("claude/projects")))],
            Some(llm)).unwrap();
        // 2 次限流后第 3 次成功 → 最终 ingested
        assert_eq!(summary.ingested, 1, "限流重排后最终成功");
        let log = std::fs::read_to_string(paths.wiki_dir().join("log.md")).unwrap();
        assert!(log.contains("ok"));
    }

    // 总是 Throttled：超过 MAX_THROTTLE_REQUEUE 后转 record_failure，不 ingest。
    struct AlwaysThrottle;
    impl LlmClient for AlwaysThrottle {
        fn chat(&self, _r: &ChatRequest) -> anyhow::Result<ChatResponse> {
            Err(crate::llm::LlmError::throttled("429").into())
        }
    }

    #[test]
    fn persistent_throttle_gives_up_and_records_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        crate::wiki::init_wiki(&paths).unwrap();
        let mk = MasterKey::load_or_create(&paths.master_key()).unwrap();
        let croot = tmp.path().join("claude/projects/-p");
        std::fs::create_dir_all(&croot).unwrap();
        let mut f = std::fs::File::create(croot.join("s.jsonl")).unwrap();
        for _ in 0..4 {
            writeln!(f, r#"{{"type":"assistant","sessionId":"s","timestamp":"2020-01-01T00:00:00Z","cwd":"/p","message":{{"role":"assistant","content":[{{"type":"tool_use","name":"bash","input":{{"cmd":"ls"}}}}]}}}}"#).unwrap();
        }
        let settings = Settings::default();
        let llm: std::sync::Arc<dyn LlmClient> = std::sync::Arc::new(AlwaysThrottle);
        let summary = run_once_with(&paths, &settings, &mk, 9_000_000_000_000,
            vec![Box::new(crate::scanner::claude_code::ClaudeCodeReader::new(tmp.path().join("claude/projects")))],
            Some(llm)).unwrap();
        assert_eq!(summary.ingested, 0);
        // 记录了失败计数（进入 backoff）
        let retry = crate::scanner::cursor::load_retry(
            &crate::db::Db::open(&paths.db()).unwrap(),
            crate::scanner::ClientId::ClaudeCode, "s").unwrap();
        assert!(retry.fail_count >= 1, "持续限流最终 record_failure");
    }

    struct PanicLlm;
    impl LlmClient for PanicLlm {
        fn chat(&self, _r: &ChatRequest) -> anyhow::Result<ChatResponse> {
            panic!("simulated chat panic");
        }
    }

    #[test]
    fn chat_panic_records_failure_and_does_not_abort_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        crate::wiki::init_wiki(&paths).unwrap();
        let mk = MasterKey::load_or_create(&paths.master_key()).unwrap();
        let croot = tmp.path().join("claude/projects/-p");
        std::fs::create_dir_all(&croot).unwrap();
        let mut f = std::fs::File::create(croot.join("s.jsonl")).unwrap();
        for _ in 0..4 {
            writeln!(f, r#"{{"type":"assistant","sessionId":"s","timestamp":"2020-01-01T00:00:00Z","cwd":"/p","message":{{"role":"assistant","content":[{{"type":"tool_use","name":"bash","input":{{"cmd":"ls"}}}}]}}}}"#).unwrap();
        }
        let settings = Settings::default();
        let llm: std::sync::Arc<dyn LlmClient> = std::sync::Arc::new(PanicLlm);
        // pass 不应 panic 逃逸；该 session 记为 Failed 且 record_failure。
        let summary = run_once_with(&paths, &settings, &mk, 9_000_000_000_000,
            vec![Box::new(crate::scanner::claude_code::ClaudeCodeReader::new(tmp.path().join("claude/projects")))],
            Some(llm)).unwrap();
        assert_eq!(summary.ingested, 0);
        let retry = crate::scanner::cursor::load_retry(
            &crate::db::Db::open(&paths.db()).unwrap(),
            crate::scanner::ClientId::ClaudeCode, "s").unwrap();
        assert!(retry.fail_count >= 1, "panic 也走 record_failure（不绕过 backoff）");
    }

    #[test]
    fn testrun_per_session_metrics_aggregate_attempts() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        crate::wiki::init_wiki(&paths).unwrap();
        let mk = MasterKey::load_or_create(&paths.master_key()).unwrap();
        let croot = tmp.path().join("claude/projects/-p");
        std::fs::create_dir_all(&croot).unwrap();
        let mut f = std::fs::File::create(croot.join("s.jsonl")).unwrap();
        for _ in 0..4 {
            writeln!(f, r#"{{"type":"assistant","sessionId":"s","timestamp":"2020-01-01T00:00:00Z","cwd":"/p","message":{{"role":"assistant","content":[{{"type":"tool_use","name":"bash","input":{{"cmd":"ls"}}}}]}}}}"#).unwrap();
        }
        let settings = Settings::default();
        let llm: std::sync::Arc<dyn LlmClient> =
            std::sync::Arc::new(ThrottleThenOk { throttle_times: std::sync::Mutex::new(1) });
        let mut sink: Vec<Option<crate::llm::LlmMetrics>> = Vec::new();
        let readers: Vec<Box<dyn crate::scanner::HistoryReader>> =
            vec![Box::new(crate::scanner::claude_code::ClaudeCodeReader::new(tmp.path().join("claude/projects")))];
        run_once_inner(&paths, &settings, &mk, 9_000_000_000_000, readers,
            Some(llm), None, None, None, Some(&mut sink)).unwrap();
        // 该 session：1 次限流 + 1 次成功 = 2 calls。
        let m = sink.iter().flatten().find(|m| m.calls > 0).expect("has metrics");
        assert_eq!(m.calls, 2, "限流 1 次 + 成功 1 次 = 2 次 attempt");
    }
}
