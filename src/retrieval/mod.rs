//! Retrieval baseline: FTS5 bm25 + grep. The FTS index is derived from wiki
//! markdown and fully rebuildable; `.archive/` is excluded everywhere.
pub mod fts;
pub mod grep;

#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub path: String,
    pub snippet: String,
    pub score: f64,
}
