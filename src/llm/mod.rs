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

/// LLM 调用错误分类。包进 `anyhow::Error` 后，编排层用 `downcast_ref` 取分类。
/// `Throttled` 是白名单——仅 429 / 瞬态 5xx / 传输错误（重试/降并发有意义）；
/// 其余（其他 4xx、解析失败、非 JSON）一律 `Content`（非降级）。字符串仅作诊断，
/// 绝不携带 api key 或响应正文。
#[derive(Debug, Clone)]
pub enum LlmError {
    Throttled(String),
    Content(String),
}

impl LlmError {
    pub fn throttled(msg: impl Into<String>) -> Self { Self::Throttled(msg.into()) }
    pub fn content(msg: impl Into<String>) -> Self { Self::Content(msg.into()) }
}

impl std::fmt::Display for LlmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Throttled(m) => write!(f, "llm throttled: {m}"),
            Self::Content(m) => write!(f, "llm content error: {m}"),
        }
    }
}

impl std::error::Error for LlmError {}

/// 分类结果的中间表示（不依赖 daemon::gate，供 Task 05/08 映射到 `Settlement`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmErrorKind {
    Throttled,
    Content,
}

/// 从 `anyhow::Error` 取分类：命中 `LlmError::Throttled` 才是 Throttled，
/// 其余（含取不到 `LlmError` 的未预期错误）一律按 `Content`（兜底不降级）。
pub fn llm_error_kind(err: &anyhow::Error) -> LlmErrorKind {
    match err.downcast_ref::<LlmError>() {
        Some(LlmError::Throttled(_)) => LlmErrorKind::Throttled,
        _ => LlmErrorKind::Content,
    }
}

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

/// Token counts reported by the provider (`usage` block). Zero when the
/// provider omits it or the response was synthesized in a test. Used only for
/// diagnostics (e.g. `scan --testrun`), never for control flow.
#[derive(Debug, Clone, Copy, Default)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, Default)]
pub struct ChatResponse {
    pub content: String,
    pub usage: TokenUsage,
}

/// Blocking, provider-agnostic chat API. `Send + Sync` so the daemon can stash
/// a `Box<dyn LlmClient>` and call it across scheduling ticks.
pub trait LlmClient: Send + Sync {
    fn chat(&self, req: &ChatRequest) -> Result<ChatResponse>;
}

/// Accumulated LLM cost/latency across one scan pass. Populated by
/// [`MeteredLlm`] and surfaced by `scan --testrun` so a real run reports how
/// many calls it made, tokens consumed, and wall-clock spent in the LLM.
#[derive(Debug, Clone, Default)]
pub struct LlmMetrics {
    pub calls: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub duration: std::time::Duration,
}

/// Decorator that times every `chat()` and accumulates token usage into a
/// shared [`LlmMetrics`]. Wrap the configured client to observe cost without
/// threading metrics through every call site. `duration`/`calls` count all
/// attempts; tokens only accrue from successful responses that carried `usage`.
pub struct MeteredLlm<C: LlmClient> {
    inner: C,
    metrics: std::sync::Arc<std::sync::Mutex<LlmMetrics>>,
}

impl<C: LlmClient> MeteredLlm<C> {
    pub fn new(inner: C) -> Self {
        Self { inner, metrics: std::sync::Arc::new(std::sync::Mutex::new(LlmMetrics::default())) }
    }

    /// A copy of the metrics accumulated so far.
    pub fn snapshot(&self) -> LlmMetrics {
        self.metrics.lock().expect("metrics mutex poisoned").clone()
    }
}

impl<C: LlmClient> LlmClient for MeteredLlm<C> {
    fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
        let start = std::time::Instant::now();
        let resp = self.inner.chat(req);
        let elapsed = start.elapsed();
        let mut m = self.metrics.lock().expect("metrics mutex poisoned");
        m.calls += 1;
        m.duration += elapsed;
        if let Ok(r) = &resp {
            m.input_tokens += r.usage.input_tokens;
            m.output_tokens += r.usage.output_tokens;
        }
        resp
    }
}

/// Forwarding impl so `Box<dyn LlmClient>` itself satisfies `LlmClient` — the
/// daemon (plan 13) wraps the boxed client in plan 05's `WithDefaultModel<C>`.
impl LlmClient for Box<dyn LlmClient> {
    fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
        (**self).chat(req)
    }
}

/// Forwarding impl so `Arc<dyn LlmClient>` itself satisfies `LlmClient` — allows
/// wrapping in `MeteredLlm<Arc<dyn LlmClient>>` for shared ownership across threads.
impl LlmClient for std::sync::Arc<dyn LlmClient> {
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
    fn metered_llm_accumulates_calls_and_tokens() {
        struct Fake;
        impl LlmClient for Fake {
            fn chat(&self, _req: &ChatRequest) -> Result<ChatResponse> {
                Ok(ChatResponse {
                    content: "ok".into(),
                    usage: TokenUsage { input_tokens: 100, output_tokens: 20 },
                })
            }
        }
        let m = MeteredLlm::new(Fake);
        let req = ChatRequest { model: "x".into(), messages: vec![] };
        m.chat(&req).unwrap();
        m.chat(&req).unwrap();
        let snap = m.snapshot();
        assert_eq!(snap.calls, 2);
        assert_eq!(snap.input_tokens, 200);
        assert_eq!(snap.output_tokens, 40);
    }

    #[test]
    fn metered_llm_counts_failed_calls_but_not_their_tokens() {
        struct FailLlm;
        impl LlmClient for FailLlm {
            fn chat(&self, _req: &ChatRequest) -> Result<ChatResponse> {
                Err(anyhow!("boom"))
            }
        }
        let m = MeteredLlm::new(FailLlm);
        let req = ChatRequest { model: "x".into(), messages: vec![] };
        assert!(m.chat(&req).is_err());
        let snap = m.snapshot();
        assert_eq!(snap.calls, 1);
        assert_eq!(snap.input_tokens, 0);
        assert_eq!(snap.output_tokens, 0);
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

    #[test]
    fn llm_error_display_and_downcast() {
        let e: anyhow::Error = LlmError::throttled("HTTP 429").into();
        assert!(e.to_string().contains("429"));
        assert!(matches!(e.downcast_ref::<LlmError>(), Some(LlmError::Throttled(_))));
    }

    #[test]
    fn llm_error_kind_reads_throttled_and_content() {
        let t: anyhow::Error = LlmError::throttled("x").into();
        let c: anyhow::Error = LlmError::content("y").into();
        assert_eq!(llm_error_kind(&t), LlmErrorKind::Throttled);
        assert_eq!(llm_error_kind(&c), LlmErrorKind::Content);
    }

    #[test]
    fn llm_error_kind_defaults_to_content_when_unclassified() {
        // 没有附加 LlmError 的普通 anyhow 错误：兜底按 Content（非降级）。
        let bare = anyhow!("some unexpected failure");
        assert_eq!(llm_error_kind(&bare), LlmErrorKind::Content);
    }
}
