//! Extractor phase two: LLM ingest of one complete session into the wiki
//! (design doc lines 384–426). The LLM sees the redacted transcript, the
//! phase-one signals (negative ones flagged), the current index, and the
//! schema conventions; it returns structured JSON file operations that the
//! daemon validates and executes under the file_ops journal.
use crate::config::Settings;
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
