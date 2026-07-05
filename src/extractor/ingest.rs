//! Extractor phase two: LLM ingest of one complete session into the wiki
//! (design doc lines 384–426). The LLM sees the redacted transcript, the
//! phase-one signals (negative ones flagged), the current index, and the
//! schema conventions; it returns structured JSON file operations that the
//! daemon validates and executes under the file_ops journal.
use crate::config::ExtractSettings;
use crate::db::Db;
use crate::extractor::overlap::{parse_overlap, Overlap};
use crate::extractor::signals::{should_promote, Signal};
use crate::extractor::tiering::IngestTier;
use crate::llm::{ChatMessage, ChatRequest, ChatResponse, LlmClient};
use crate::paths::Paths;
use crate::redact::redact;
use crate::scanner::run::ScanItem;
use crate::scanner::{cursor, ClientId, Message};
use crate::wiki::{self, journal, FileOp};
use anyhow::{anyhow, Context, Result};

/// Per-message character budget in the prompt (claude-mem style truncation,
/// design doc line 466, scaled down for a single-session transcript).
const MAX_FIELD_CHARS: usize = 4_000;

/// Keep head 60% + tail 30% with an elision marker when `s` exceeds
/// `max_chars` — errors usually live at the ends of long tool output.
pub fn truncate_field(s: &str, max_chars: usize) -> String {
    let total = s.chars().count();
    if total <= max_chars {
        return s.to_string();
    }
    let head_len = max_chars * 6 / 10;
    let tail_len = max_chars * 3 / 10;
    let head: String = s.chars().take(head_len).collect();
    let tail: String = {
        let rev: Vec<char> = s.chars().rev().take(tail_len).collect();
        rev.into_iter().rev().collect()
    };
    format!("{head}\n[... elided ...]\n{tail}")
}

/// The structured-output contract appended to every ingest prompt. Mirrors
/// the design doc ops example (lines 403–409) plus the overlap protocol
/// (lines 430–438).
const OUTPUT_CONTRACT: &str = r###"
## Output contract
Respond with ONLY a JSON array of file operations, nothing else:
[
  {"op": "upsert", "path": "pitfalls/example.md", "tier": "episodic", "content": "...", "overlap": "low"},
  {"op": "append", "path": "index.md", "content": "- [example](pitfalls/example.md) one-line gist"},
  {"op": "append", "path": "log.md", "content": "## ingest | pages touched, one line"}
]
Rules:
- `tier` is one of episodic|semantic|procedural (default episodic).
- Overlap protocol (five dimensions: problem statement / root cause /
  solution / files involved / prevention rule):
  - high (4-5 dims match an existing page): set "overlap": "high" and
    "target_path" to that page's path; put the MERGED full body in content
    (update in place, keep the original path, do not create a new page).
  - moderate (2-3 dims): create the new page with "overlap": "moderate" and
    mention the overlapping page in the content (lint will consider merging).
  - low (0-1 dims): "overlap": "low".
- Paths are relative to the wiki root. Never use "..", absolute paths, or
  paths outside the wiki.
- Always append one index.md line per new page and one log.md entry per batch.
"###;

/// Extra instructions for a Light-tier ingest (design doc line 379).
pub const LIGHT_INSTRUCTIONS: &str = "\n## Depth: LIGHT\n\
Produce at most one source-summary page upsert plus index.md/log.md appends.\n\
Skip overlap analysis and cross-page updates.\n";

/// Extra instructions for a Full-tier ingest (design doc line 380).
pub const FULL_INSTRUCTIONS: &str = "\n## Depth: FULL\n\
Do the complete job: overlap detection against existing pages, multi-page\n\
updates, pitfall pages for negative signals, and cross-links between pages.\n";

