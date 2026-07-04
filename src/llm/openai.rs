//! OpenAI-compatible Chat Completions client. Covers OpenAI, proxies, and local
//! ollama/vLLM/DeepSeek/Kimi via `llm.base_url`. Blocking `reqwest`.
use crate::llm::{ChatRequest, ChatResponse, LlmClient};
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};

pub struct OpenAiClient {
    base_url: String,
    api_key: String,
    model: String,
    http: reqwest::blocking::Client,
}

impl OpenAiClient {
    pub fn new(base_url: String, api_key: String, model: String) -> Self {
        let http = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(300))
            .build()
            .expect("build blocking reqwest client");
        Self { base_url, api_key, model, http }
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }
}

/// Build the JSON request body. Pure; the `req.model` overrides nothing here —
/// the caller sets `ChatRequest::model` from `LlmSettings::model`.
pub fn build_openai_body(req: &ChatRequest) -> Value {
    let messages: Vec<Value> = req
        .messages
        .iter()
        .map(|m| json!({ "role": m.role, "content": m.content }))
        .collect();
    json!({ "model": req.model, "messages": messages })
}

/// Extract `choices[0].message.content`. Errors if the shape is unexpected
/// (never falls back to echoing the raw body, which could contain secrets).
pub fn parse_openai_response(body: &Value) -> Result<ChatResponse> {
    let content = body
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .ok_or_else(|| anyhow!("openai response missing choices[0].message.content"))?;
    Ok(ChatResponse { content: content.to_string() })
}

impl LlmClient for OpenAiClient {
    fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
        let url = self.endpoint();
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.api_key)
            .header("content-type", "application/json")
            .json(&build_openai_body(req))
            .send()
            .context("openai request send failed")?;
        let status = resp.status();
        if !status.is_success() {
            // Never log headers/key; only status + class.
            return Err(anyhow!("openai provider error: HTTP {}", status.as_u16()));
        }
        let body: Value = resp.json().context("openai response was not JSON")?;
        parse_openai_response(&body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{ChatMessage, ChatRequest};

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
    fn body_has_model_and_messages() {
        let body = build_openai_body(&sample_req());
        assert_eq!(body["model"], "gpt-4o");
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][0]["content"], "be terse");
        assert_eq!(body["messages"][1]["role"], "user");
        assert_eq!(body["messages"][1]["content"], "hi");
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
}
