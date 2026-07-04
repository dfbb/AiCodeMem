//! Claude Code adapter: message-level JSONL under ~/.claude/projects/<encoded>/*.jsonl.
//! One line = one message; every message carries `cwd`. Incremental via byte offset.
use crate::scanner::quiet::detect_state;
use crate::scanner::{ClientId, Cursor, HistoryReader, Message, Role, SessionRef, SessionState, ToolResult, ToolUse};
use anyhow::{Context, Result};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::PathBuf;

pub struct ClaudeCodeReader { root: PathBuf }

impl ClaudeCodeReader {
    pub fn new(root: PathBuf) -> Self { Self { root } }
    pub fn from_home() -> Result<Self> {
        let home = std::env::var("HOME").context("HOME not set")?;
        Ok(Self::new(PathBuf::from(home).join(".claude").join("projects")))
    }
}

impl HistoryReader for ClaudeCodeReader {
    fn client_id(&self) -> ClientId { ClientId::ClaudeCode }

    fn discover_sessions(&self) -> Result<Vec<SessionRef>> {
        let mut out = Vec::new();
        if !self.root.is_dir() { return Ok(out); }
        for proj in std::fs::read_dir(&self.root)? {
            let proj = proj?.path();
            if !proj.is_dir() { continue; }
            for entry in std::fs::read_dir(&proj)? {
                let path = entry?.path();
                if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                    let session_id = path.file_stem().unwrap().to_string_lossy().into_owned();
                    out.push(SessionRef { client: ClientId::ClaudeCode, session_id, path });
                }
            }
        }
        Ok(out)
    }

    fn read_incremental(&self, session: &SessionRef, cursor: &Cursor, now_ms: i64)
        -> Result<(Vec<Message>, Cursor, SessionState)>
    {
        let meta = std::fs::metadata(&session.path)?;
        let file_size = meta.len() as i64;
        let mtime = mtime_ms(&meta);
        let mut file = std::fs::File::open(&session.path)?;
        file.seek(SeekFrom::Start(cursor.last_byte_offset.max(0) as u64))?;
        let mut reader = BufReader::new(file);
        let mut messages = Vec::new();
        let mut line = String::new();
        let mut consumed = cursor.last_byte_offset;
        loop {
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 { break; }
            consumed += n as i64;
            if let Some(msg) = parse_line(line.trim_end()) {
                messages.push(msg);
            }
        }
        let mut advanced = cursor.clone();
        advanced.mtime = mtime;
        advanced.file_size = file_size;
        advanced.last_byte_offset = consumed;
        let state = detect_state(mtime, now_ms, 14400);
        Ok((messages, advanced, state))
    }
}

fn mtime_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified().ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn parse_line(line: &str) -> Option<Message> {
    if line.is_empty() { return None; }
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let ty = v.get("type")?.as_str()?;
    // Only user/assistant/system carry experience signal; skip summary/progress/etc.
    let role = match ty {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "system" => Role::System,
        _ => return None,
    };
    let timestamp_ms = v.get("timestamp").and_then(|t| t.as_str()).and_then(parse_iso8601_ms).unwrap_or(0);
    let cwd = v.get("cwd").and_then(|c| c.as_str()).map(String::from);
    let (text, tool_use, tool_result) = extract_content(v.get("message"), v.get("toolUse"), v.get("toolUseResult"));
    Some(Message { role, text, timestamp_ms, tool_use, tool_result, cwd })
}

