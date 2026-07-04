//! Codex adapter: event-level JSONL (rollout-*.jsonl). Multiple events form one
//! logical message. `cwd` appears once in the head `session_meta`; we cache it in
//! the cursor so incremental reads past the head still tag messages with cwd.
use crate::scanner::{ClientId, Cursor, HistoryReader, Message, Role, SessionRef, SessionState, ToolResult, ToolUse};
use anyhow::Result;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub struct CodexReader {
    sessions_dir: PathBuf,
    archived_dir: PathBuf,
}

impl CodexReader {
    pub fn new(sessions_dir: PathBuf, archived_dir: PathBuf) -> Self {
        Self { sessions_dir, archived_dir }
    }

    pub fn from_home() -> Result<Self> {
        let base = std::env::var("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_default();
            PathBuf::from(home).join(".codex")
        });
        Ok(Self::new(base.join("sessions"), base.join("archived_sessions")))
    }
}

fn is_rollout(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
        .unwrap_or(false)
}

pub fn extract_session_cwd(path: &Path) -> Result<Option<String>> {
    let f = std::fs::File::open(path)?;
    let reader = BufReader::new(f);
    for line in reader.lines() {
        let line = line?;
        if let Some(cwd) = parse_session_meta_cwd(&line) {
            return Ok(Some(cwd));
        }
    }
    Ok(None)
}

fn parse_session_meta_cwd(line: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    if v.get("type").and_then(|t| t.as_str()) != Some("session_meta") {
        return None;
    }
    v.get("payload")?.get("cwd").and_then(|c| c.as_str()).map(String::from)
}

impl HistoryReader for CodexReader {
    fn client_id(&self) -> ClientId {
        ClientId::Codex
    }

    fn discover_sessions(&self) -> Result<Vec<SessionRef>> {
        let mut out = Vec::new();
        for dir in [&self.sessions_dir, &self.archived_dir] {
            if !dir.is_dir() {
                continue;
            }
            walk_rollouts(dir, &mut out)?;
        }
        Ok(out)
    }

    fn read_incremental(
        &self,
        session: &SessionRef,
        cursor: &Cursor,
        now_ms: i64,
    ) -> Result<(Vec<Message>, Cursor, SessionState)> {
        let meta = std::fs::metadata(&session.path)?;
        let file_size = meta.len() as i64;
        let mtime = mtime_ms(&meta);

        // Resolve session cwd: reuse cached value on incremental reads; scan head on first read.
        let session_cwd = if cursor.session_cwd.is_some() {
            cursor.session_cwd.clone()
        } else {
            extract_session_cwd(&session.path).unwrap_or(None)
        };

        let mut file = std::fs::File::open(&session.path)?;
        file.seek(SeekFrom::Start(cursor.last_byte_offset.max(0) as u64))?;
        let mut reader = BufReader::new(file);
        let mut messages = Vec::new();
        let mut line = String::new();
        let mut consumed = cursor.last_byte_offset;

        loop {
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            consumed += n as i64;
            if let Some(mut msg) = convert_event(line.trim_end()) {
                msg.cwd = session_cwd.clone();
                messages.push(msg);
            }
        }

        let mut advanced = cursor.clone();
        advanced.mtime = mtime;
        advanced.file_size = file_size;
        advanced.last_byte_offset = consumed;
        advanced.session_cwd = session_cwd;
        let _ = now_ms; // state derived by daemon via quiet::detect_state(mtime, now_ms, cfg)
        Ok((messages, advanced, SessionState::Complete))
    }
}

fn walk_rollouts(dir: &Path, out: &mut Vec<SessionRef>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            walk_rollouts(&path, out)?;
        } else if is_rollout(&path) {
            let session_id = path.file_stem().unwrap().to_string_lossy().into_owned();
            out.push(SessionRef { client: ClientId::Codex, session_id, path });
        }
    }
    Ok(())
}