/// Build the redacted ingest prompt: schema conventions + current index +
/// annotated phase-one signals + normalized transcript + output contract.
/// EVERY session-derived string passes through `redact` before inclusion
/// (design doc lines 388–392).
pub fn build_ingest_prompt(
    messages: &[Message],
    signals: &[Signal],
    index_md: &str,
    schema_md: &str,
) -> String {
    let mut p = String::new();
    p.push_str(
        "You maintain a personal engineering wiki distilled from AI coding sessions.\n\
         Extract durable experience using this skeleton: Context / Key Exchanges /\n\
         Decisions Made / Lessons Learned / Action Items. Skip routine tool calls\n\
         and trivial exchanges.\n\n",
    );
    p.push_str("## Wiki maintenance conventions (schema.md)\n");
    p.push_str(schema_md);
    p.push_str("\n## Current wiki index (index.md)\n");
    p.push_str(index_md);
    p.push_str("\n## Phase-one signals (pre-annotated priorities)\n");
    for s in signals {
        let neg = if s.kind.is_negative() {
            " [NEGATIVE — prioritize as a pitfall]"
        } else {
            ""
        };
        p.push_str(&format!(
            "- {}{}: pattern={} evidence={}\n",
            s.kind.as_str(),
            neg,
            redact(&s.pattern),
            redact(&truncate_field(&s.evidence, 400)),
        ));
    }
    p.push_str("\n## Session transcript (normalized, redacted)\n");
    for m in messages {
        p.push_str(&format!(
            "[{:?}] {}\n",
            m.role,
            redact(&truncate_field(&m.text, MAX_FIELD_CHARS))
        ));
        if let Some(tu) = &m.tool_use {
            p.push_str(&format!(
                "  tool_use {}: {}\n",
                tu.name,
                redact(&truncate_field(&tu.input, MAX_FIELD_CHARS))
            ));
        }
        if let Some(tr) = &m.tool_result {
            p.push_str(&format!(
                "  tool_result (error={}): {}\n",
                tr.is_error,
                redact(&truncate_field(&tr.output, MAX_FIELD_CHARS))
            ));
        }
    }
    p.push_str(OUTPUT_CONTRACT);
    p
}

/// Parse the LLM reply into ops. Tolerates prose/code fences around the JSON
/// by slicing from the first `[` to the last `]`; the array itself must
/// deserialize strictly into `Vec<FileOp>`.
pub fn parse_ops(llm_json: &str) -> Result<Vec<FileOp>> {
    let start = llm_json
        .find('[')
        .ok_or_else(|| anyhow!("LLM reply contains no JSON array"))?;
    let end = llm_json
        .rfind(']')
        .ok_or_else(|| anyhow!("LLM reply contains no closing bracket"))?;
    if end < start {
        return Err(anyhow!("LLM reply brackets are malformed"));
    }
    serde_json::from_str::<Vec<FileOp>>(&llm_json[start..=end])
        .context("LLM ops JSON did not parse into file operations")
}

/// Provenance line written into page frontmatter `sources` and used in
/// log.md: `client:session:range` (design doc lines 81–83).
pub fn source_line(client: ClientId, session_id: &str, range: (i64, i64)) -> String {
    format!("{}:{}:{}-{}", client.as_str(), session_id, range.0, range.1)
}

/// Daemon-side promotion guarantee (design doc lines 368, 380): when any
/// negative signal of this session is cross-session frequent, every pitfall
/// page written by this batch is forced to `tier: procedural` (decay-exempt)
/// regardless of what tier the LLM chose.
pub fn enforce_pitfall_promotion(ops: &mut [FileOp], has_promoted_negative: bool) {
    if !has_promoted_negative {
        return;
    }
    for op in ops.iter_mut() {
        if let FileOp::Upsert { path, tier, .. } = op {
            if path.starts_with("pitfalls/") {
                *tier = "procedural".to_string();
            }
        }
    }
}

/// Turn raw LLM ops into journal-ready ops:
/// - high-overlap upserts are redirected to `target_path` (in-place update,
///   design doc lines 434, 438); moderate/low keep their own path;
/// - every path is validated against the wiki root;
/// - upsert bodies are wrapped with rendered frontmatter (tier + merged
///   sources), so `ops_json` in the journal holds the FINAL file bytes and
///   crash replay is byte-identical.
pub fn finalize_ops(paths: &Paths, ops: Vec<FileOp>, source: &str) -> Result<Vec<FileOp>> {
    let wiki = paths.wiki_dir();
    let mut out = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            FileOp::Upsert { path, tier, content, overlap, target_path } => {
                let rel = if parse_overlap(&overlap) == Overlap::High {
                    target_path.clone().unwrap_or(path)
                } else {
                    path
                };
                let abs = wiki::validate_wiki_path(&wiki, &rel)?;
                let existing = std::fs::read_to_string(&abs).ok();
                let existing_sources = existing.as_deref().map(wiki::parse_sources).unwrap_or_default();
                let sources = wiki::merge_sources(&existing_sources, &[source.to_string()]);
                let full = wiki::render_page(&tier, &sources, &content);
                out.push(FileOp::Upsert {
                    path: rel,
                    tier,
                    content: full,
                    overlap,
                    target_path: None,
                });
            }
            FileOp::Append { path, content } => {
                wiki::validate_wiki_path(&wiki, &path)?;
                out.push(FileOp::Append { path, content });
            }
        }
    }
    Ok(out)
}

