//! Literal/regex scan across wiki markdown for exact matches FTS5 can't do.
//! Excludes `.archive/`.
use crate::paths::Paths;
use crate::retrieval::SearchHit;
use anyhow::Result;
use regex::Regex;

/// Scan wiki pages for `pattern` (literal or regex), returning up to `limit` hits.
/// Archive pages are excluded. Score is 1.0 for every match (no ranking).
pub fn grep(paths: &Paths, pattern: &str, literal: bool, limit: usize) -> Result<Vec<SearchHit>> {
    let re = if literal {
        Regex::new(&regex::escape(pattern))?
    } else {
        Regex::new(pattern)?
    };
    let wiki = paths.wiki_dir();
    let archive = paths.wiki_archive_dir();
    let mut hits = Vec::new();
    let mut stack = vec![wiki.clone()];

    while let Some(dir) = stack.pop() {
        if dir.starts_with(&archive) {
            continue;
        }
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.starts_with(&archive) {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let body = std::fs::read_to_string(&path)?;
            // Find first matching line as snippet.
            if let Some(line) = body.lines().find(|l| re.is_match(l)) {
                let rel_path = path
                    .strip_prefix(&wiki)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .to_string();
                hits.push(SearchHit {
                    path: rel_path,
                    snippet: line.to_string(),
                    score: 1.0,
                });
                if hits.len() >= limit {
                    return Ok(hits);
                }
            }
        }
    }
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Paths;
    use tempfile::tempdir;

    #[test]
    fn grep_finds_literal_that_fts_would_mangle() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        std::fs::write(
            paths.wiki_dir().join("p.md"),
            "error[E0308] type mismatch",
        )
        .unwrap();
        std::fs::write(
            paths.wiki_archive_dir().join("a.md"),
            "error[E0308] archived",
        )
        .unwrap();
        let hits = grep(&paths, "error[E0308]", true, 10).unwrap();
        assert_eq!(hits.len(), 1, "archive excluded");
        assert!(hits[0].snippet.contains("error[E0308]"));
        assert_eq!(hits[0].path, "p.md");
    }

    #[test]
    fn grep_regex_mode() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        std::fs::write(
            paths.wiki_dir().join("p.md"),
            "code E0308 and E0499",
        )
        .unwrap();
        let hits = grep(&paths, r"E0\d{3}", false, 10).unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn grep_respects_limit() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        for i in 0..5 {
            std::fs::write(
                paths.wiki_dir().join(format!("p{i}.md")),
                "match this pattern",
            )
            .unwrap();
        }
        let hits = grep(&paths, "match", true, 2).unwrap();
        assert_eq!(hits.len(), 2);
    }
}
