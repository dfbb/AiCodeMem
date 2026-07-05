//! Phase-one heuristic + negative signal detection over normalized messages.
//! No LLM, no filesystem, no clock: pure over the `Message` slice. Persistence
//! and cross-session frequency are thin helpers over the M1 `signals` table.
use crate::config::ExtractSettings;
use crate::db::Db;
use crate::scanner::{ClientId, Message, Role};
use anyhow::Result;
use rusqlite::params;

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum SignalKind {
    RepeatedCommand,
    ErrorThenFix,
    RetryStorm,
    Rejection,
    Interrupt,
    Clarification,
}

impl SignalKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::RepeatedCommand => "repeated_command",
            Self::ErrorThenFix => "error_then_fix",
            Self::RetryStorm => "retry_storm",
            Self::Rejection => "rejection",
            Self::Interrupt => "interrupt",
            Self::Clarification => "clarification",
        }
    }
    pub fn is_negative(&self) -> bool {
        matches!(self, Self::Rejection | Self::Interrupt | Self::Clarification)
    }
}

#[derive(Clone, Debug)]
pub struct Signal {
    pub kind: SignalKind,
    pub pattern: String,
    pub project: Option<String>,
    pub evidence: String,
}

impl Signal {
    /// Test-only constructor consumed by downstream plans' unit tests
    /// (plan 04 tiering). Same crate, so `#[cfg(test)]` covers them.
    #[cfg(test)]
    pub fn for_test(kind: SignalKind) -> Self {
        Self { kind, pattern: "p".into(), project: None, evidence: "e".into() }
    }
}

/// Max characters kept per evidence snippet. Evidence is metadata, not the source
/// of truth, and must never carry whole tool outputs (which may hold secrets).
const EVIDENCE_MAX: usize = 160;

fn snippet(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= EVIDENCE_MAX {
        trimmed.to_string()
    } else {
        let cut: String = trimmed.chars().take(EVIDENCE_MAX).collect();
        format!("{cut}…")
    }
}

/// Project key derived from the first message carrying a cwd (stable per session).
fn session_project(messages: &[Message]) -> Option<String> {
    messages.iter().find_map(|m| m.cwd.clone())
}

/// Tools that legitimately repeat and are NOT experience signals (mirror
/// claude-memory-engine's `normalRepeatTools`, shared-utils.js line 219).
fn is_normal_repeat_tool(name: &str) -> bool {
    matches!(name, "TodoWrite" | "Agent" | "Read" | "Grep" | "Glob" | "WebSearch" | "WebFetch")
}

/// Normalize a shell/bash tool call to a stable command key: the program plus
/// its first argument, args beyond that trimmed off so retries with varying
/// tails collapse to one pattern. Non-shell tools normalize to their name.
fn normalize_command(name: &str, input: &str) -> Option<String> {
    let is_shell = matches!(name, "Bash" | "Shell" | "shell" | "bash" | "run_terminal_cmd");
    if !is_shell {
        return None;
    }
    let cmd = serde_json::from_str::<serde_json::Value>(input)
        .ok()
        .and_then(|v| v.get("command").and_then(|c| c.as_str()).map(str::to_string))
        .unwrap_or_else(|| input.to_string());
    let mut parts = cmd.split_whitespace();
    let prog = parts.next()?;
    match parts.next() {
        Some(arg) if !arg.starts_with('-') => Some(format!("{prog} {arg}")),
        _ => Some(prog.to_string()),
    }
}

/// A flattened tool call: normalized command key + whether its paired result errored.
struct ToolCall {
    name: String,
    key: String,
    had_error: bool,
}

/// Pair each assistant tool_use with the nearest following tool_result to learn
/// error state. Codex emits the result as a separate Tool message; Claude Code
/// may carry it on the same message. Handle both.
fn flatten_tool_calls(messages: &[Message]) -> Vec<ToolCall> {
    let mut calls = Vec::new();
    for (i, m) in messages.iter().enumerate() {
        let Some(tu) = &m.tool_use else { continue };
        if is_normal_repeat_tool(&tu.name) {
            continue;
        }
        let Some(key) = normalize_command(&tu.name, &tu.input) else { continue };
        let had_error = m
            .tool_result
            .as_ref()
            .map(|r| r.is_error)
            .or_else(|| {
                messages[i + 1..]
                    .iter()
                    .find_map(|n| n.tool_result.as_ref().map(|r| r.is_error))
            })
            .unwrap_or(false);
        calls.push(ToolCall { name: tu.name.clone(), key, had_error });
    }
    calls
}