/// Full ingest for one complete session at the decided tier. Skip = advance
/// the cursor only (zero tokens, design doc line 378). Light/Full = redacted
/// prompt -> LLM ops -> promotion enforcement -> finalize -> journal commit
/// (which atomically advances the ingest anchor). FTS reindex of the written
/// pages is the daemon's follow-up (plans 06+), not done here.
#[allow(clippy::too_many_arguments)]
pub fn ingest_session(
    db: &mut Db,
    paths: &Paths,
    llm: &dyn LlmClient,
    item: &ScanItem,
    signals: &[Signal],
    tier: IngestTier,
    extract: &ExtractSettings,
    now_ms: i64,
) -> Result<()> {
    let client = item.session.client;
    let session_id = item.session.session_id.clone();

    if tier == IngestTier::Skip {
        return cursor::commit_ingest(&*db, client, &session_id, &item.advanced);
    }

    wiki::init_wiki(paths)?;
    let old = cursor::load(&*db, client, &session_id)?;
    // Ingest range for the deterministic op_id and provenance line. Byte-offset
    // clients use last_byte_offset; seq-cursor clients (opencode) keep offset
    // at 0 and use last_rowid — max() picks whichever the client advances, so
    // successive batches of the same session never collide on op_id.
    let range = (
        old.last_byte_offset.max(old.last_rowid),
        item.advanced.last_byte_offset.max(item.advanced.last_rowid),
    );
    let op_id = journal::op_id_for_ingest(client, &session_id, range);

    let index_md = std::fs::read_to_string(paths.wiki_dir().join("index.md"))?;
    let schema_md = std::fs::read_to_string(paths.wiki_dir().join("schema.md"))?;
    let mut prompt = build_ingest_prompt(&item.messages, signals, &index_md, &schema_md);
    prompt.push_str(match tier {
        IngestTier::Light => LIGHT_INSTRUCTIONS,
        _ => FULL_INSTRUCTIONS,
    });

    let resp = llm.chat(&ChatRequest {
        // Left empty on purpose: the daemon (M14) wraps its configured client
        // in `WithDefaultModel`, which fills this from `LlmSettings.model`.
        model: String::new(),
        messages: vec![ChatMessage { role: "user".into(), content: prompt }],
    })?;
    let mut ops = parse_ops(&resp.content)?;

    let mut has_promoted = false;
    for s in signals.iter().filter(|s| s.kind.is_negative()) {
        if should_promote(&*db, s.kind, &s.pattern, s.project.as_deref(), extract)? {
            has_promoted = true;
            break;
        }
    }
    enforce_pitfall_promotion(&mut ops, has_promoted);

    let source = source_line(client, &session_id, range);
    let ops = finalize_ops(paths, ops, &source)?;
    journal::commit_file_ops(
        db,
        paths,
        &op_id,
        "ingest",
        &ops,
        Some((client, session_id, item.advanced.clone())),
        now_ms,
    )
}

/// Adapter for M14: wraps a configured client and fills `ChatRequest.model`
/// from `LlmSettings.model` when the caller (e.g. `ingest_session`) leaves it
/// empty. Keeps `ingest_session`'s signature free of config plumbing.
pub struct WithDefaultModel<C: LlmClient> {
    pub inner: C,
    pub model: String,
}

impl<C: LlmClient> LlmClient for WithDefaultModel<C> {
    fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
        if req.model.is_empty() {
            let filled = ChatRequest {
                model: self.model.clone(),
                messages: req.messages.clone(),
            };
            self.inner.chat(&filled)
        } else {
            self.inner.chat(req)
        }
    }
}

