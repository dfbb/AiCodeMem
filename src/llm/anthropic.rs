//! Anthropic native Messages API client. Blocking `reqwest`. Plain text only
//! (no tools / structured output for M4).
use crate::llm::{ChatRequest, ChatResponse, LlmClient, TokenUsage, LlmError};
use anyhow::Result;
use serde_json::{json, Value};

/// Pinned Anthropic API version header.
const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Anthropic requires `max_tokens`; a plain ingest reply fits well under this.
const DEFAULT_MAX_TOKENS: u32 = 4096;

pub struct AnthropicClient {
    base_url: String,
    api_key: String,
    http: reqwest::blocking::Client,
}

impl AnthropicClient {
    pub fn new(base_url: String, api_key: String) -> Self {
        let http = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(300))
            // See openai.rs: providers close idle keep-alive sockets, so a reused
            // dead connection fails mid-response. Fresh connection per request.
            .pool_max_idle_per_host(0)
            .build()
            .expect("build blocking reqwest client");
        Self { base_url, api_key, http }
    }

    fn endpoint(&self) -> String {
        format!("{}/v1/messages", self.base_url.trim_end_matches('/'))
    }
}

/// Build the JSON body: hoist a leading `system` message to the top-level
/// `system` field as a content block array with cache_control:ephemeral for
/// prefix caching; only user/assistant turns go in `messages`.
pub fn build_anthropic_body(req: &ChatRequest) -> Value {
    let mut system: Option<String> = None;
    let mut messages: Vec<Value> = Vec::new();
    for m in &req.messages {
        if m.role == "system" {
            // Concatenate multiple system messages, if any.
            system = Some(match system {
                Some(prev) => format!("{prev}\n{}", m.content),
                None => m.content.clone(),
            });
        } else {
            messages.push(json!({ "role": m.role, "content": m.content }));
        }
    }
    let mut body = json!({
        "model": req.model,
        "max_tokens": DEFAULT_MAX_TOKENS,
        "messages": messages,
    });
    if let Some(sys) = system {
        body["system"] = json!([
            { "type": "text", "text": sys, "cache_control": { "type": "ephemeral" } }
        ]);
    }
    body
}

/// Join all `text` content blocks. Errors if none present (never echoes the
/// raw body, which could carry secrets).
pub fn parse_anthropic_response(body: &Value) -> Result<ChatResponse> {
    let blocks = body
        .get("content")
        .and_then(|c| c.as_array())
        .ok_or_else(|| anyhow::Error::from(LlmError::content("anthropic response missing content array")))?;
    let text = blocks
        .iter()
        .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
        .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        return Err(LlmError::content("anthropic response had no text blocks").into());
    }
    Ok(ChatResponse { content: text, usage: parse_anthropic_usage(body) })
}

/// Extract the `usage` block (`input_tokens` / `output_tokens`). Absent or
/// malformed usage degrades to zeros — diagnostics only, never control flow.
pub fn parse_anthropic_usage(body: &Value) -> TokenUsage {
    let usage = body.get("usage");
    let get = |k: &str| usage.and_then(|u| u.get(k)).and_then(|v| v.as_u64()).unwrap_or(0);
    TokenUsage { input_tokens: get("input_tokens"), output_tokens: get("output_tokens") }
}

impl LlmClient for AnthropicClient {
    fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
        let url = self.endpoint();
        let resp = self
            .http
            .post(&url)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("content-type", "application/json")
            .json(&build_anthropic_body(req))
            .send()
            .map_err(|e| LlmError::throttled(format!("anthropic request send failed: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(crate::llm::openai::status_to_llm_error(
                status.as_u16(), format!("anthropic HTTP {}", status.as_u16())).into());
        }
        let body: Value = resp
            .json()
            .map_err(|e| LlmError::content(format!("anthropic response was not JSON: {e}")))?;
        parse_anthropic_response(&body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{ChatMessage, ChatRequest, LlmErrorKind, llm_error_kind};

    #[test]
    fn system_message_hoisted_to_top_level() {
        let req = ChatRequest {
            model: "claude-sonnet-4".into(),
            messages: vec![
                ChatMessage { role: "system".into(), content: "be terse".into() },
                ChatMessage { role: "user".into(), content: "hi".into() },
            ],
        };
        let body = build_anthropic_body(&req);
        assert_eq!(body["model"], "claude-sonnet-4");
        // system 现在是 content block 数组，带 cache_control
        assert_eq!(body["system"][0]["text"], "be terse");
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert!(body["max_tokens"].is_number());
        // only the user message remains in messages
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"], "hi");
    }

    #[test]
    fn anthropic_no_content_array_is_content() {
        let body = serde_json::json!({ "content": [] });
        let err = parse_anthropic_response(&body).unwrap_err();
        assert_eq!(llm_error_kind(&err), LlmErrorKind::Content);
    }

    #[test]
    fn parse_joins_text_blocks() {
        let body = serde_json::json!({
            "content": [
                { "type": "text", "text": "line one" },
                { "type": "text", "text": "line two" }
            ]
        });
        let resp = parse_anthropic_response(&body).unwrap();
        assert_eq!(resp.content, "line one\nline two");
    }

    #[test]
    fn parse_errors_when_no_text_blocks() {
        let body = serde_json::json!({ "content": [] });
        assert!(parse_anthropic_response(&body).is_err());
    }

    #[test]
    fn system_becomes_content_block_with_cache_control() {
        let req = ChatRequest {
            model: "claude-sonnet-4".into(),
            messages: vec![
                ChatMessage { role: "system".into(), content: "STABLE PREFIX".into() },
                ChatMessage { role: "user".into(), content: "the transcript".into() },
            ],
        };
        let body = build_anthropic_body(&req);
        // system 是数组，首元素带 cache_control: ephemeral
        let sys = body["system"].as_array().expect("system is array");
        assert_eq!(sys[0]["type"], "text");
        assert_eq!(sys[0]["text"], "STABLE PREFIX");
        assert_eq!(sys[0]["cache_control"]["type"], "ephemeral");
        // user 仍在 messages，不带 cache_control
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"], "the transcript");
    }

    #[test]
    fn parse_usage_reads_input_and_output_tokens() {
        let body = serde_json::json!({
            "content": [ { "type": "text", "text": "x" } ],
            "usage": { "input_tokens": 900, "output_tokens": 210 }
        });
        let resp = parse_anthropic_response(&body).unwrap();
        assert_eq!(resp.usage.input_tokens, 900);
        assert_eq!(resp.usage.output_tokens, 210);
    }
}
