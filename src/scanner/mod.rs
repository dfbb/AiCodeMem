//! Scanner: read client session histories read-only and normalize to `Message`.
use std::path::PathBuf;

pub mod cursor;
pub mod quiet;
pub mod claude_code;
pub mod codex;
pub mod opencode;
pub mod run;

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ClientId { ClaudeCode, Codex, OpenCode }

impl ClientId {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "claude_code" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            "opencode" => Some(Self::OpenCode),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SessionRef {
    pub client: ClientId,
    pub session_id: String,
    pub path: PathBuf,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Role { User, Assistant, System, Tool }

#[derive(Clone, Debug)]
pub struct ToolUse { pub name: String, pub input: String }

#[derive(Clone, Debug)]
pub struct ToolResult { pub output: String, pub is_error: bool }

#[derive(Clone, Debug)]
pub struct Message {
    pub role: Role,
    pub text: String,
    pub timestamp_ms: i64,
    pub tool_use: Option<ToolUse>,
    pub tool_result: Option<ToolResult>,
    pub cwd: Option<String>,
}

#[derive(Clone, Default, Debug)]
pub struct Cursor {
    pub mtime: i64,
    pub file_size: i64,
    pub last_byte_offset: i64,
    pub last_rowid: i64,
    pub session_cwd: Option<String>,
    pub ingested: bool,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum SessionState { InProgress, Complete }

pub trait HistoryReader {
    fn client_id(&self) -> ClientId;
    fn discover_sessions(&self) -> anyhow::Result<Vec<SessionRef>>;
    fn read_incremental(
        &self,
        session: &SessionRef,
        cursor: &Cursor,
        now_ms: i64,
    ) -> anyhow::Result<(Vec<Message>, Cursor, SessionState)>;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn client_id_roundtrip() {
        assert_eq!(ClientId::parse("codex").unwrap().as_str(), "codex");
        assert_eq!(ClientId::parse("claude_code").unwrap().as_str(), "claude_code");
        assert_eq!(ClientId::parse("opencode").unwrap().as_str(), "opencode");
        assert!(ClientId::parse("cursor").is_none());
    }
}