#[cfg(test)]
mod parse_tests {
    use super::*;
    use crate::wiki::FileOp;

    #[test]
    fn parses_design_doc_example() {
        let json = r###"[
          {"op": "upsert", "path": "pitfalls/npm-peer-dep-conflict.md", "tier": "episodic", "content": "..."},
          {"op": "append", "path": "index.md", "content": "- [npm peer dep](pitfalls/npm-peer-dep-conflict.md)"},
          {"op": "append", "path": "log.md", "content": "## ingest"}
        ]"###;
        let ops = parse_ops(json).unwrap();
        assert_eq!(ops.len(), 3);
        assert!(matches!(&ops[0], FileOp::Upsert { tier, .. } if tier == "episodic"));
        assert!(matches!(&ops[1], FileOp::Append { path, .. } if path == "index.md"));
    }

    #[test]
    fn strips_code_fences_and_prose_around_the_array() {
        let reply = "Here are the operations:\n```json\n[{\"op\":\"append\",\"path\":\"log.md\",\"content\":\"x\"}]\n```\nDone.";
        let ops = parse_ops(reply).unwrap();
        assert_eq!(ops.len(), 1);
    }

    #[test]
    fn upsert_overlap_and_target_path_parse() {
        let json = r#"[{"op":"upsert","path":"pitfalls/new.md","content":"c",
                        "overlap":"high","target_path":"pitfalls/existing.md"}]"#;
        let ops = parse_ops(json).unwrap();
        match &ops[0] {
            FileOp::Upsert { overlap, target_path, .. } => {
                assert_eq!(overlap, "high");
                assert_eq!(target_path.as_deref(), Some("pitfalls/existing.md"));
            }
            other => panic!("expected upsert, got {other:?}"),
        }
    }

    #[test]
    fn rejects_reply_without_json_array() {
        assert!(parse_ops("I could not produce operations.").is_err());
        assert!(parse_ops("{\"op\":\"append\"}").is_err(), "bare object is not a batch");
    }
}

#[cfg(test)]
mod prompt_tests {
    use super::*;
    use crate::extractor::signals::{Signal, SignalKind};
    use crate::scanner::{Message, Role};

    fn msg(text: &str) -> Message {
        Message {
            role: Role::User,
            text: text.to_string(),
            timestamp_ms: 1,
            tool_use: None,
            tool_result: None,
            cwd: Some("/proj".into()),
        }
    }

    #[test]
    fn prompt_redacts_secrets_in_transcript_and_evidence() {
        let messages = vec![msg("my key is sk-abcDEF012345678901234567890123 ok")];
        let signals = vec![Signal {
            kind: SignalKind::Rejection,
            pattern: "wrong file".into(),
            project: Some("/proj".into()),
            evidence: "password=hunter2 was leaked".into(),
        }];
        let p = build_ingest_prompt(&messages, &signals, "# idx", "# schema");
        assert!(!p.contains("sk-abcDEF012345678901234567890123"));
        assert!(!p.contains("hunter2"));
        assert!(p.contains("***REDACTED***"));
    }

    #[test]
    fn prompt_embeds_index_schema_signals_and_output_contract() {
        let signals = vec![Signal {
            kind: SignalKind::Rejection,
            pattern: "wrong file".into(),
            project: None,
            evidence: "e".into(),
        }];
        let p = build_ingest_prompt(&[msg("hello")], &signals, "# THE-INDEX", "# THE-SCHEMA");
        assert!(p.contains("THE-INDEX"));
        assert!(p.contains("THE-SCHEMA"));
        assert!(p.contains("rejection"), "signal kind listed");
        assert!(p.contains("NEGATIVE"), "negative signals flagged for priority");
        assert!(p.contains("Key Exchanges"), "compiler 5-field skeleton present");
        assert!(p.contains("\"op\""), "structured output contract present");
        assert!(p.contains("target_path"), "overlap protocol in contract");
    }