fn mtime_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Convert one `response_item` event line to a normalized Message. Other event
/// types (session_meta/turn_context/event_msg/compacted) yield None.
fn convert_event(line: &str) -> Option<Message> {
    if line.is_empty() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    if v.get("type").and_then(|t| t.as_str()) != Some("response_item") {
        return None;
    }
    let payload = v.get("payload")?;
    let timestamp_ms = payload
        .get("created_at")
        .and_then(|t| t.as_str())
        .or_else(|| v.get("timestamp").and_then(|t| t.as_str()))
        .and_then(parse_iso8601_ms)
        .unwrap_or(0);

    match payload.get("type").and_then(|t| t.as_str()) {
        Some("message") => {
            let role = match payload.get("role").and_then(|r| r.as_str()) {
                Some("assistant") => Role::Assistant,
                Some("system") => Role::System,
                _ => Role::User,
            };
            let text = extract_text(payload.get("content"));
            Some(Message { role, text, timestamp_ms, tool_use: None, tool_result: None, cwd: None })
        }
        Some("function_call") | Some("custom_tool_call") => {
            let name = payload.get("name").and_then(|n| n.as_str()).unwrap_or_default().to_string();
            let input = payload
                .get("arguments")
                .map(|a| a.to_string())
                .or_else(|| payload.get("input").map(|i| i.to_string()))
                .unwrap_or_default();
            Some(Message {
                role: Role::Assistant,
                text: String::new(),
                timestamp_ms,
                tool_use: Some(ToolUse { name, input }),
                tool_result: None,
                cwd: None,
            })
        }
        Some("function_call_output") => {
            let output = payload.get("output").map(|o| o.to_string()).unwrap_or_default();
            let is_error = payload
                .get("output")
                .and_then(|o| o.get("success"))
                .and_then(|s| s.as_bool())
                .map(|s| !s)
                .unwrap_or(false);
            Some(Message {
                role: Role::Tool,
                text: String::new(),
                timestamp_ms,
                tool_use: None,
                tool_result: Some(ToolResult { output, is_error }),
                cwd: None,
            })
        }
        _ => None,
    }
}

fn extract_text(content: Option<&serde_json::Value>) -> String {
    let mut text = String::new();
    match content {
        Some(serde_json::Value::String(s)) => text.push_str(s),
        Some(serde_json::Value::Array(blocks)) => {
            for b in blocks {
                for key in ["text", "input_text", "output_text"] {
                    if let Some(t) = b.get(key).and_then(|t| t.as_str()) {
                        text.push_str(t);
                    }
                }
            }
        }
        _ => {}
    }
    text
}

fn parse_iso8601_ms(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s).ok().map(|dt| dt.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::{Cursor, HistoryReader, Role};
    use std::io::Write;
    use tempfile::tempdir;

    fn write_rollout(dir: &std::path::Path, name: &str, lines: &[&str]) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
        path
    }

    #[test]
    fn first_read_captures_cwd_then_increment_reuses_it() {
        let tmp = tempdir().unwrap();
        let sdir = tmp.path().join("sessions");
        let path = write_rollout(
            &sdir,
            "rollout-2025.jsonl",
            &[
                r#"{"type":"session_meta","timestamp":"2025-06-26T12:00:00.000Z","payload":{"id":"cs-1","cwd":"/Users/x/cdx"}}"#,
                r#"{"type":"response_item","timestamp":"2025-06-26T12:00:01.000Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"do it"}]}}"#,
            ],
        );
        let reader = CodexReader::new(sdir, tmp.path().join("archived"));
        let sessions = reader.discover_sessions().unwrap();
        assert_eq!(sessions.len(), 1);
        let (msgs, cur, _) =
            reader.read_incremental(&sessions[0], &Cursor::default(), 9_000_000_000_000).unwrap();
        assert_eq!(cur.session_cwd.as_deref(), Some("/Users/x/cdx"));
        let user = msgs.iter().find(|m| m.role == Role::User).unwrap();
        assert_eq!(user.cwd.as_deref(), Some("/Users/x/cdx"), "cwd applied to messages");
        assert_eq!(user.text, "do it");

        // append an event after the head; increment must reuse cached cwd
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, r#"{{"type":"response_item","timestamp":"2025-06-26T12:02:00.000Z","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"done"}}]}}}}"#).unwrap();
        let (m2, _c2, _) =
            reader.read_incremental(&sessions[0], &cur, 9_000_000_000_000).unwrap();
        let asst = m2.iter().find(|m| m.role == Role::Assistant).unwrap();
        assert_eq!(asst.cwd.as_deref(), Some("/Users/x/cdx"), "cached cwd reused on increment");
    }
}
