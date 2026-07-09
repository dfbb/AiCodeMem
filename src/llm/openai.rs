//! OpenAI-compatible Chat Completions client. Covers OpenAI, proxies, and local
//! ollama/vLLM/DeepSeek/Kimi via `llm.base_url`. Blocking `reqwest`.
use crate::llm::{ChatRequest, ChatResponse, LlmClient, TokenUsage, LlmError};
use anyhow::Result;
use serde_json::{json, Value};

pub struct OpenAiClient {
    base_url: String,
    api_key: String,
    http: reqwest::blocking::Client,
}

impl OpenAiClient {
    pub fn new(base_url: String, api_key: String) -> Self {
        let http = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(300))
            // Don't reuse idle keep-alive connections: providers (OpenRouter/
            // DeepInfra) silently close idle sockets, and a reused-then-dead
            // connection surfaces as "unexpected EOF during chunk size line"
            // mid-response. Serial low-frequency calls make a fresh connection
            // per request cheap.
            .pool_max_idle_per_host(0)
            .build()
            .expect("build blocking reqwest client");
        Self { base_url, api_key, http }
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }
}

/// Build the JSON request body. Pure; the `req.model` overrides nothing here —
/// the caller sets `ChatRequest::model` from `LlmSettings::model`.
///
/// `disable_reasoning` adds OpenRouter's `reasoning: {enabled: false}` so a
/// reasoning model (e.g. nvidia/nemotron) spends its output budget on the
/// answer instead of chain-of-thought — otherwise a large ingest prompt burns
/// the whole budget on reasoning tokens and returns empty/truncated content.
pub fn build_openai_body(req: &ChatRequest, disable_reasoning: bool) -> Value {
    let messages: Vec<Value> = req
        .messages
        .iter()
        .map(|m| json!({ "role": m.role, "content": m.content }))
        .collect();
    let mut body = json!({ "model": req.model, "messages": messages });
    if disable_reasoning {
        body["reasoning"] = json!({ "enabled": false });
    }
    body
}

/// Extract the `usage` block (`prompt_tokens` / `completion_tokens`). Absent
/// or malformed usage degrades to zeros — this is diagnostics, not control flow.
pub fn parse_openai_usage(body: &Value) -> TokenUsage {
    let usage = body.get("usage");
    let get = |k: &str| usage.and_then(|u| u.get(k)).and_then(|v| v.as_u64()).unwrap_or(0);
    TokenUsage { input_tokens: get("prompt_tokens"), output_tokens: get("completion_tokens") }
}

/// OpenRouter is the only endpoint that understands the `reasoning` control
/// field; on plain OpenAI it is an unknown field some proxies reject.
fn is_openrouter(base_url: &str) -> bool {
    base_url.contains("openrouter.ai")
}

/// HTTP status → LlmError。白名单 Throttled：429 与瞬态 5xx（500/502/503/504）；
/// 其余（其他 4xx 及非白名单状态）归 Content。detail 是从错误 envelope 提取的
/// 诊断串（已截断，不含 key/headers）。
pub fn status_to_llm_error(status: u16, detail: String) -> LlmError {
    let msg = format!("HTTP {status} — {detail}");
    match status {
        429 | 500 | 502 | 503 | 504 => LlmError::throttled(msg),
        _ => LlmError::content(msg),
    }
}

/// Pull a human-readable message out of a provider's JSON error envelope.
/// Handles `{"error":{"message":"..."}}` (OpenAI/OpenRouter), a bare
/// `{"error":"..."}` string, and a top-level `{"message":"..."}`. Truncated so
/// a huge body can't flood logs. Returns None if no message field is present.
fn extract_provider_error(body: &Value) -> Option<String> {
    let msg = body
        .get("error")
        .and_then(|e| e.get("message").and_then(|m| m.as_str()).or_else(|| e.as_str()))
        .or_else(|| body.get("message").and_then(|m| m.as_str()))?;
    Some(msg.chars().take(300).collect())
}