    #[test]
    fn truncate_field_keeps_head_and_tail_with_marker() {
        let long = "a".repeat(600) + &"z".repeat(600);
        let t = truncate_field(&long, 100);
        assert!(t.starts_with("aaaa"));
        assert!(t.ends_with("zzzz"));
        assert!(t.contains("[... elided ...]"));
        let short = "short text";
        assert_eq!(truncate_field(short, 100), short);
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use crate::db::Db;
    use crate::extractor::signals::{persist_signals, Signal, SignalKind};
    use crate::scanner::run::ScanItem;
    use crate::scanner::{ClientId, Cursor, Message, Role, SessionRef, SessionState};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tempfile::tempdir;

    struct FakeLlm {
        canned: String,
        called: AtomicBool,
    }
    impl crate::llm::LlmClient for FakeLlm {
        fn chat(&self, _req: &crate::llm::ChatRequest) -> anyhow::Result<crate::llm::ChatResponse> {
            self.called.store(true, Ordering::SeqCst);
            Ok(crate::llm::ChatResponse { content: self.canned.clone() })
        }
    }

    struct PanicLlm;
    impl crate::llm::LlmClient for PanicLlm {
        fn chat(&self, _req: &crate::llm::ChatRequest) -> anyhow::Result<crate::llm::ChatResponse> {
            panic!("LLM must not be called for Skip tier");
        }
    }

    fn setup() -> (tempfile::TempDir, crate::paths::Paths, Db) {
        let tmp = tempdir().unwrap();
        let paths = crate::paths::Paths::new(tmp.path().to_path_buf());
        paths.ensure_layout().unwrap();
        (tmp, paths, Db::open_in_memory().unwrap())
    }

    fn scan_item(session_id: &str) -> ScanItem {
        let advanced = Cursor { last_byte_offset: 2048, file_size: 2048, mtime: 1_000, ..Default::default() };
        ScanItem {
            session: SessionRef {
                client: ClientId::ClaudeCode,
                session_id: session_id.to_string(),
                path: std::path::PathBuf::from("/dev/null"),
            },
            messages: vec![Message {
                role: Role::User,
                text: "npm install failed with peer dep conflict".into(),
                timestamp_ms: 1,
                tool_use: None,
                tool_result: None,
                cwd: Some("/proj".into()),
            }],
            advanced,
            state: SessionState::Complete,
        }
    }

    const CANNED_OPS: &str = r###"[
      {"op":"upsert","path":"pitfalls/npm-peer-dep.md","tier":"episodic",
       "content":"# npm peer dep conflict\n\nUse --legacy-peer-deps.","overlap":"low"},
      {"op":"append","path":"index.md","content":"- [npm peer dep](pitfalls/npm-peer-dep.md)"},
      {"op":"append","path":"log.md","content":"## ingest claude_code s1 0-2048"}
    ]"###;

    #[test]
    fn skip_tier_commits_cursor_without_llm_or_files() {
        let (_tmp, paths, mut db) = setup();
        let item = scan_item("s-skip");
        ingest_session(&mut db, &paths, &PanicLlm, &item, &[], IngestTier::Skip, &ExtractSettings::default(), 1_000).unwrap();
        let cur = cursor::load(&db, ClientId::ClaudeCode, "s-skip").unwrap();
        assert!(cur.ingested);
        assert_eq!(cur.last_byte_offset, 2048);
        assert!(!paths.wiki_dir().join("index.md").exists(), "skip writes nothing");
    }

    #[test]
    fn full_ingest_writes_pages_frontmatter_cursor_and_journal() {
        let (_tmp, paths, mut db) = setup();
        let llm = FakeLlm { canned: CANNED_OPS.to_string(), called: AtomicBool::new(false) };
        let item = scan_item("s1");
        ingest_session(&mut db, &paths, &llm, &item, &[], IngestTier::Full, &ExtractSettings::default(), 1_000).unwrap();
        assert!(llm.called.load(Ordering::SeqCst));

        let page = std::fs::read_to_string(paths.wiki_dir().join("pitfalls/npm-peer-dep.md")).unwrap();
        assert_eq!(crate::wiki::parse_tier(&page).as_deref(), Some("episodic"));
        assert_eq!(crate::wiki::parse_sources(&page), vec!["claude_code:s1:0-2048".to_string()]);
        assert!(page.contains("--legacy-peer-deps"));

        let index = std::fs::read_to_string(paths.wiki_dir().join("index.md")).unwrap();
        assert!(index.contains("- [npm peer dep](pitfalls/npm-peer-dep.md)"));

        let cur = cursor::load(&db, ClientId::ClaudeCode, "s1").unwrap();
        assert!(cur.ingested);
        assert_eq!(cur.last_byte_offset, 2048);

        let op_id = journal::op_id_for_ingest(ClientId::ClaudeCode, "s1", (0, 2048));
        let state: String = db.conn()
            .query_row("SELECT state FROM file_ops_journal WHERE op_id=?1", [&op_id], |r| r.get(0))
            .unwrap();
        assert_eq!(state, "committed");
    }