fn extract_content(
    message: Option<&serde_json::Value>,
    top_tool_use: Option<&serde_json::Value>,
    top_tool_result: Option<&serde_json::Value>,
) -> (String, Option<ToolUse>, Option<ToolResult>) {
    let mut text = String::new();
    let mut tool_use = None;
    let mut tool_result = None;
    if let Some(content) = message.and_then(|m| m.get("content")) {
        match content {
            serde_json::Value::String(s) => text.push_str(s),
            serde_json::Value::Array(blocks) => {
                for b in blocks {
                    match b.get("type").and_then(|t| t.as_str()) {
                        Some("text") => if let Some(t) = b.get("text").and_then(|t| t.as_str()) { text.push_str(t); }
                        Some("tool_use") => {
                            let name = b.get("name").and_then(|n| n.as_str()).unwrap_or_default().to_string();
                            let input = b.get("input").map(|i| i.to_string()).unwrap_or_default();
                            tool_use = Some(ToolUse { name, input });
                        }
                        Some("tool_result") => {
                            let output = b.get("content").map(|c| c.to_string()).unwrap_or_default();
                            let is_error = b.get("is_error").and_then(|e| e.as_bool()).unwrap_or(false);
                            tool_result = Some(ToolResult { output, is_error });
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if tool_use.is_none() {
        if let Some(tu) = top_tool_use {
            let name = tu.get("name").and_then(|n| n.as_str()).unwrap_or_default().to_string();
            let input = tu.get("input").map(|i| i.to_string()).unwrap_or_default();
            tool_use = Some(ToolUse { name, input });
        }
    }
    if tool_result.is_none() {
        if let Some(tr) = top_tool_result {
            let output = tr.to_string();
            let is_error = tr.get("is_error").and_then(|e| e.as_bool()).unwrap_or(false);
            tool_result = Some(ToolResult { output, is_error });
        }
    }
    (text, tool_use, tool_result)
}

/// Parse ISO8601 like "2025-06-26T12:00:00.979Z" to ms Unix timestamp.
fn parse_iso8601_ms(s: &str) -> Option<i64> {
    let dt = chrono::DateTime::parse_from_rfc3339(s).ok()?;
    Some(dt.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::{HistoryReader, Cursor, Role};
    use tempfile::tempdir;
    use std::io::Write;

    fn write_session(dir: &std::path::Path, proj: &str, name: &str, lines: &[&str]) -> std::path::PathBuf {
        let pdir = dir.join(proj);
        std::fs::create_dir_all(&pdir).unwrap();
        let path = pdir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        for l in lines { writeln!(f, "{l}").unwrap(); }
        path
    }

    #[test]
    fn discovers_and_reads_messages_with_cwd() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("projects");
        write_session(&root, "-Users-x-proj", "sess-1.jsonl", &[
            r#"{"type":"user","sessionId":"sess-1","timestamp":"2025-06-26T12:00:00.000Z","cwd":"/Users/x/proj","message":{"role":"user","content":"hello"}}"#,
            r#"{"type":"assistant","sessionId":"sess-1","timestamp":"2025-06-26T12:00:01.000Z","cwd":"/Users/x/proj","message":{"role":"assistant","content":"hi"}}"#,
        ]);
        let reader = ClaudeCodeReader::new(root);
        let sessions = reader.discover_sessions().unwrap();
        assert_eq!(sessions.len(), 1);
        let (msgs, cur, _state) = reader.read_incremental(&sessions[0], &Cursor::default(), 9_000_000_000_000).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, Role::User);
        assert_eq!(msgs[0].text, "hello");
        assert_eq!(msgs[0].cwd.as_deref(), Some("/Users/x/proj"));
        assert!(cur.last_byte_offset > 0);
    }

    #[test]
    fn incremental_reads_only_new_bytes() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("projects");
        let path = write_session(&root, "-Users-x-proj", "sess-2.jsonl", &[
            r#"{"type":"user","sessionId":"sess-2","timestamp":"2025-06-26T12:00:00.000Z","cwd":"/p","message":{"role":"user","content":"one"}}"#,
        ]);
        let reader = ClaudeCodeReader::new(root);
        let s = &reader.discover_sessions().unwrap()[0];
        let (_m1, cur1, _) = reader.read_incremental(s, &Cursor::default(), 9_000_000_000_000).unwrap();
        // append a line
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, r#"{{"type":"user","sessionId":"sess-2","timestamp":"2025-06-26T12:01:00.000Z","cwd":"/p","message":{{"role":"user","content":"two"}}}}"#).unwrap();
        let (m2, _cur2, _) = reader.read_incremental(s, &cur1, 9_000_000_000_000).unwrap();
        assert_eq!(m2.len(), 1);
        assert_eq!(m2[0].text, "two");
    }
}
