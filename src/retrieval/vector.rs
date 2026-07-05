//! Vector retrieval: Embedder trait, cosine similarity, page_embeddings store,
//! OpenRouter embedding provider, sqlite-vec soft loader, and cosine-scan search.
use crate::config::RetrievalSettings;
use crate::crypto::{decrypt_api_key, MasterKey};
use crate::db::Db;
use crate::llm::{is_local_endpoint, LlmPrivacy};
use crate::redact::redact;
use crate::retrieval::SearchHit;
use anyhow::{Context, Result};

// ---------------------------------------------------------------------------
// Embedder trait
// ---------------------------------------------------------------------------

/// Any type that can turn text into a float vector.
pub trait Embedder: Send + Sync {
    fn embed(&self, text: &str) -> Result<Vec<f32>>;
    fn dim(&self) -> u32;
    /// (provider, model) for the `page_embeddings` store.
    fn id(&self) -> (String, String);
}

// ---------------------------------------------------------------------------
// Cosine similarity
// ---------------------------------------------------------------------------

/// Cosine similarity in [−1, 1]. Returns 0.0 for zero-magnitude vectors.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na == 0.0 || nb == 0.0 { 0.0 } else { dot / (na * nb) }
}

// ---------------------------------------------------------------------------
// page_embeddings store helpers
// ---------------------------------------------------------------------------

fn vec_to_blob(v: &[f32]) -> Vec<u8> {
    let mut b = Vec::with_capacity(v.len() * 4);
    for f in v {
        b.extend_from_slice(&f.to_le_bytes());
    }
    b
}

fn blob_to_vec(b: &[u8]) -> Vec<f32> {
    b.chunks_exact(4)
        .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
        .collect()
}

/// Upsert an embedding into `page_embeddings`.
pub fn store_embedding(
    db: &Db,
    page_id: &str,
    vector: &[f32],
    provider: &str,
    model: &str,
) -> Result<()> {
    let blob = vec_to_blob(vector);
    let dim = vector.len() as i64;
    db.conn()
        .execute(
            "INSERT OR REPLACE INTO page_embeddings(page_id, vector, provider, model, dim) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![page_id, blob, provider, model, dim],
        )
        .context("store_embedding")?;
    Ok(())
}