    #[test]
    fn promoted_negative_signal_forces_procedural_pitfall_tier() {
        let (_tmp, paths, mut db) = setup();
        let sig = Signal {
            kind: SignalKind::Rejection,
            pattern: "edited wrong file".into(),
            project: Some("/proj".into()),
            evidence: "e".into(),
        };
        // Cross-session frequency >= negative_signal_promote_threshold (3).
        for (sid, ts) in [("a", 1), ("b", 2), ("c", 3)] {
            persist_signals(&db, ClientId::ClaudeCode, sid, std::slice::from_ref(&sig), ts).unwrap();
        }
        let llm = FakeLlm { canned: CANNED_OPS.to_string(), called: AtomicBool::new(false) };
        let item = scan_item("s2");
        ingest_session(&mut db, &paths, &llm, &item, &[sig], IngestTier::Full, &ExtractSettings::default(), 1_000).unwrap();
        let page = std::fs::read_to_string(paths.wiki_dir().join("pitfalls/npm-peer-dep.md")).unwrap();
        assert_eq!(
            crate::wiki::parse_tier(&page).as_deref(),
            Some("procedural"),
            "daemon overrides LLM's episodic tier for promoted pitfalls"
        );
    }

    #[test]
    fn high_overlap_updates_target_page_in_place() {
        let (_tmp, paths, mut db) = setup();
        crate::wiki::init_wiki(&paths).unwrap();
        // Pre-existing page with one source.
        let existing = crate::wiki::render_page(
            "episodic",
            &["codex:old:0-10".to_string()],
            "# old body",
        );
        crate::wiki::atomic_write(&paths.wiki_dir().join("pitfalls/existing.md"), &existing).unwrap();

        let canned = r###"[
          {"op":"upsert","path":"pitfalls/duplicate-attempt.md","tier":"episodic",
           "content":"# merged body with new context","overlap":"high",
           "target_path":"pitfalls/existing.md"},
          {"op":"append","path":"log.md","content":"## ingest high-overlap"}
        ]"###;
        let llm = FakeLlm { canned: canned.to_string(), called: AtomicBool::new(false) };
        let item = scan_item("s3");
        ingest_session(&mut db, &paths, &llm, &item, &[], IngestTier::Full, &ExtractSettings::default(), 1_000).unwrap();

        assert!(
            !paths.wiki_dir().join("pitfalls/duplicate-attempt.md").exists(),
            "high overlap must not create a new page"
        );
        let page = std::fs::read_to_string(paths.wiki_dir().join("pitfalls/existing.md")).unwrap();
        assert!(page.contains("merged body with new context"));
        assert_eq!(
            crate::wiki::parse_sources(&page),
            vec!["codex:old:0-10".to_string(), "claude_code:s3:0-2048".to_string()],
            "sources merged, original provenance preserved"
        );
    }

    #[test]
    fn with_default_model_fills_empty_model() {
        struct CaptureLlm(std::sync::Mutex<String>);
        impl crate::llm::LlmClient for CaptureLlm {
            fn chat(&self, req: &crate::llm::ChatRequest) -> anyhow::Result<crate::llm::ChatResponse> {
                *self.0.lock().unwrap() = req.model.clone();
                Ok(crate::llm::ChatResponse { content: "[]".into() })
            }
        }
        let inner = CaptureLlm(std::sync::Mutex::new(String::new()));
        let wrapped = WithDefaultModel { inner, model: "gpt-4o".to_string() };
        use crate::llm::{ChatMessage, ChatRequest, LlmClient};
        wrapped
            .chat(&ChatRequest { model: String::new(), messages: vec![ChatMessage { role: "user".into(), content: "x".into() }] })
            .unwrap();
        assert_eq!(*wrapped.inner.0.lock().unwrap(), "gpt-4o");
    }
}
