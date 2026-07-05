//! FTS5 full-text index over wiki pages.
use crate::db::Db;
use crate::paths::Paths;
use crate::retrieval::SearchHit;
use anyhow::Result;

/// Sanitize free-text into a safe FTS5 MATCH expression: each token is
/// double-quoted verbatim (internal quotes doubled) and tokens are OR-joined.
/// FTS5 operators (AND/OR/NOT/NEAR/*/()) are neutralized by quoting; inside a
/// quoted string the tokenizer treats punctuation as separators, so tokens
/// like `error[E0308]` become the phrase "error e0308" without any characters
/// being dropped. Tokens with no alphanumeric content are skipped (an
/// all-punctuation phrase tokenizes to nothing and errors).
pub fn normalize_fts_query(raw: &str) -> String {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .filter(|t| t.chars().any(|c| c.is_alphanumeric()))
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect();
    tokens.join(" OR ")
}

/// Insert or replace a single page in the FTS index (upsert by path).
pub fn index_page(db: &Db, rel_path: &str, body: &str) -> Result<()> {
    // FTS5 content tables don't support ON CONFLICT; delete then insert.
    db.conn().execute(
        "DELETE FROM pages_fts WHERE path = ?1",
        [rel_path],
    )?;
    db.conn().execute(
        "INSERT INTO pages_fts(path, body) VALUES (?1, ?2)",
        [rel_path, body],
    )?;
    Ok(())
}

/// Remove a single page from the FTS index.
pub fn remove_page(db: &Db, rel_path: &str) -> Result<()> {
    db.conn().execute(
        "DELETE FROM pages_fts WHERE path = ?1",
        [rel_path],
    )?;
    Ok(())
}

/// Rebuild the FTS index from scratch by walking `wiki_dir()`, excluding `.archive/`.
/// Returns the number of pages indexed.
pub fn reindex_all(db: &Db, paths: &Paths) -> Result<usize> {
    // Clear existing index.
    db.conn().execute("DELETE FROM pages_fts", [])?;

    let wiki = paths.wiki_dir();
    let archive = paths.wiki_archive_dir();
    let mut count = 0usize;
    let mut stack = vec![wiki.clone()];

    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.starts_with(&archive) {
                continue;
            }
            if path.is_dir() {
                // Skip .archive/ subtree.
                if path != archive {
                    stack.push(path);
                }
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let rel_path = path
                .strip_prefix(&wiki)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_string();
            let body = std::fs::read_to_string(&path)?;
            db.conn().execute(
                "INSERT INTO pages_fts(path, body) VALUES (?1, ?2)",
                [&rel_path, &body],
            )?;
            count += 1;
        }
    }
    Ok(count)
}

/// BM25-ranked FTS5 search over wiki pages.
/// Returns up to `limit` hits sorted by relevance (higher score = more relevant).
pub fn search(db: &Db, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
    let fts_query = normalize_fts_query(query);
    if fts_query.is_empty() {
        return Ok(vec![]);
    }
    let mut stmt = db.conn().prepare(
        "SELECT path,
                snippet(pages_fts, 1, '[', ']', '...', 10),
                -rank
         FROM pages_fts
         WHERE pages_fts MATCH ?1
         ORDER BY rank
         LIMIT ?2",
    )?;
    // FTS5 rank is negative (BM25 convention); -rank gives a positive relevance score
    let hits = stmt
        .query_map(rusqlite::params![fts_query, limit as i64], |row| {
            Ok(SearchHit {
                path: row.get(0)?,
                snippet: row.get(1)?,
                score: row.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_tokens_and_or_joins() {
        let q = normalize_fts_query("hello world");
        assert_eq!(q, r#""hello" OR "world""#);
    }

    #[test]
    fn strips_fts_operators_into_literals() {
        let q = normalize_fts_query("AND NOT OR NEAR");
        assert_eq!(q, r#""AND" OR "NOT" OR "OR" OR "NEAR""#);
    }

    #[test]
    fn empty_input_yields_empty() {
        assert_eq!(normalize_fts_query(""), "");
        assert_eq!(normalize_fts_query("   "), "");
    }

    #[test]
    fn escapes_embedded_quotes() {
        let q = normalize_fts_query(r#"say "hi""#);
        // internal double-quotes are doubled per FTS5 string rules
        assert!(q.contains(r#""say""#));
        assert!(q.contains(r#""hi"""#) || q.contains(r#""""hi"""#));
    }

    #[test]
    fn boundary_punctuation_is_kept_not_trimmed() {
        // `error[E0308]` must keep its bracketed code (quoted phrase), not
        // get silently truncated to `error[E0308`.
        let q = normalize_fts_query("error[E0308]");
        assert_eq!(q, r#""error[E0308]""#);
        // pure punctuation tokens are dropped (would tokenize to nothing)
        assert_eq!(normalize_fts_query("--- !!!"), "");
    }
}

#[cfg(test)]
mod index_tests {
    use super::*;
    use crate::db::Db;
    use crate::paths::Paths;
    use tempfile::tempdir;

    #[test]
    fn index_and_remove_page() {
        let db = Db::open_in_memory().unwrap();
        index_page(&db, "concepts/foo.md", "the quick brown fox").unwrap();
        // re-index same path must not duplicate
        index_page(&db, "concepts/foo.md", "the quick brown fox jumped").unwrap();
        let n: i64 = db
            .conn()
            .query_row(
                "SELECT count(*) FROM pages_fts WHERE path='concepts/foo.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "index_page is upsert, not append");
        remove_page(&db, "concepts/foo.md").unwrap();
        let n2: i64 = db
            .conn()
            .query_row(
                "SELECT count(*) FROM pages_fts WHERE path='concepts/foo.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n2, 0);
    }

    #[test]
    fn reindex_all_walks_wiki_excluding_archive() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        std::fs::write(paths.wiki_dir().join("p.md"), "hello world").unwrap();
        std::fs::create_dir_all(paths.wiki_dir().join("sub")).unwrap();
        std::fs::write(paths.wiki_dir().join("sub/b.md"), "sub content").unwrap();
        std::fs::write(
            paths.wiki_archive_dir().join("archived.md"),
            "should be excluded",
        )
        .unwrap();
        let db = Db::open_in_memory().unwrap();
        let n = reindex_all(&db, &paths).unwrap();
        assert_eq!(n, 2, "subdirectory files included; archive excluded from reindex");
        let count: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM pages_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn ranked_search_returns_hits_with_snippet() {
        let db = Db::open_in_memory().unwrap();
        index_page(&db, "a.md", "the quick brown fox jumps over the lazy dog").unwrap();
        index_page(&db, "b.md", "completely unrelated content about databases").unwrap();
        let hits = search(&db, "fox", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "a.md");
        assert!(hits[0].score > 0.0);
        assert!(hits[0].snippet.contains("fox") || hits[0].snippet.contains("[fox]"));
    }

    #[test]
    fn empty_query_returns_empty() {
        let db = Db::open_in_memory().unwrap();
        index_page(&db, "a.md", "hello").unwrap();
        let hits = search(&db, "", 10).unwrap();
        assert!(hits.is_empty());
    }
}