/// Load all embeddings whose `dim` matches `active_dim`. Rows with a different
/// dimension are silently skipped (dimension-mismatch guard from the design doc).
pub fn load_embeddings_matching(db: &Db, active_dim: u32) -> Result<Vec<(String, Vec<f32>)>> {
    let mut stmt = db
        .conn()
        .prepare("SELECT page_id, vector FROM page_embeddings WHERE dim = ?1")
        .context("prepare load_embeddings_matching")?;
    let rows = stmt
        .query_map([active_dim as i64], |row| {
            let page_id: String = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            Ok((page_id, blob))
        })
        .context("query load_embeddings_matching")?
        .map(|r| {
            let (id, blob) = r?;
            Ok((id, blob_to_vec(&blob)))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(rows)
}

// ---------------------------------------------------------------------------
// sqlite-vec soft loader (Task 1 + 4)
// ---------------------------------------------------------------------------

/// Best-effort load of the sqlite-vec extension from an explicit ABSOLUTE
/// path. Never fatal: any failure (relative path, feature missing, library
/// absent) returns false and the caller stays on the in-Rust cosine scan.
/// A bare name ("vec0") is rejected — it would resolve through the system
/// library search path, where a planted library means code execution.
///
/// SAFETY: loading only a caller-pinned absolute path; the guard re-disables
/// extension loading on drop. Failure is expected and handled.
pub fn try_load_sqlite_vec(conn: &rusqlite::Connection, ext_path: &std::path::Path) -> bool {
    if !ext_path.is_absolute() {
        return false;
    }
    unsafe {
        let Ok(_guard) = rusqlite::LoadExtensionGuard::new(conn) else {
            return false;
        };
        conn.load_extension(ext_path, None::<&str>).is_ok()
    }
}

// ---------------------------------------------------------------------------
// OpenRouter embedder (Task 3)
// ---------------------------------------------------------------------------

pub struct OpenRouterEmbedder {
    base_url: String,
    model: String,
    api_key: String,
    dim: u32,
    client: reqwest::blocking::Client,
}

/// Pure request-body builder (network-free, unit-testable).
pub fn build_embeddings_body(model: &str, input: &str) -> serde_json::Value {
    serde_json::json!({ "model": model, "input": input })
}

impl Embedder for OpenRouterEmbedder {
    fn embed(&self, text: &str) -> Result<Vec<f32>> {
        // Redact before anything leaves the process.
        let safe = redact(text);
        let body = build_embeddings_body(&self.model, &safe);
        let url = format!(
            "{}/embeddings",
            self.base_url.trim_end_matches('/')
        );
        let resp = self
            .client
            .post(&url)
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .context("embedding HTTP request")?
            .error_for_status()
            .context("embedding HTTP error")?;
        let json: serde_json::Value = resp.json().context("embedding response JSON")?;
        let vector: Vec<f32> = json["data"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|d| d["embedding"].as_array())
            .ok_or_else(|| anyhow::anyhow!("unexpected embedding response shape"))?
            .iter()
            .map(|v| v.as_f64().unwrap_or(0.0) as f32)
            .collect();
        Ok(vector)
    }

    fn dim(&self) -> u32 {
        self.dim
    }

    fn id(&self) -> (String, String) {
        ("openrouter".into(), self.model.clone())
    }
}

/// Build the configured embedder, honoring `llm_privacy`. Returns `None` to
/// signal "degrade to pure FTS5" — never an error for a mere unavailability.
pub fn build_embedder(
    cfg: &RetrievalSettings,
    extract_privacy: &str,
    mk: &MasterKey,
) -> Result<Option<Box<dyn Embedder>>> {
    if !cfg.vector_enabled {
        return Ok(None);
    }
    let privacy = LlmPrivacy::parse(extract_privacy)?;
    if matches!(privacy, LlmPrivacy::Disabled) {
        return Ok(None);
    }
    match cfg.embedding_provider.as_str() {
        "local" => {
            // Local inference runtime (candle/onnxruntime) is a deferred
            // follow-up — degrade to pure FTS5 for now.
            Ok(None)
        }
        "openrouter" | "openai" => {
            // local_only forbids a non-local remote endpoint.
            if matches!(privacy, LlmPrivacy::LocalOnly)
                && !is_local_endpoint(&cfg.embedding_base_url)
            {
                return Ok(None);
            }
            if cfg.embedding_api_key_enc.is_empty() {
                return Ok(None);
            }
            let api_key =
                decrypt_api_key(mk, &cfg.embedding_api_key_enc, "retrieval.embedding_api_key")?;
            // Dim by known model: qwen3-embedding-4b = 2560, others = 1024.
            let dim = if cfg.embedding_model.contains("4b") { 2560 } else { 1024 };
            Ok(Some(Box::new(OpenRouterEmbedder {
                base_url: cfg.embedding_base_url.clone(),
                model: cfg.embedding_model.clone(),
                api_key,
                dim,
                // See openai.rs: disable idle keep-alive reuse to avoid
                // "unexpected EOF" on a provider-closed pooled connection.
                client: reqwest::blocking::Client::builder()
                    .pool_max_idle_per_host(0)
                    .build()
                    .expect("build blocking reqwest client"),
            })))
        }
        _ => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Vector search (cosine scan, Task 4)
// ---------------------------------------------------------------------------

/// Cosine-scan vector search over dimension-matched embeddings. If sqlite-vec
/// is present a future task can swap this for an ANN query; results are identical.
pub fn vector_search(
    db: &Db,
    emb: &dyn Embedder,
    query: &str,
    limit: usize,
) -> Result<Vec<SearchHit>> {
    let query_vec = emb.embed(query)?;
    let rows = load_embeddings_matching(db, emb.dim())?;
    let mut scored: Vec<(f32, String)> = rows
        .into_iter()
        .map(|(page_id, vec)| (cosine(&query_vec, &vec), page_id))
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    scored.truncate(limit);
    Ok(scored
        .into_iter()
        .map(|(score, path)| SearchHit {
            path,
            snippet: String::new(),
            score: score as f64,
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    #[test]
    fn cosine_basics() {
        assert!((cosine(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-6);
        assert!(cosine(&[1.0, 0.0], &[0.0, 1.0]).abs() < 1e-6);
    }

    #[test]
    fn store_and_load_respecting_dim_guard() {
        let db = Db::open_in_memory().unwrap();
        store_embedding(&db, "a.md", &[0.1, 0.2, 0.3], "openrouter", "qwen/qwen3-embedding-4b")
            .unwrap();
        store_embedding(&db, "b.md", &[0.4, 0.5], "old", "small").unwrap(); // dim 2
        let rows = load_embeddings_matching(&db, 3).unwrap();
        assert_eq!(rows.len(), 1, "dim-2 row must be refused when active dim is 3");
        assert_eq!(rows[0].0, "a.md");
    }
}

#[cfg(test)]
mod build_tests {
    use super::*;
    use crate::config::RetrievalSettings;
    use crate::crypto::MasterKey;
    use tempfile::tempdir;

    fn mk() -> MasterKey {
        let tmp = tempdir().unwrap();
        MasterKey::load_or_create(&tmp.path().join("master.key")).unwrap()
    }

    #[test]
    fn disabled_when_vector_off() {
        let mut cfg = RetrievalSettings::default();
        cfg.vector_enabled = false;
        assert!(build_embedder(&cfg, "redact", &mk()).unwrap().is_none());
    }

    #[test]
    fn local_only_refuses_remote_openrouter() {
        let cfg = RetrievalSettings::default(); // provider=openrouter, remote base_url
        let out = build_embedder(&cfg, "local_only", &mk()).unwrap();
        assert!(out.is_none(), "remote embedding forbidden under local_only");
    }

    #[test]
    fn openrouter_request_body_shape() {
        let body = build_embeddings_body("qwen/qwen3-embedding-4b", "hello");
        assert_eq!(body["model"], "qwen/qwen3-embedding-4b");
        assert_eq!(body["input"], "hello");
    }
}

#[cfg(test)]
mod hybrid_tests {
    use super::*;
    use crate::db::Db;

    struct FakeEmb;
    impl Embedder for FakeEmb {
        fn embed(&self, text: &str) -> Result<Vec<f32>> {
            // deterministic 3-dim vector based on content
            Ok(if text.contains("rust") {
                vec![1.0, 0.0, 0.0]
            } else {
                vec![0.0, 1.0, 0.0]
            })
        }
        fn dim(&self) -> u32 { 3 }
        fn id(&self) -> (String, String) { ("fake".into(), "fake".into()) }
    }

    #[test]
    fn vector_search_ranks_by_cosine() {
        let db = Db::open_in_memory().unwrap();
        store_embedding(&db, "rusty.md", &[1.0, 0.0, 0.0], "fake", "fake").unwrap();
        store_embedding(&db, "pythonic.md", &[0.0, 1.0, 0.0], "fake", "fake").unwrap();
        let hits = vector_search(&db, &FakeEmb, "rust tokio", 10).unwrap();
        assert_eq!(hits[0].path, "rusty.md");
    }
}
