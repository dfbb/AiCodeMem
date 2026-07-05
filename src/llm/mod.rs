//! Outbound LLM boundary: a small blocking `LlmClient` trait with two concrete
//! clients (openai `/chat/completions`, anthropic `/v1/messages`), a factory
//! that decrypts the api key just-in-time, and the `llm_privacy` policy.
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

/// `[extract].llm_privacy` — governs EVERY path that sends wiki/session content
/// off-box (ingest, lint, embedding), no exceptions (design doc lines 394–398).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmPrivacy {
    /// Redact then send to the configured provider (default).
    Redact,
    /// Only send when the endpoint is local (127.0.0.1/localhost/private net).
    LocalOnly,
    /// Ask the user to confirm each outbound call.
    Confirm,
    /// Never call an external LLM/embedding; heuristics only.
    Disabled,
}

impl LlmPrivacy {
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "redact" => Ok(Self::Redact),
            "local_only" => Ok(Self::LocalOnly),
            "confirm" => Ok(Self::Confirm),
            "disabled" => Ok(Self::Disabled),
            other => Err(anyhow!(
                "invalid llm_privacy: {other} (expected redact|local_only|confirm|disabled)"
            )),
        }
    }
}

/// Is `base_url` a local endpoint? Used by the `local_only` policy to decide
/// whether an outbound call may leave the machine. Covers loopback, `localhost`,
/// IPv6 loopback, and RFC1918 private ranges (10/8, 172.16/12, 192.168/16).
/// The host must be a literal IP (or `localhost`) — a DNS name like
/// `127.0.0.1.evil.com` is NOT local, since we judge the string, not what it
/// resolves to.
pub fn is_local_endpoint(base_url: &str) -> bool {
    let host = host_of(base_url);
    let h = host.to_ascii_lowercase();
    if h == "localhost" {
        return true;
    }
    match h.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => v4.is_loopback() || v4.is_private(),
        Ok(std::net::IpAddr::V6(v6)) => v6.is_loopback(),
        Err(_) => false,
    }
}

/// Extract the host from a URL without pulling a URL crate: strip scheme, path,
/// port, and IPv6 brackets.
fn host_of(base_url: &str) -> String {
    let after_scheme = base_url.split("://").nth(1).unwrap_or(base_url);
    let authority = after_scheme.split('/').next().unwrap_or(after_scheme);
    // strip userinfo if present
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(rest) = authority.strip_prefix('[') {
        // IPv6 literal: [::1]:9000
        return rest.split(']').next().unwrap_or(rest).to_string();
    }
    authority.split(':').next().unwrap_or(authority).to_string()
}

/// Central egress gate: may content be sent to the LLM at `base_url` under
/// `privacy`? Every outbound path (ingest, lint, embedding) must consult this
/// BEFORE building/using a client. `Confirm` counts as "no" here — unconfirmed
/// calls are skipped until a confirmation surface exists (web/CLI).
pub fn egress_allowed(privacy: LlmPrivacy, base_url: &str) -> bool {
    match privacy {
        LlmPrivacy::Disabled | LlmPrivacy::Confirm => false,
        LlmPrivacy::LocalOnly => is_local_endpoint(base_url),
        LlmPrivacy::Redact => true,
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
    fn privacy_parse_all_variants() {
        assert!(matches!(LlmPrivacy::parse("redact").unwrap(), LlmPrivacy::Redact));
        assert!(matches!(LlmPrivacy::parse("local_only").unwrap(), LlmPrivacy::LocalOnly));
        assert!(matches!(LlmPrivacy::parse("confirm").unwrap(), LlmPrivacy::Confirm));
        assert!(matches!(LlmPrivacy::parse("disabled").unwrap(), LlmPrivacy::Disabled));
        assert!(LlmPrivacy::parse("nonsense").is_err());
    }

    #[test]
    fn local_endpoints_detected() {
        assert!(is_local_endpoint("http://127.0.0.1:11434/v1"));
        assert!(is_local_endpoint("http://localhost:8080"));
        assert!(is_local_endpoint("https://LOCALHOST/v1"));
        assert!(is_local_endpoint("http://192.168.1.10:1234/v1"));
        assert!(is_local_endpoint("http://10.0.0.5/v1"));
        assert!(is_local_endpoint("http://[::1]:9000/v1"));
    }

    #[test]
    fn remote_endpoints_not_local() {
        assert!(!is_local_endpoint("https://api.openai.com/v1"));
        assert!(!is_local_endpoint("https://openrouter.ai/api/v1"));
        assert!(!is_local_endpoint("https://api.anthropic.com"));
    }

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
