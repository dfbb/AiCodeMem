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
- CRITICAL JSON rules — a malformed reply is discarded entirely:
  - Output ONLY the array. No prose, no markdown code fences, nothing after `]`.
  - `content` is a JSON string: escape every newline as \n and tab as \t. Do
    NOT put a raw line break inside a string. Escape any `"` inside content as \".
  - No trailing comma before `]` or `}`.
  - `index.md`, `log.md`, `schema.md` are append-only — never "upsert" them.
"###;

/// Extra instructions for a Light-tier ingest (design doc line 379).
pub const LIGHT_INSTRUCTIONS: &str = "\n## Depth: LIGHT\n\
Produce at most one source-summary page upsert plus index.md/log.md appends.\n\
Skip overlap analysis and cross-page updates.\n";

/// Extra instructions for a Full-tier ingest (design doc line 380).
pub const FULL_INSTRUCTIONS: &str = "\n## Depth: FULL\n\
Do the complete job: overlap detection against existing pages, multi-page\n\
updates, pitfall pages for negative signals, and cross-links between pages.\n";

/// 拆分的 ingest prompt：稳定前缀（跨 session 不变，命中 prefix caching）
/// 与可变后缀（每 session 变）。组装规则见并发段/`build_ingest_body`。
pub struct IngestPrompt {
    pub stable_prefix: String,
    pub variable_suffix: String,
}

/// 构建重排后的 ingest prompt：稳定前缀含 header/任务说明 + tier 指令 + OUTPUT_CONTRACT + schema + index；
/// 可变后缀含 signals + transcript。每 session-derived 字符串都通过 `redact` 处理
/// (design doc lines 388–392)。
pub fn build_ingest_prompt(
    messages: &[Message],
    signals: &[Signal],
    index_md: &str,
    schema_md: &str,
    tier: IngestTier,
    max_transcript_chars: usize,
) -> IngestPrompt {
    // ---- 稳定前缀：header/任务说明 + tier 指令 + OUTPUT_CONTRACT + schema + index ----
    let mut prefix = String::new();
    prefix.push_str(
        "You maintain a personal engineering wiki distilled from AI coding sessions.\n\
         Extract durable experience using this skeleton: Context / Key Exchanges /\n\
         Decisions Made / Lessons Learned / Action Items. Skip routine tool calls\n\
         and trivial exchanges.\n\n",
    );
    prefix.push_str(match tier {
        IngestTier::Light => LIGHT_INSTRUCTIONS,
        _ => FULL_INSTRUCTIONS,
    });
    prefix.push_str(OUTPUT_CONTRACT);
    prefix.push_str("\n## Wiki maintenance conventions (schema.md)\n");
    prefix.push_str(schema_md);
    prefix.push_str("\n## Current wiki index (index.md)\n");
    prefix.push_str(index_md);

    // ---- 可变后缀：phase-one signals + transcript ----
    let mut suffix = String::new();
    suffix.push_str("\n## Phase-one signals (pre-annotated priorities)\n");
    for s in signals {
        let neg = if s.kind.is_negative() {
            " [NEGATIVE — prioritize as a pitfall]"
        } else {
            ""
        };
        suffix.push_str(&format!(
            "- {}{}: pattern={} evidence={}\n",
            s.kind.as_str(),
            neg,
            redact(&s.pattern),
            redact(&truncate_field(&s.evidence, 400)),
        ));
    }
    suffix.push_str("\n## Session transcript (normalized, redacted)\n");
    // 预算 transcript 部分（上面的 prefix 已有界）。一个巨大 session 否则会吹爆
    // model 的 context 窗口并在每次重试时失败；一旦超过预算我们停止并标记 elision
    // 使得 LLM 知道尾部被删除而不是 session 简单结束。
    let transcript_start = suffix.len();
    let mut elided = 0usize;
    for m in messages {
        if suffix.len() - transcript_start >= max_transcript_chars {
            elided += 1;
            continue;
        }
        suffix.push_str(&format!(
            "[{:?}] {}\n",
            m.role,
            redact(&truncate_field(&m.text, MAX_FIELD_CHARS))
        ));
        if let Some(tu) = &m.tool_use {
            suffix.push_str(&format!(
                "  tool_use {}: {}\n",
                tu.name,
                redact(&truncate_field(&tu.input, MAX_FIELD_CHARS))
            ));
        }
        if let Some(tr) = &m.tool_result {
            suffix.push_str(&format!(
                "  tool_result (error={}): {}\n",
                tr.is_error,
                redact(&truncate_field(&tr.output, MAX_FIELD_CHARS))
            ));
        }
    }
    if elided > 0 {
        suffix.push_str(&format!(
            "\n[... {elided} later messages elided: session exceeded the ingest \
             prompt budget of {max_transcript_chars} chars ...]\n"
        ));
    }

    IngestPrompt { stable_prefix: prefix, variable_suffix: suffix }
}