/// Extract `choices[0].message.content`. Errors if the shape is unexpected
/// (never falls back to echoing the raw body, which could contain secrets).
pub fn parse_openai_response(body: &Value) -> Result<ChatResponse> {
    let choice = body.get("choices").and_then(|c| c.get(0));
    let finish_reason = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(|f| f.as_str());
    let content = choice
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str());
    // Truncation: non-empty content cut off at the token cap yields a JSON array
    // missing its close `]`, which fails downstream as the cryptic "LLM reply
    // contains no JSON array" / "did not parse". Surface it here where the cause
    // (output budget) is actionable rather than letting it masquerade as a
    // malformed-JSON error.
    if finish_reason == Some("length") {
        return Err(LlmError::content(
            "openai response truncated at output token cap (finish_reason=length); \
             reduce prompt size or raise the model's max output tokens",
        ).into());
    }
    // Reasoning models (e.g. nvidia/nemotron) can spend the whole output budget
    // on reasoning tokens and return an empty/null `content` with
    // finish_reason="length". We disable reasoning on the request side (see
    // build_openai_body) so content is populated; a still-empty content is a
    // real failure worth surfacing rather than silently accepting.
    let content = content.filter(|s| !s.is_empty()).ok_or_else(|| {
        // Surface a skeleton (finish_reason + provider error), never the
        // response text, so the failure is diagnosable without leaking content.
        let finish = choice
            .and_then(|c| c.get("finish_reason"))
            .and_then(|f| f.as_str())
            .unwrap_or("none");
        let provider_err = body
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or("(no error field)");
        anyhow::Error::new(LlmError::content(format!(
            "openai response has no usable content (finish_reason={finish}, provider_error={provider_err})"
        )))
    })?;
    Ok(ChatResponse { content: content.to_string(), usage: parse_openai_usage(body) })
}

