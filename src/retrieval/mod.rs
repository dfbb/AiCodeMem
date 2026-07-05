//! Retrieval baseline: FTS5 bm25 + grep. The FTS index is derived from wiki
//! markdown and fully rebuildable; `.archive/` is excluded everywhere.
//! Plan 07 adds optional vector semantic search (sqlite-vec soft dep) fused
//! with FTS5 via Reciprocal Rank Fusion (k=60).
pub mod fts;
pub mod fusion;
pub mod grep;
pub mod vector;

use crate::db::Db;
use crate::paths::Paths;
use anyhow::Result;

#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub path: String,
    pub snippet: String,
    pub score: f64,
}

/// Combined dispatcher: try FTS5 first; fall back to literal grep if FTS returns nothing.
/// Deduplicates by path (FTS result wins). Returns up to `limit` hits.
pub fn search_combined(db: &Db, paths: &Paths, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
    let mut hits = fts::search(db, query, limit)?;
    if hits.is_empty() {
        hits = grep::grep(paths, query, true, limit)?;
    } else {
        // Merge in grep hits for paths not already in FTS results.
        let grep_hits = grep::grep(paths, query, true, limit)?;
        let fts_paths: std::collections::HashSet<String> =
            hits.iter().map(|h| h.path.clone()).collect();
        for h in grep_hits {
            if !fts_paths.contains(&h.path) {
                hits.push(h);
                if hits.len() >= limit {
                    break;
                }
            }
        }
    }
    hits.truncate(limit);
    Ok(hits)
}

/// Hybrid search: FTS5 + optional vector, fused with RRF.
///
/// When `embedder` is `None` (vector disabled, no key, privacy restriction, or
/// any other unavailability), degrades cleanly to pure FTS5 — callers do not
/// need to handle the distinction.
pub fn search_hybrid(
    db: &Db,
    embedder: Option<&dyn vector::Embedder>,
    rrf_k: u32,
    query: &str,
    limit: usize,
) -> Result<Vec<SearchHit>> {
    let pool = limit.saturating_mul(2).max(1);
    let fts_hits = fts::search(db, query, pool)?;
    match embedder {
        None => Ok(fts_hits.into_iter().take(limit).collect()),
        Some(emb) => {
            let vec_hits = vector::vector_search(db, emb, query, pool).unwrap_or_default();
            let rankings = vec![fts_hits, vec_hits];
            Ok(fusion::rrf_fuse(&rankings, rrf_k, limit))
        }
    }
}

#[cfg(test)]
mod dispatcher_tests {
    use super::*;
    use crate::db::Db;
    use crate::paths::Paths;
    use tempfile::tempdir;

    #[test]
    fn combined_returns_fts_hits() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        std::fs::write(paths.wiki_dir().join("a.md"), "the quick brown fox").unwrap();
        let db = Db::open_in_memory().unwrap();
        fts::index_page(&db, "a.md", "the quick brown fox").unwrap();
        let hits = search_combined(&db, &paths, "fox", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "a.md");
    }

    #[test]
    fn combined_falls_back_to_grep_when_fts_empty() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        // Write a file with a token FTS5 won't match well (exact bracket syntax)
        std::fs::write(paths.wiki_dir().join("b.md"), "error[E0308] here").unwrap();
        let db = Db::open_in_memory().unwrap();
        // Don't index into FTS — simulates empty FTS result
        let hits = search_combined(&db, &paths, "error[E0308]", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "b.md");
    }

    #[test]
    fn combined_respects_limit() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        let db = Db::open_in_memory().unwrap();
        for i in 0..5 {
            let name = format!("p{i}.md");
            let body = format!("target keyword content {i}");
            std::fs::write(paths.wiki_dir().join(&name), &body).unwrap();
            fts::index_page(&db, &name, &body).unwrap();
        }
        let hits = search_combined(&db, &paths, "keyword", 3).unwrap();
        assert!(hits.len() <= 3);
    }
}

#[cfg(test)]
mod hybrid_mod_tests {
    use crate::db::Db;
    use crate::retrieval::{fts, search_hybrid};

    #[test]
    fn hybrid_degrades_to_fts_when_no_embedder() {
        let db = Db::open_in_memory().unwrap();
        fts::index_page(&db, "a.md", "rust async tokio").unwrap();
        let hits = search_hybrid(&db, None, 60, "rust", 10).unwrap();
        assert_eq!(hits[0].path, "a.md");
    }
}