/// 把拆分的 prompt 组装为标准两条-message 的 ChatRequest：
/// system=稳定前缀、user=可变后缀。各 provider 的 body builder 据此产出最优布局
/// （OpenAI 连续前缀命中自动 caching；Anthropic 把 system 标 cache_control）。
pub fn build_ingest_chat_request(prompt: &IngestPrompt) -> ChatRequest {
    ChatRequest {
        model: String::new(),
        messages: vec![
            ChatMessage { role: "system".into(), content: prompt.stable_prefix.clone() },
            ChatMessage { role: "user".into(), content: prompt.variable_suffix.clone() },
        ],
    }
}

/// Extract the top-level JSON array from an LLM reply. Starts at the first `[`
/// and scans with bracket-depth + string-state tracking to find its MATCHING
/// close, so trailing prose (even prose containing `[...]`, e.g. a markdown
/// link or "see [docs]") is ignored. String-state tracking only depends on
/// unescaped `"` and `\`, so raw newlines/tabs inside a string value — the most
/// common LLM mistake — don't desync the scan.
fn extract_json_array(reply: &str) -> Option<&str> {
    let bytes = reply.as_bytes();
    let start = reply.find('[')?;
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for i in start..bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else {
            match b {
                b'"' => in_string = true,
                b'[' => depth += 1,
                b']' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(&reply[start..=i]);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// Best-effort repair of the two JSON mistakes weak models make when embedding
/// multi-line markdown in `content`: (1) raw control characters inside a string
/// value (unescaped newline/tab), and (2) a trailing comma before `]`/`}`.
/// SAFE by construction: valid JSON has neither, so this only ever transforms
/// otherwise-unparseable input and never corrupts a well-formed array. Does NOT
/// touch quoting/apostrophes (that can't be repaired without risking content).
fn repair_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    let mut in_string = false;
    let mut escaped = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if in_string {
            if escaped {
                out.push(c);
                escaped = false;
            } else if c == '\\' {
                out.push(c);
                escaped = true;
            } else if c == '"' {
                out.push(c);
                in_string = false;
            } else if c == '\n' {
                out.push_str("\\n");
            } else if c == '\r' {
                out.push_str("\\r");
            } else if c == '\t' {
                out.push_str("\\t");
            } else if (c as u32) < 0x20 {
                out.push_str(&format!("\\u{:04x}", c as u32));
            } else {
                out.push(c);
            }
        } else if c == '"' {
            in_string = true;
            out.push(c);
        } else if c == ',' {
            // Drop a trailing comma: a `,` whose next non-whitespace char closes
            // an array/object. Lookahead only skips (bounded) whitespace.
            let mut look = chars.clone();
            let next = loop {
                match look.peek() {
                    Some(w) if w.is_whitespace() => { look.next(); }
                    other => break other.copied(),
                }
            };
            if matches!(next, Some(']') | Some('}')) {
                // skip the comma
            } else {
                out.push(c);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// A short, REDACTED excerpt of the text around the position serde flagged, so
/// the parse error itself shows the offending characters (an unescaped inner
/// quote, a bad `\` escape, a bogus `op` value) instead of just a line/column
/// the caller can't see. Empty when the position can't be resolved.
fn error_excerpt(slice: &str, err: &serde_json::Error) -> String {
    let line_no = err.line();
    let Some(line) = slice.lines().nth(line_no.saturating_sub(1)) else {
        return String::new();
    };
    // ~120-char window centered on the flagged (1-based) column, char-safe.
    let chars: Vec<char> = line.chars().collect();
    let center = err.column().saturating_sub(1).min(chars.len());
    let start = center.saturating_sub(60);
    let end = (center + 60).min(chars.len());
    let window: String = chars[start..end].iter().collect();
    format!(" (near line {} col {}: …{}…)", line_no, err.column(), redact(&window))
}

/// Parse the LLM reply into ops. Extracts the top-level array (tolerating code
/// fences and trailing prose), tries a strict parse, and on failure retries
/// once against a repaired copy (escaped control chars, stripped trailing
/// commas). The array must deserialize into `Vec<FileOp>`.
pub fn parse_ops(llm_json: &str) -> Result<Vec<FileOp>> {
    let slice = extract_json_array(llm_json)
        .ok_or_else(|| anyhow!("LLM reply contains no JSON array"))?;
    match serde_json::from_str::<Vec<FileOp>>(slice) {
        Ok(ops) => Ok(ops),
        Err(strict_err) => match serde_json::from_str::<Vec<FileOp>>(&repair_json(slice)) {
            Ok(ops) => Ok(ops),
            Err(_) => {
                // Report the strict error (more informative than the repaired
                // one) plus a redacted excerpt so the failure is diagnosable
                // without capturing the raw reply.
                let excerpt = error_excerpt(slice, &strict_err);
                Err(strict_err).context(format!(
                    "LLM ops JSON did not parse into file operations{excerpt}"
                ))
            }
        },
    }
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

/// 准备段产物：一个 session 完成 db 侧工作后、供并发 chat + 提交段消费的全部数据。
pub struct PreparedSession {
    pub item: ScanItem,
    pub signals: Vec<Signal>,
    pub tier: IngestTier,
    pub has_promoted_negative: bool,
    pub prompt: IngestPrompt,
    pub range: (i64, i64),
    pub op_id: String,
    pub source: String,
}

/// 准备段（占 db）：计算 range/op_id/source（依赖旧 cursor + item.advanced）、
/// promotion 快照、读 wiki seed、建拆分 prompt。调用方须已确保 tier != Skip 且
/// llm 存在（Skip / llm=None 不走这里，见 daemon 编排）。
pub fn prepare_ingest(
    db: &Db,
    paths: &Paths,
    item: ScanItem,
    signals: Vec<Signal>,
    tier: IngestTier,
    extract: &ExtractSettings,
) -> Result<PreparedSession> {
    let client = item.session.client;
    let session_id = item.session.session_id.clone();

    wiki::init_wiki(paths)?;
    let old = cursor::load(db, client, &session_id)?;
    // Ingest range for the deterministic op_id and provenance line. Byte-offset
    // clients use last_byte_offset; seq-cursor clients (opencode) keep offset
    // at 0 and use last_rowid — max() picks whichever the client advances, so
    // successive batches of the same session never collide on op_id.
    let range = (
        old.last_byte_offset.max(old.last_rowid),
        item.advanced.last_byte_offset.max(item.advanced.last_rowid),
    );
    let op_id = journal::op_id_for_ingest(client, &session_id, range);
    let source = source_line(client, &session_id, range);

    // promotion 快照：此刻（本 session signals 已 persist、后续 session 尚未）判定。
    let mut has_promoted_negative = false;
    for s in signals.iter().filter(|s| s.kind.is_negative()) {
        if should_promote(db, s.kind, &s.pattern, s.project.as_deref(), extract)? {
            has_promoted_negative = true;
            break;
        }
    }

    let index_md = std::fs::read_to_string(paths.wiki_dir().join("index.md"))?;
    let schema_md = std::fs::read_to_string(paths.wiki_dir().join("schema.md"))?;
    let prompt = build_ingest_prompt(
        &item.messages, &signals, &index_md, &schema_md, tier, extract.ingest_max_prompt_chars);

    Ok(PreparedSession { item, signals, tier, has_promoted_negative, prompt, range, op_id, source })
}

/// 提交段（占 &mut Db）：解析 ops → 用快照做 promotion → finalize（用存好的 source）
/// → 原子提交（用存好的 op_id 与原 item.advanced 推进 cursor）。返回写入的 wiki 路径。
pub fn commit_ingest_result(
    db: &mut Db,
    paths: &Paths,
    prepared: &PreparedSession,
    resp: &crate::llm::ChatResponse,
    now_ms: i64,
) -> Result<Vec<String>> {
    let client = prepared.item.session.client;
    let session_id = prepared.item.session.session_id.clone();

    let mut ops = parse_ops(&resp.content)?;
    enforce_pitfall_promotion(&mut ops, prepared.has_promoted_negative);
    let ops = finalize_ops(paths, ops, &prepared.source)?;
    let written: Vec<String> = ops.iter().map(|op| match op {
        FileOp::Upsert { path, .. } => path.clone(),
        FileOp::Append { path, .. } => path.clone(),
    }).collect();
    journal::commit_file_ops(
        db, paths, &prepared.op_id, "ingest", &ops,
        Some((client, session_id, prepared.item.advanced.clone())),
        now_ms,
    )?;
    Ok(written)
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
) -> Result<Vec<String>> {
    let client = item.session.client;
    let session_id = item.session.session_id.clone();
    if tier == IngestTier::Skip {
        cursor::commit_ingest(&*db, client, &session_id, &item.advanced)?;
        return Ok(Vec::new());
    }
    let prepared = prepare_ingest(db, paths, item.clone(), signals.to_vec(), tier, extract)?;
    let resp = llm.chat(&build_ingest_chat_request(&prepared.prompt))?;
    commit_ingest_result(db, paths, &prepared, &resp, now_ms)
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

    #[test]
    fn trailing_prose_with_brackets_does_not_break_extraction() {
        // rfind(']') would have grabbed the ']' in "[docs]"; depth-matching stops
        // at the array's real close.
        let reply = "[{\"op\":\"append\",\"path\":\"index.md\",\"content\":\"- [x](y.md)\"}]\nNote: see [docs] for more.";
        let ops = parse_ops(reply).unwrap();
        assert_eq!(ops.len(), 1);
        assert!(matches!(&ops[0], FileOp::Append { content, .. } if content == "- [x](y.md)"));
    }

    #[test]
    fn repairs_raw_newlines_and_tabs_in_content() {
        // The #1 real-world failure: multi-line markdown pasted into content
        // without escaping the newlines. Strict parse fails; repair fixes it.
        let reply = "[{\"op\":\"upsert\",\"path\":\"pitfalls/x.md\",\"content\":\"# Title\nline two\n\tindented\"}]";
        let ops = parse_ops(reply).unwrap();
        match &ops[0] {
            FileOp::Upsert { content, .. } => {
                assert!(content.contains("# Title"));
                assert!(content.contains("line two"));
                assert!(content.contains('\n'), "newline preserved as real newline in parsed value");
            }
            other => panic!("expected upsert, got {other:?}"),
        }
    }

    #[test]
    fn repairs_trailing_comma() {
        let reply = "[{\"op\":\"append\",\"path\":\"log.md\",\"content\":\"x\"},]";
        let ops = parse_ops(reply).unwrap();
        assert_eq!(ops.len(), 1);
    }

    #[test]
    fn repair_does_not_alter_valid_json() {
        // A well-formed array with escaped newlines must round-trip unchanged.
        let valid = "[{\"op\":\"append\",\"path\":\"log.md\",\"content\":\"a\\nb\"}]";
        assert_eq!(repair_json(valid), valid);
    }

    #[test]
    fn parse_error_includes_redacted_excerpt_around_the_bad_char() {
        // Unescaped inner quote: strict parse fails, repair can't fix quotes, so
        // the error must carry a positional excerpt showing the offending text.
        let reply = r#"[{"op":"upsert","path":"p.md","content":"he said "hi" there","overlap":"low"}]"#;
        let err = parse_ops(reply).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("near line"), "excerpt present: {msg}");
        assert!(msg.contains("he said"), "excerpt shows offending text: {msg}");
    }

    #[test]
    fn parse_error_excerpt_redacts_secrets() {
        // A secret sitting near the parse failure must not leak into the error.
        let reply = "[{\"op\":\"upsert\",\"path\":\"p.md\",\"content\":\"tok sk-abcDEF012345678901234567890123 \"x\"\"}]";
        let err = parse_ops(reply).unwrap_err();
        let msg = format!("{err:#}");
        assert!(!msg.contains("sk-abcDEF012345678901234567890123"), "secret redacted: {msg}");
    }

    #[test]
    fn repair_leaves_commas_inside_content_intact() {
        // A comma inside a string value is not a trailing comma; must survive.
        let reply = "[{\"op\":\"append\",\"path\":\"log.md\",\"content\":\"a, b, c\"}]";
        let ops = parse_ops(reply).unwrap();
        match &ops[0] {
            FileOp::Append { content, .. } => assert_eq!(content, "a, b, c"),
            other => panic!("expected append, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod prompt_tests {
    use super::*;
    use crate::extractor::signals::{Signal, SignalKind};
    use crate::extractor::tiering::IngestTier;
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
    fn ingest_prompt_stable_prefix_contains_header_and_contract_and_tier() {
        let msgs = vec![Message {
            role: Role::User, text: "hello".into(), timestamp_ms: 0,
            tool_use: None, tool_result: None, cwd: None,
        }];
        let p = build_ingest_prompt(&msgs, &[], "INDEXMD", "SCHEMAMD",
            IngestTier::Full, 10_000);
        // 稳定前缀含 header、schema、index、OUTPUT_CONTRACT、FULL tier 指令
        assert!(p.stable_prefix.contains("You maintain"));
        assert!(p.stable_prefix.contains("SCHEMAMD"));
        assert!(p.stable_prefix.contains("INDEXMD"));
        assert!(p.stable_prefix.contains("Depth: FULL"));
        // 可变后缀含 transcript，不含 index/schema
        assert!(p.variable_suffix.contains("hello"));
        assert!(!p.variable_suffix.contains("INDEXMD"));
        assert!(!p.variable_suffix.contains("SCHEMAMD"));
    }

    #[test]
    fn ingest_prompt_light_tier_uses_light_instructions() {
        let p = build_ingest_prompt(&[], &[], "i", "s",
            IngestTier::Light, 10_000);
        assert!(p.stable_prefix.contains("Depth: LIGHT"));
        assert!(!p.stable_prefix.contains("Depth: FULL"));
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
        let p = build_ingest_prompt(&messages, &signals, "# idx", "# schema", IngestTier::Full, 600_000);
        let combined = &format!("{}{}", p.stable_prefix, p.variable_suffix);
        assert!(!combined.contains("sk-abcDEF012345678901234567890123"));
        assert!(!combined.contains("hunter2"));
        assert!(combined.contains("***REDACTED***"));
    }

    #[test]
    fn prompt_embeds_index_schema_signals_and_output_contract() {
        let signals = vec![Signal {
            kind: SignalKind::Rejection,
            pattern: "wrong file".into(),
            project: None,
            evidence: "e".into(),
        }];
        let p = build_ingest_prompt(&[msg("hello")], &signals, "# THE-INDEX", "# THE-SCHEMA", IngestTier::Full, 600_000);
        let combined = &format!("{}{}", p.stable_prefix, p.variable_suffix);
        assert!(p.stable_prefix.contains("THE-INDEX"));
        assert!(p.stable_prefix.contains("THE-SCHEMA"));
        assert!(combined.contains("rejection"), "signal kind listed");
        assert!(combined.contains("NEGATIVE"), "negative signals flagged for priority");
        assert!(combined.contains("Key Exchanges"), "compiler 5-field skeleton present");
        assert!(combined.contains("\"op\""), "structured output contract present");
        assert!(combined.contains("target_path"), "overlap protocol in contract");
    }

    #[test]
    fn transcript_budget_elides_overflow_with_marker() {
        // Many messages under a tiny budget: only the first few land, the rest
        // are elided with a marker naming the budget (so a giant session can't
        // blow past the model's context window and fail on every retry).
        let messages: Vec<Message> = (0..50).map(|i| msg(&format!("message number {i} with some body text"))).collect();
        let p = build_ingest_prompt(&messages, &[], "# idx", "# schema", IngestTier::Full, 200);
        let combined = &format!("{}{}", p.stable_prefix, p.variable_suffix);
        assert!(combined.contains("later messages elided"), "elision marker present");
        assert!(combined.contains("[User] message number 0"), "early messages kept");
        assert!(!combined.contains("message number 49"), "tail dropped");
        // A generous budget keeps everything, no marker.
        let p2 = build_ingest_prompt(&messages, &[], "# idx", "# schema", IngestTier::Full, 600_000);
        let combined2 = &format!("{}{}", p2.stable_prefix, p2.variable_suffix);
        assert!(!combined2.contains("later messages elided"), "no elision when under budget");
        assert!(combined2.contains("message number 49"), "all messages kept under budget");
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
            Ok(crate::llm::ChatResponse { content: self.canned.clone(), ..Default::default() })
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
                Ok(crate::llm::ChatResponse { content: "[]".into(), ..Default::default() })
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

#[cfg(test)]
mod prepare_tests {
    use super::*;
    use crate::scanner::{ClientId, Cursor, Message, Role, SessionRef, SessionState};
    use crate::scanner::run::ScanItem;
    use tempfile::tempdir;

    #[test]
    fn prepare_computes_range_op_id_source_matching_serial() {
        let tmp = tempdir().unwrap();
        let paths = crate::paths::Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        let db = crate::db::Db::open(&paths.db()).unwrap();

        let advanced = Cursor { last_byte_offset: 100, ..Default::default() };
        let item = ScanItem {
            session: SessionRef { client: ClientId::ClaudeCode, session_id: "s1".into(),
                path: tmp.path().join("s.jsonl") },
            messages: vec![Message { role: Role::User, text: "hi".into(), timestamp_ms: 0,
                tool_use: None, tool_result: None, cwd: None }],
            advanced: advanced.clone(),
            state: SessionState::Complete,
        };
        let extract = crate::config::ExtractSettings::default();
        let prep = prepare_ingest(&db, &paths, item, vec![],
            crate::extractor::tiering::IngestTier::Full, &extract).unwrap();

        // range = (旧 cursor max=0, advanced max=100)
        assert_eq!(prep.range, (0, 100));
        // op_id / source 与直接调用底层函数一致（幂等锚点）
        assert_eq!(prep.op_id,
            crate::wiki::journal::op_id_for_ingest(ClientId::ClaudeCode, "s1", (0, 100)));
        assert_eq!(prep.source, source_line(ClientId::ClaudeCode, "s1", (0, 100)));
    }
}