pub fn detect_signals(messages: &[Message], cfg: &ExtractSettings) -> Vec<Signal> {
    let project = session_project(messages);
    let calls = flatten_tool_calls(messages);
    let mut signals = Vec::new();

    // repeated_command + retry_storm: count occurrences per normalized key.
    let mut counts: std::collections::HashMap<&str, u32> = std::collections::HashMap::new();
    for c in &calls {
        *counts.entry(c.key.as_str()).or_insert(0) += 1;
    }
    let mut keys: Vec<&str> = counts.keys().copied().collect();
    keys.sort_unstable();
    for key in keys {
        let count = counts[key];
        if count >= cfg.repeated_command_threshold {
            signals.push(Signal {
                kind: SignalKind::RepeatedCommand,
                pattern: key.to_string(),
                project: project.clone(),
                evidence: snippet(&format!("`{key}` executed {count}x in session")),
            });
        }
        if count >= cfg.retry_storm_threshold {
            signals.push(Signal {
                kind: SignalKind::RetryStorm,
                pattern: key.to_string(),
                project: project.clone(),
                evidence: snippet(&format!("`{key}` retried {count}x (target churn)")),
            });
        }
    }

    // error_then_fix: a failed call whose same normalized key later succeeds.
    for i in 0..calls.len() {
        if !calls[i].had_error {
            continue;
        }
        if calls[i + 1..]
            .iter()
            .any(|later| later.key == calls[i].key && !later.had_error)
        {
            signals.push(Signal {
                kind: SignalKind::ErrorThenFix,
                pattern: calls[i].key.clone(),
                project: project.clone(),
                evidence: snippet(&format!(
                    "{} on `{}`: failed then succeeded",
                    calls[i].name, calls[i].key
                )),
            });
        }
    }

    signals.extend(detect_negative_signals(messages, &project));
    signals
}

/// Bilingual correction keywords (extends claude-memory-engine's list with the
/// design-doc set). Matched case-insensitively against user message text.
const CORRECTION_KEYWORDS: &[&str] = &[
    "不对", "改错", "不是这样", "应该是", "别", "不要这样",
    "revert", "no,", "that's wrong", "undo",
];

fn is_correction(text: &str) -> bool {
    let lower = text.to_lowercase();
    CORRECTION_KEYWORDS.iter().any(|kw| lower.contains(&kw.to_lowercase()))
}

fn detect_negative_signals(messages: &[Message], project: &Option<String>) -> Vec<Signal> {
    let mut signals = Vec::new();
    detect_rejections(messages, project, &mut signals);
    detect_interrupts(messages, project, &mut signals);
    detect_clarifications(messages, project, &mut signals);
    signals
}

/// rejection: a user correction that follows an assistant action (design doc
/// line 364). We require a preceding assistant message so a bare "wrong" with
/// no action to reject is not counted.
fn detect_rejections(messages: &[Message], project: &Option<String>, out: &mut Vec<Signal>) {
    for (i, m) in messages.iter().enumerate() {
        if m.role != Role::User || !is_correction(&m.text) {
            continue;
        }
        let preceded_by_action = messages[..i]
            .iter()
            .rev()
            .any(|p| p.role == Role::Assistant);
        if preceded_by_action {
            out.push(Signal {
                kind: SignalKind::Rejection,
                pattern: normalize_intent(&m.text),
                project: project.clone(),
                evidence: snippet(&format!("user correction: {}", m.text)),
            });
        }
    }
}

/// interrupt: a user message that lands between an assistant tool_use and its
/// tool_result, i.e. the user cut into an in-flight tool run (design doc line 365).
fn detect_interrupts(messages: &[Message], project: &Option<String>, out: &mut Vec<Signal>) {
    for (i, m) in messages.iter().enumerate() {
        if m.role != Role::User {
            continue;
        }
        // Was an assistant tool_use opened but not yet closed by a tool_result?
        let mut open_tool = false;
        for prev in &messages[..i] {
            if prev.role == Role::Assistant && prev.tool_use.is_some() {
                open_tool = true;
            }
            if prev.tool_result.is_some() {
                open_tool = false;
            }
        }
        if open_tool {
            out.push(Signal {
                kind: SignalKind::Interrupt,
                pattern: normalize_intent(&m.text),
                project: project.clone(),
                evidence: snippet(&format!("user interrupted mid tool-run: {}", m.text)),
            });
        }
    }
}

