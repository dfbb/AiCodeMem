//! Parse, default, and persist `~/.aicodemem/settings.toml`.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Settings {
    pub llm: LlmSettings,
    pub scan: ScanSettings,
    pub extract: ExtractSettings,
    pub retrieval: RetrievalSettings,
    pub decay: DecaySettings,
    pub lint: LintSettings,
    pub projector: ProjectorSettings,
    pub web: WebSettings,
    pub logging: LoggingSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmSettings {
    pub provider: String,      // openai | anthropic
    pub base_url: String,
    pub api_key_enc: String,   // base64(nonce||ct||tag), empty until configured
    pub api_key_masked: String, // display-only "****1234", set at key-set time
    pub model: String,
}
impl Default for LlmSettings {
    fn default() -> Self {
        Self { provider: "openai".into(), base_url: "https://api.openai.com/v1".into(),
                api_key_enc: String::new(), api_key_masked: String::new(),
                model: "gpt-4o".into() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ScanSettings {
    pub interval_secs: u64,
    pub quiet_period_secs: u64,
    pub clients: Vec<String>,
    /// Max consecutive ingest failures before a session is permanently shelved
    /// (stops re-sending it to the LLM every pass). Reset on any success.
    pub max_ingest_retries: u32,
    /// Base backoff between failed-ingest retries; doubles each failure, capped
    /// at 24h. A session is not retried until this window elapses.
    pub ingest_retry_base_secs: u64,
}
impl Default for ScanSettings {
    fn default() -> Self {
        Self { interval_secs: 300, quiet_period_secs: 14400,
                clients: vec!["claude_code".into(), "codex".into(), "opencode".into()],
                max_ingest_retries: 5, ingest_retry_base_secs: 300 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ExtractSettings {
    pub repeated_command_threshold: u32,
    pub retry_storm_threshold: u32,
    pub negative_signal_promote_threshold: u32,
    pub ingest_tier_skip_max_signals: u32,
    pub ingest_tier_full_min_signals: u32,
    /// Hard ceiling on total transcript chars fed into one ingest prompt. A huge
    /// session (thousands of messages) otherwise blows past the model's context
    /// limit and the request fails on EVERY retry (pure waste). Once the running
    /// transcript exceeds this, remaining messages are dropped with a marker.
    /// ~600k chars ≈ 150k tokens — generous for real sessions, safe under a 1M
    /// context window.
    pub ingest_max_prompt_chars: usize,
}
impl Default for ExtractSettings {
    fn default() -> Self {
        Self { repeated_command_threshold: 3, retry_storm_threshold: 5,
                negative_signal_promote_threshold: 3, ingest_tier_skip_max_signals: 0,
                ingest_tier_full_min_signals: 4, ingest_max_prompt_chars: 600_000 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RetrievalSettings {
    pub vector_enabled: bool,
    pub embedding_provider: String,     // openrouter | local
    pub embedding_base_url: String,
    pub embedding_model: String,
    pub embedding_api_key_enc: String,
    pub embedding_local_path: String,
    pub rrf_k: u32,
}
impl Default for RetrievalSettings {
    fn default() -> Self {
        Self { vector_enabled: true, embedding_provider: "openrouter".into(),
                embedding_base_url: "https://openrouter.ai/api/v1".into(),
                embedding_model: "qwen/qwen3-embedding-4b".into(),
                embedding_api_key_enc: String::new(),
                embedding_local_path: "model/Qwen3-Embedding-0.6B".into(), rrf_k: 60 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DecaySettings {
    pub lambda: f64,
    pub salience_default: f64,
    pub cold_threshold: f64,
    pub sweep_interval_secs: u64,
    pub forget_mode: String,          // archive | hard
    pub archive_retention_days: u32,
}
impl Default for DecaySettings {
    fn default() -> Self {
        Self { lambda: 0.02, salience_default: 1.0, cold_threshold: 0.20,
                sweep_interval_secs: 86400, forget_mode: "archive".into(),
                archive_retention_days: 30 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LintSettings { pub interval_secs: u64 }
impl Default for LintSettings { fn default() -> Self { Self { interval_secs: 86400 } } }

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebSettings { pub bind: String, pub port: u16 }
impl Default for WebSettings {
    fn default() -> Self { Self { bind: "127.0.0.1".into(), port: 7420 } }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectorSettings {
    pub projection_interval_secs: u64,  // LLM digest/浓缩间隔门控，缺省每天
    pub project_recency_days: u32,      // 活跃项目时间窗；超期触发回收
    pub project_doc_min_chars: usize,   // 项目文档正文最小字符阈值
}
impl Default for ProjectorSettings {
    fn default() -> Self {
        Self { projection_interval_secs: 86400, project_recency_days: 30, project_doc_min_chars: 200 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingSettings {
    pub level: String,           // crit | info | debug
    pub color: String,           // auto | always | never
    pub file: String,
    /// NOT IMPLEMENTED: payload logging is not wired anywhere. If it ever is,
    /// the payload MUST pass through `redact()` before hitting the log file.
    pub log_payloads: bool,
    pub payload_max_chars: u32,
}
impl Default for LoggingSettings {
    fn default() -> Self {
        Self { level: "info".into(), color: "auto".into(),
                file: "~/.aicodemem/logs/aicodemem.log".into(),
                log_payloads: false, payload_max_chars: 512 }
    }
}

impl Settings {
    pub fn load_or_default(path: &Path) -> Result<Self> {
        if path.exists() {
            let text = std::fs::read_to_string(path).with_context(|| "read settings.toml")?;
            return toml::from_str(&text).context("parse settings.toml");
        }
        let s = Settings::default();
        s.save(path)?;
        Ok(s)
    }

    /// Load strictly from an existing file (no default-write fallback). Used by
    /// `scan --testrun <config.toml>` where a missing file is an error.
    pub fn load_from(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("read {}", path.display()))?;
        toml::from_str(&text).context("parse testrun config")
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self).context("serialize settings")?;
        write_0600_atomic(path, text.as_bytes())
    }
}

#[cfg(unix)]
fn write_0600_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true).create(true).truncate(true).mode(0o600)
            .open(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}
#[cfg(not(unix))]
fn write_0600_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn projector_defaults() {
        let s = Settings::default();
        assert_eq!(s.projector.projection_interval_secs, 86400);
        assert_eq!(s.projector.project_recency_days, 30);
        assert_eq!(s.projector.project_doc_min_chars, 200);
    }

    #[test]
    fn defaults_have_expected_values() {
        let s = Settings::default();
        assert_eq!(s.scan.interval_secs, 300);
        assert_eq!(s.scan.quiet_period_secs, 14400);
        assert_eq!(s.decay.lambda, 0.02);
        assert_eq!(s.decay.cold_threshold, 0.20);
        assert_eq!(s.decay.forget_mode, "archive");
        assert_eq!(s.retrieval.embedding_provider, "openrouter");
        assert_eq!(s.retrieval.rrf_k, 60);
        assert_eq!(s.logging.level, "info");
        assert_eq!(s.web.port, 7420);
    }

    #[test]
    fn load_or_default_writes_then_reads_back() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("settings.toml");
        let s1 = Settings::load_or_default(&path).unwrap();
        assert!(path.exists());
        let s2 = Settings::load_or_default(&path).unwrap();
        assert_eq!(s1.decay.lambda, s2.decay.lambda);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
