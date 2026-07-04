//! Reciprocal Rank Fusion. score(d) = Σ_i 1/(k + rank_i(d)), ranks 1-based.
//! Degrades cleanly to a single ranking when only one list is supplied.
use crate::retrieval::SearchHit;
use std::collections::HashMap;

/// Fuse multiple ranked lists using Reciprocal Rank Fusion.
///
/// `k` is the smoothing constant (60 per the design doc). Each document's
/// score is the sum of `1/(k + rank)` across all lists that contain it, where
/// rank is 1-based. The richest snippet seen is kept on the output hit.
pub fn rrf_fuse(rankings: &[Vec<SearchHit>], k: u32, limit: usize) -> Vec<SearchHit> {
    let k = k as f64;
    let mut fused: HashMap<String, (SearchHit, f64)> = HashMap::new();
    for ranking in rankings {
        for (idx, hit) in ranking.iter().enumerate() {
            let contrib = 1.0 / (k + idx as f64 + 1.0); // rank is 1-based: idx+1
            let entry = fused
                .entry(hit.path.clone())
                .or_insert_with(|| (hit.clone(), 0.0));
            entry.1 += contrib;
            // keep the richest snippet seen across lists
            if entry.0.snippet.is_empty() && !hit.snippet.is_empty() {
                entry.0.snippet = hit.snippet.clone();
            }
        }
    }
    let mut out: Vec<SearchHit> = fused
        .into_values()
        .map(|(mut h, score)| {
            h.score = score;
            h
        })
        .collect();
    out.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    out.truncate(limit);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retrieval::SearchHit;

    fn hit(p: &str) -> SearchHit {
        SearchHit { path: p.into(), snippet: String::new(), score: 0.0 }
    }

    #[test]
    fn single_ranking_preserves_order() {
        let r = vec![vec![hit("a"), hit("b"), hit("c")]];
        let out = rrf_fuse(&r, 60, 10);
        assert_eq!(
            out.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
    }

    #[test]
    fn agreement_boosts_a_page() {
        // "b" ranks first in BOTH lists while "a" only appears in one.
        // b: 1/(60+1) + 1/(60+1) = 2/61 > a: 1/(60+1) = 1/61
        let fts = vec![hit("a"), hit("b")];
        let vec_r = vec![hit("b")]; // "b" is top result in the vector ranker; "a" absent
        let out = rrf_fuse(&[fts, vec_r], 60, 10);
        assert_eq!(out[0].path, "b");
    }

    #[test]
    fn empty_rankings_yield_empty() {
        assert!(rrf_fuse(&[], 60, 10).is_empty());
        assert!(rrf_fuse(&[vec![]], 60, 10).is_empty());
    }
}