impl LlmClient for OpenAiClient {
    fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
        let url = self.endpoint();
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.api_key)
            .header("content-type", "application/json")
            .json(&build_openai_body(req, is_openrouter(&self.base_url)))
            .send()
            .map_err(|e| LlmError::throttled(format!("openai request send failed: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            let detail = resp
                .json::<Value>()
                .ok()
                .and_then(|b| extract_provider_error(&b))
                .unwrap_or_else(|| "(no error message)".to_string());
            return Err(status_to_llm_error(status.as_u16(), detail).into());
        }
        let body: Value = resp
            .json()
            .map_err(|e| LlmError::content(format!("openai response was not JSON: {e}")))?;
        parse_openai_response(&body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{ChatMessage, ChatRequest, LlmErrorKind, llm_error_kind};

    fn sample_req() -> ChatRequest {
        ChatRequest {
            model: "gpt-4o".into(),
            messages: vec![
                ChatMessage { role: "system".into(), content: "be terse".into() },
                ChatMessage { role: "user".into(), content: "hi".into() },
            ],
        }
    }

    #[test]
    fn status_429_and_5xx_are_throttled() {
        for s in [429u16, 500, 502, 503, 504] {
            let e: anyhow::Error = status_to_llm_error(s, "x".into()).into();
            assert_eq!(llm_error_kind(&e), LlmErrorKind::Throttled, "status {s}");
        }
    }

    #[test]
    fn other_4xx_are_content() {
        for s in [400u16, 401, 403, 404, 422] {
            let e: anyhow::Error = status_to_llm_error(s, "x".into()).into();
            assert_eq!(llm_error_kind(&e), LlmErrorKind::Content, "status {s}");
        }
    }

    #[test]
    fn parse_length_truncation_is_content() {
        let body = serde_json::json!({
            "choices": [ { "message": { "content": "[" }, "finish_reason": "length" } ]
        });
        let err = parse_openai_response(&body).unwrap_err();
        assert_eq!(llm_error_kind(&err), LlmErrorKind::Content);
    }

    #[test]
    fn parse_missing_choices_is_content() {
        let body = serde_json::json!({ "error": "nope" });
        let err = parse_openai_response(&body).unwrap_err();
        assert_eq!(llm_error_kind(&err), LlmErrorKind::Content);
    }

    #[test]
    fn body_has_model_and_messages() {
        let body = build_openai_body(&sample_req(), false);
        assert_eq!(body["model"], "gpt-4o");
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][0]["content"], "be terse");
        assert_eq!(body["messages"][1]["role"], "user");
        assert_eq!(body["messages"][1]["content"], "hi");
        // Reasoning field absent unless explicitly disabled.
        assert!(body.get("reasoning").is_none());
    }

    #[test]
    fn body_disables_reasoning_when_requested() {
        let body = build_openai_body(&sample_req(), true);
        assert_eq!(body["reasoning"]["enabled"], false);
    }

    #[test]
    fn openrouter_detected_by_host() {
        assert!(is_openrouter("https://openrouter.ai/api/v1"));
        assert!(!is_openrouter("https://api.openai.com/v1"));
        assert!(!is_openrouter("http://127.0.0.1:11434/v1"));
    }

    #[test]
    fn parse_extracts_first_choice_content() {
        let body = serde_json::json!({
            "choices": [ { "message": { "role": "assistant", "content": "hello there" } } ]
        });
        let resp = parse_openai_response(&body).unwrap();
        assert_eq!(resp.content, "hello there");
    }

    #[test]
    fn parse_errors_on_missing_choices() {
        let body = serde_json::json!({ "error": "nope" });
        assert!(parse_openai_response(&body).is_err());
    }

    #[test]
    fn extract_provider_error_handles_envelope_shapes() {
        let nested = serde_json::json!({ "error": { "message": "model not found", "code": 404 } });
        assert_eq!(extract_provider_error(&nested).as_deref(), Some("model not found"));
        let bare = serde_json::json!({ "error": "bad request" });
        assert_eq!(extract_provider_error(&bare).as_deref(), Some("bad request"));
        let top = serde_json::json!({ "message": "context length exceeded" });
        assert_eq!(extract_provider_error(&top).as_deref(), Some("context length exceeded"));
        let none = serde_json::json!({ "choices": [] });
        assert_eq!(extract_provider_error(&none), None);
    }

    #[test]
    fn parse_errors_on_length_truncation() {
        // Content present but cut off at the token cap: must fail with an
        // actionable truncation error, not be passed downstream as malformed JSON.
        let body = serde_json::json!({
            "choices": [ {
                "message": { "content": "[{\"op\":\"append\",\"path\":\"log" },
                "finish_reason": "length"
            } ]
        });
        let err = parse_openai_response(&body).unwrap_err().to_string();
        assert!(err.contains("truncated"), "got: {err}");
    }

    #[test]
    fn parse_usage_reads_prompt_and_completion_tokens() {
        let body = serde_json::json!({
            "choices": [ { "message": { "content": "x" } } ],
            "usage": { "prompt_tokens": 1200, "completion_tokens": 340 }
        });
        let resp = parse_openai_response(&body).unwrap();
        assert_eq!(resp.usage.input_tokens, 1200);
        assert_eq!(resp.usage.output_tokens, 340);
    }

    #[test]
    fn parse_usage_absent_degrades_to_zero() {
        let body = serde_json::json!({ "choices": [ { "message": { "content": "x" } } ] });
        let resp = parse_openai_response(&body).unwrap();
        assert_eq!(resp.usage.input_tokens, 0);
        assert_eq!(resp.usage.output_tokens, 0);
    }

    #[test]
    fn openai_body_keeps_system_first_for_prefix_caching() {
        let req = ChatRequest {
            model: "gpt-4o".into(),
            messages: vec![
                ChatMessage { role: "system".into(), content: "STABLE PREFIX".into() },
                ChatMessage { role: "user".into(), content: "the transcript".into() },
            ],
        };
        let body = build_openai_body(&req, false);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][0]["content"], "STABLE PREFIX");
        assert_eq!(body["messages"][1]["role"], "user");
    }
}