/// clarification: two consecutive user messages with high token overlap — the
/// user is repeating/refining the same intent (design doc line 366).
fn detect_clarifications(messages: &[Message], project: &Option<String>, out: &mut Vec<Signal>) {
    let users: Vec<&Message> = messages.iter().filter(|m| m.role == Role::User).collect();
    for pair in users.windows(2) {
        if token_overlap(&pair[0].text, &pair[1].text) >= 0.6 {
            out.push(Signal {
                kind: SignalKind::Clarification,
                pattern: normalize_intent(&pair[0].text),
                project: project.clone(),
                evidence: snippet(&format!("intent refined: '{}' -> '{}'", pair[0].text, pair[1].text)),
            });
        }
    }
}

/// Jaccard token overlap of two texts (lowercased whitespace tokens).
fn token_overlap(a: &str, b: &str) -> f64 {
    use std::collections::HashSet;
    let ta: HashSet<String> = a.to_lowercase().split_whitespace().map(str::to_string).collect();
    let tb: HashSet<String> = b.to_lowercase().split_whitespace().map(str::to_string).collect();
    if ta.is_empty() || tb.is_empty() {
        return 0.0;
    }
    let inter = ta.intersection(&tb).count() as f64;
    let union = ta.union(&tb).count() as f64;
    inter / union
}

/// Normalize a user message to a short intent key for cross-session aggregation:
/// lowercased, whitespace-collapsed, truncated. Not a source of truth, just a key.
fn normalize_intent(text: &str) -> String {
    let collapsed: String = text.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(80).collect()
}

pub fn persist_signals(
    db: &Db,
    client: ClientId,
    session_id: &str,
    signals: &[Signal],
    now_ms: i64,
) -> Result<()> {
    let mut stmt = db.conn().prepare(
        "INSERT OR IGNORE INTO signals (client_id, session_id, kind, pattern, project, evidence, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    for s in signals {
        stmt.execute(params![
            client.as_str(),
            session_id,
            s.kind.as_str(),
            s.pattern,
            s.project,
            s.evidence,
            now_ms,
        ])?;
    }
    Ok(())
}

pub fn pattern_frequency(
    db: &Db,
    kind: SignalKind,
    pattern: &str,
    project: Option<&str>,
) -> Result<u32> {
    // NULL-safe project match: `project IS ?` treats NULL == NULL as true.
    let count: i64 = db.conn().query_row(
        "SELECT count(*) FROM signals WHERE kind = ?1 AND pattern = ?2 AND project IS ?3",
        params![kind.as_str(), pattern, project],
        |r| r.get(0),
    )?;
    Ok(count as u32)
}

pub fn should_promote(
    db: &Db,
    kind: SignalKind,
    pattern: &str,
    project: Option<&str>,
    cfg: &ExtractSettings,
) -> Result<bool> {
    if !kind.is_negative() {
        return Ok(false);
    }
    let freq = pattern_frequency(db, kind, pattern, project)?;
    Ok(freq >= cfg.negative_signal_promote_threshold)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_str_matches_schema_domain() {
        assert_eq!(SignalKind::RepeatedCommand.as_str(), "repeated_command");
        assert_eq!(SignalKind::ErrorThenFix.as_str(), "error_then_fix");
        assert_eq!(SignalKind::RetryStorm.as_str(), "retry_storm");
        assert_eq!(SignalKind::Rejection.as_str(), "rejection");
        assert_eq!(SignalKind::Interrupt.as_str(), "interrupt");
        assert_eq!(SignalKind::Clarification.as_str(), "clarification");
    }

    #[test]
    fn only_the_three_negative_kinds_are_negative() {
        assert!(SignalKind::Rejection.is_negative());
        assert!(SignalKind::Interrupt.is_negative());
        assert!(SignalKind::Clarification.is_negative());
        assert!(!SignalKind::RepeatedCommand.is_negative());
        assert!(!SignalKind::ErrorThenFix.is_negative());
        assert!(!SignalKind::RetryStorm.is_negative());
    }
}

#[cfg(test)]
mod heuristic_tests {
    use super::*;
    use crate::scanner::{Message, Role, ToolResult, ToolUse};

