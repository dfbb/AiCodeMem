//! Outbound LLM boundary: a small blocking `LlmClient` trait with two concrete
//! clients (openai `/chat/completions`, anthropic `/v1/messages`), and a factory
//! that decrypts the api key just-in-time.
//!
//! Decrypted keys live only inside a client and are never logged. On HTTP
//! failure we surface the status code + error class, never the key or headers.
use crate::config::LlmSettings;
use crate::crypto::MasterKey;
use anyhow::{anyhow, Result};

pub mod anthropic;
pub mod openai;

#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub role: String,     // "system" | "user" | "assistant"
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub messages: Vec<ChatMessage>,
    pub model: String,
}

#[derive(Debug, Clone)]
pub struct ChatResponse {
    pub content: String,
}

/// Blocking, provider-agnostic chat API. `Send + Sync` so the daemon can stash
/// a `Box<dyn LlmClient>` and call it across scheduling ticks.
pub trait LlmClient: Send + Sync {
    fn chat(&self, req: &ChatRequest) -> Result<ChatResponse>;
}

/// Forwarding impl so `Box<dyn LlmClient>` itself satisfies `LlmClient` — the
/// daemon (plan 13) wraps the boxed client in plan 05's `WithDefaultModel<C>`.
impl LlmClient for Box<dyn LlmClient> {
    fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
        (**self).chat(req)
    }
}

/// Build the configured client, decrypting `api_key_enc` via the master key.
/// The decrypted key is moved into the client and never logged. An empty
/// `api_key_enc` yields an empty key (local endpoints may need none).
pub fn build_client(cfg: &LlmSettings, mk: &MasterKey) -> Result<Box<dyn LlmClient>> {
    let api_key = if cfg.api_key_enc.is_empty() {
        String::new()
    } else {
        crate::crypto::decrypt_api_key(mk, &cfg.api_key_enc, "llm.api_key")?
    };
    match cfg.provider.as_str() {
        "openai" => Ok(Box::new(openai::OpenAiClient::new(
            cfg.base_url.clone(),
            api_key,
        ))),
        "anthropic" => Ok(Box::new(anthropic::AnthropicClient::new(
            cfg.base_url.clone(),
            api_key,
        ))),
        other => Err(anyhow!(
            "unknown llm.provider: {other} (expected openai|anthropic)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_client_selects_openai() {
        use crate::config::LlmSettings;
        use crate::crypto::MasterKey;
        let dir = tempfile::tempdir().unwrap();
        let mk = MasterKey::load_or_create(&dir.path().join("master.key")).unwrap();
        let enc = crate::crypto::encrypt_api_key(&mk, "sk-test-key", "llm.api_key");
        let cfg = LlmSettings {
            api_key_masked: String::new(),
            provider: "openai".into(),
            base_url: "http://127.0.0.1:11434/v1".into(),
            api_key_enc: enc,
            model: "gpt-4o".into(),
        };
        // Succeeds and decrypts without panicking; we can't call chat() (no network).
        assert!(build_client(&cfg, &mk).is_ok());
    }

    #[test]
    fn build_client_allows_empty_key() {
        use crate::config::LlmSettings;
        use crate::crypto::MasterKey;
        let dir = tempfile::tempdir().unwrap();
        let mk = MasterKey::load_or_create(&dir.path().join("master.key")).unwrap();
        let cfg = LlmSettings {
            api_key_masked: String::new(),
            provider: "anthropic".into(),
            base_url: "https://api.anthropic.com".into(),
            api_key_enc: String::new(),
            model: "claude-sonnet-4".into(),
        };
        assert!(build_client(&cfg, &mk).is_ok());
    }

    #[test]
    fn build_client_rejects_unknown_provider() {
        use crate::config::LlmSettings;
        use crate::crypto::MasterKey;
        let dir = tempfile::tempdir().unwrap();
        let mk = MasterKey::load_or_create(&dir.path().join("master.key")).unwrap();
        let cfg = LlmSettings {
            api_key_masked: String::new(),
            provider: "gemini".into(),
            base_url: "x".into(),
            api_key_enc: String::new(),
            model: "m".into(),
        };
        assert!(build_client(&cfg, &mk).is_err());
    }
}