    fn tool_use(name: &str, cmd: &str) -> Message {
        Message {
            role: Role::Assistant, text: String::new(), timestamp_ms: 0,
            tool_use: Some(ToolUse { name: name.into(), input: format!(r#"{{"command":"{cmd}"}}"#) }),
            tool_result: None, cwd: Some("/proj".into()),
        }
    }
    fn tool_result(is_error: bool) -> Message {
        Message {
            role: Role::Tool, text: String::new(), timestamp_ms: 0,
            tool_use: None,
            tool_result: Some(ToolResult { output: "out".into(), is_error }),
            cwd: Some("/proj".into()),
        }
    }

    #[test]
    fn repeated_command_fires_at_threshold() {
        let cfg = ExtractSettings::default(); // repeated_command_threshold = 3
        let msgs = vec![
            tool_use("Bash", "cargo build"),
            tool_use("Bash", "cargo build"),
            tool_use("Bash", "cargo build"),
        ];
        let sigs = detect_signals(&msgs, &cfg);
        let rc: Vec<_> = sigs.iter().filter(|s| s.kind == SignalKind::RepeatedCommand).collect();
        assert_eq!(rc.len(), 1);
        assert_eq!(rc[0].pattern, "cargo build");
        assert_eq!(rc[0].project.as_deref(), Some("/proj"));
    }

    #[test]
    fn repeated_command_below_threshold_is_silent() {
        let cfg = ExtractSettings::default();
        let msgs = vec![tool_use("Bash", "ls"), tool_use("Bash", "ls")];
        let sigs = detect_signals(&msgs, &cfg);
        assert!(sigs.iter().all(|s| s.kind != SignalKind::RepeatedCommand));
    }

    #[test]
    fn error_then_fix_pairs_same_command() {
        let cfg = ExtractSettings::default();
        let msgs = vec![
            tool_use("Bash", "cargo test"),
            tool_result(true),   // failed
            tool_use("Bash", "cargo test"),
            tool_result(false),  // then succeeded
        ];
        let sigs = detect_signals(&msgs, &cfg);
        assert_eq!(sigs.iter().filter(|s| s.kind == SignalKind::ErrorThenFix).count(), 1);
    }

    #[test]
    fn retry_storm_fires_at_threshold() {
        // retry_storm_threshold = 5; repeated_command raised to stay quiet
        let cfg = ExtractSettings { repeated_command_threshold: 100, ..Default::default() };
        let msgs: Vec<Message> = (0..5).map(|_| tool_use("Bash", "flaky deploy")).collect();
        let sigs = detect_signals(&msgs, &cfg);
        assert_eq!(sigs.iter().filter(|s| s.kind == SignalKind::RetryStorm).count(), 1);
    }
}

#[cfg(test)]
mod negative_tests {
    use super::*;
    use crate::scanner::{Message, Role, ToolUse};

    fn msg(role: Role, text: &str) -> Message {
        Message { role, text: text.into(), timestamp_ms: 0, tool_use: None, tool_result: None, cwd: Some("/proj".into()) }
    }
    fn assistant_tool() -> Message {
        Message { role: Role::Assistant, text: String::new(), timestamp_ms: 0,
            tool_use: Some(ToolUse { name: "Bash".into(), input: r#"{"command":"rm x"}"#.into() }),
            tool_result: None, cwd: Some("/proj".into()) }
    }

    #[test]
    fn rejection_matches_bilingual_keywords() {
        let cfg = ExtractSettings::default();
        for kw in ["不对", "这样revert", "no, that's wrong", "应该是别的"] {
            let msgs = vec![msg(Role::Assistant, "done"), msg(Role::User, kw)];
            let sigs = detect_signals(&msgs, &cfg);
            assert_eq!(sigs.iter().filter(|s| s.kind == SignalKind::Rejection).count(), 1, "kw={kw}");
        }
    }

    #[test]
    fn rejection_needs_a_preceding_assistant_action() {
        let cfg = ExtractSettings::default();
        // a correction with no prior assistant turn is not a rejection of an action
        let msgs = vec![msg(Role::User, "不对")];
        let sigs = detect_signals(&msgs, &cfg);
        assert_eq!(sigs.iter().filter(|s| s.kind == SignalKind::Rejection).count(), 0);
    }

    #[test]
    fn interrupt_when_user_breaks_a_tool_run() {
        let cfg = ExtractSettings::default();
        // assistant issues a tool_use, user cuts in before any tool_result
        let msgs = vec![assistant_tool(), msg(Role::User, "stop, do the other thing instead")];
        let sigs = detect_signals(&msgs, &cfg);
        assert_eq!(sigs.iter().filter(|s| s.kind == SignalKind::Interrupt).count(), 1);
    }

    #[test]
    fn clarification_on_high_overlap_consecutive_user_messages() {
        let cfg = ExtractSettings::default();
        let msgs = vec![
            msg(Role::User, "add pagination to the users endpoint"),
            msg(Role::User, "add pagination to the users endpoint with page size"),
        ];
        let sigs = detect_signals(&msgs, &cfg);
        assert_eq!(sigs.iter().filter(|s| s.kind == SignalKind::Clarification).count(), 1);
    }
}

#[cfg(test)]
mod persist_tests {
    use super::*;
    use crate::db::Db;

    fn sig(kind: SignalKind, pattern: &str) -> Signal {
        Signal { kind, pattern: pattern.into(), project: Some("/proj".into()), evidence: "e".into() }
    }

    #[test]
    fn persist_writes_one_row_per_signal() {
        let db = Db::open_in_memory().unwrap();
        let sigs = vec![
            sig(SignalKind::RepeatedCommand, "cargo build"),
            sig(SignalKind::Rejection, "wrong file"),
        ];
        persist_signals(&db, ClientId::ClaudeCode, "s1", &sigs, 1000).unwrap();
        let n: i64 = db.conn()
            .query_row("SELECT count(*) FROM signals WHERE session_id='s1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);
        let (kind, created): (String, i64) = db.conn()
            .query_row("SELECT kind, created_at FROM signals WHERE pattern='cargo build'", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(kind, "repeated_command");
        assert_eq!(created, 1000);
    }

    #[test]
    fn persist_empty_is_noop() {
        let db = Db::open_in_memory().unwrap();
        persist_signals(&db, ClientId::Codex, "s2", &[], 0).unwrap();
        let n: i64 = db.conn().query_row("SELECT count(*) FROM signals", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn persist_signals_dedups_same_session_pattern() {
        let db = Db::open_in_memory().unwrap();
        let sig = Signal { kind: SignalKind::Rejection, pattern: "p".into(),
            project: None, evidence: "e".into() };
        persist_signals(&db, ClientId::ClaudeCode, "s1", std::slice::from_ref(&sig), 1).unwrap();
        persist_signals(&db, ClientId::ClaudeCode, "s1", std::slice::from_ref(&sig), 2).unwrap();
        let n: i64 = db.conn().query_row(
            "SELECT count(*) FROM signals WHERE session_id='s1'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "same session+pattern retried does not double-count");
    }
}

#[cfg(test)]
mod frequency_tests {
    use super::*;
    use crate::db::Db;

    fn sig(kind: SignalKind, pattern: &str) -> Signal {
        Signal { kind, pattern: pattern.into(), project: Some("/proj".into()), evidence: "e".into() }
    }

    #[test]
    fn frequency_counts_across_sessions_for_same_tuple() {
        let db = Db::open_in_memory().unwrap();
        persist_signals(&db, ClientId::ClaudeCode, "s1", &[sig(SignalKind::Rejection, "wrong file")], 1).unwrap();
        persist_signals(&db, ClientId::ClaudeCode, "s2", &[sig(SignalKind::Rejection, "wrong file")], 2).unwrap();
        persist_signals(&db, ClientId::Codex,      "s3", &[sig(SignalKind::Rejection, "other")], 3).unwrap();
        assert_eq!(pattern_frequency(&db, SignalKind::Rejection, "wrong file", Some("/proj")).unwrap(), 2);
        assert_eq!(pattern_frequency(&db, SignalKind::Rejection, "other", Some("/proj")).unwrap(), 1);
    }

    #[test]
    fn promote_only_negative_kinds_at_threshold() {
        let db = Db::open_in_memory().unwrap();
        let cfg = ExtractSettings::default(); // negative_signal_promote_threshold = 3
        for i in 0..3 {
            persist_signals(&db, ClientId::ClaudeCode, &format!("s{i}"), &[sig(SignalKind::Rejection, "wrong file")], i).unwrap();
        }
        assert!(should_promote(&db, SignalKind::Rejection, "wrong file", Some("/proj"), &cfg).unwrap());
    }

    #[test]
    fn promote_false_below_threshold_and_for_heuristic_kinds() {
        let db = Db::open_in_memory().unwrap();
        let cfg = ExtractSettings::default();
        persist_signals(&db, ClientId::ClaudeCode, "s1", &[sig(SignalKind::Rejection, "rare")], 1).unwrap();
        assert!(!should_promote(&db, SignalKind::Rejection, "rare", Some("/proj"), &cfg).unwrap());
        // heuristic kinds never promote, even if frequent
        for i in 0..5 {
            persist_signals(&db, ClientId::ClaudeCode, &format!("h{i}"), &[sig(SignalKind::RepeatedCommand, "cargo build")], i).unwrap();
        }
        assert!(!should_promote(&db, SignalKind::RepeatedCommand, "cargo build", Some("/proj"), &cfg).unwrap());
    }
}
