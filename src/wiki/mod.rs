//! Wiki file layer. The knowledge truth source is markdown under
//! `~/.aicodemem/wiki/`; SQLite holds only derived data and run-state metadata.
//! This module owns atomic single-file writes, idempotent appends, wiki
//! bootstrap, write-path validation, and page frontmatter (tier + sources).
//! See design doc lines 384–426.
use crate::paths::Paths;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

pub mod journal;

// ---------------------------------------------------------------------------
// Task 1: atomic_write + init_wiki
// ---------------------------------------------------------------------------

/// Seed for `index.md`: the master page list the LLM sees on every ingest.
const INDEX_SEED: &str = "# Wiki Index\n\n\
Master list of wiki pages. Ingest appends one line per new page.\n";

/// Seed for `log.md`: append-only ingest/lint history.
const LOG_SEED: &str = "# Ingest Log\n\n\
Append-only record of every ingest and lint batch: client, session,\n\
ingest range, and pages touched.\n";

/// Seed for `schema.md`: maintenance conventions fed into the ingest prompt.
const SCHEMA_SEED: &str = "# Wiki Schema\n\n\
## Layout\n\
- `pitfalls/` — failure-mode pages (one page per distinct pitfall)\n\
- `projects/` — per-project knowledge pages\n\
- `index.md` — master page list (append one line per new page)\n\
- `log.md` — append-only ingest/lint history\n\n\
## Frontmatter\n\
Every page starts with YAML frontmatter:\n\
```yaml\n\
---\n\
tier: episodic   # episodic | procedural | semantic\n\
sources:\n\
  - client:session:start-end\n\
---\n\
```\n";

/// Atomically write `content` to `path`.
///
/// Algorithm: create a NamedTempFile in the same directory as `path` (so the
/// rename is on the same filesystem), `sync_data`, then `persist` (rename) it
/// over the destination.  Parent directories are created if absent.
/// Best-effort sync of the parent directory after the rename.
pub fn atomic_write(path: &Path, content: &str) -> Result<()> {
    // Ensure parent exists.
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create parent dirs for {}", path.display()))?;
    }

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::Builder::new()
        .tempfile_in(parent)
        .with_context(|| format!("create tempfile in {}", parent.display()))?;

    tmp.write_all(content.as_bytes())
        .context("write to tempfile")?;
    tmp.as_file().sync_data().context("sync_data on tempfile")?;
    tmp.persist(path)
        .map_err(|e| anyhow!("persist (rename) tempfile to {}: {}", path.display(), e))?;

    // Best-effort parent sync.
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Bootstrap the wiki directory with seed files and subdirectories.
///
/// Creates `index.md`, `log.md`, `schema.md` (never overwriting existing
/// files) and ensures `pitfalls/` and `projects/` directories exist.
pub fn init_wiki(paths: &Paths) -> Result<()> {
    let wiki = paths.wiki_dir();

    // Ensure subdirs.
    for sub in ["pitfalls", "projects"] {
        std::fs::create_dir_all(wiki.join(sub))
            .with_context(|| format!("create wiki/{sub}"))?;
    }

    // Seed files — only write if the file does not exist yet.
    let seeds = [
        ("index.md", INDEX_SEED),
        ("log.md", LOG_SEED),
        ("schema.md", SCHEMA_SEED),
    ];
    for (name, content) in seeds {
        let target = wiki.join(name);
        if !target.exists() {
            atomic_write(&target, content)
                .with_context(|| format!("seed wiki/{name}"))?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Task 2: FileOp + validate_wiki_path + append_idempotent
// ---------------------------------------------------------------------------

fn default_tier() -> String {
    "episodic".to_string()
}
fn default_overlap() -> String {
    "low".to_string()
}

/// One structured file operation as returned by the LLM (design doc lines
/// 401–409). `tier` lands in page frontmatter (line 424); `overlap` +
/// `target_path` implement write-time overlap detection (line 438). The
/// journal stores these verbatim as `ops_json`, so the type is the wire
/// format AND the replay format.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum FileOp {
    Upsert {
        path: String,
        #[serde(default = "default_tier")]
        tier: String,
        content: String,
        #[serde(default = "default_overlap")]
        overlap: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_path: Option<String>,
    },
    Append {
        path: String,
        content: String,
    },
}

/// Validate an LLM-supplied relative path and resolve it under `wiki_dir`.
/// Rejects empty paths, absolute paths, any non-normal component (`..`, `.`,
/// prefixes), and symlink escapes: the deepest existing ancestor of the
/// target must canonicalize to somewhere inside the canonicalized wiki root.
pub fn validate_wiki_path(wiki_dir: &Path, rel: &str) -> Result<PathBuf> {
    if rel.is_empty() {
        bail!("empty wiki path rejected");
    }
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        bail!("absolute wiki path rejected: {rel}");
    }
    // Reject any non-Normal component (e.g. `..`, `.`, root prefix).
    for comp in rel_path.components() {
        match comp {
            Component::Normal(_) => {}
            other => bail!("non-normal path component in wiki path: {other:?}"),
        }
    }
    // LLM-supplied ops may only touch markdown pages, and never the archive:
    // `.archive/` holds swept-out pages whose integrity the forget-sweep owns.
    if rel_path.extension().and_then(|e| e.to_str()) != Some("md") {
        bail!("wiki path must end in .md: {rel}");
    }
    if rel_path.components().next()
        == Some(Component::Normal(std::ffi::OsStr::new(".archive")))
    {
        bail!("wiki path may not target .archive/: {rel}");
    }

    let abs = wiki_dir.join(rel_path);

    // Symlink escape check: walk up to the deepest existing ancestor and
    // canonicalize it; it must remain inside the canonicalized wiki root.
    let canon_wiki = wiki_dir
        .canonicalize()
        .with_context(|| format!("canonicalize wiki_dir {}", wiki_dir.display()))?;

    // Find the deepest existing ancestor of `abs`.
    let mut check = abs.as_path();
    loop {
        if check.exists() {
            let canon = check
                .canonicalize()
                .with_context(|| format!("canonicalize {}", check.display()))?;
            if !canon.starts_with(&canon_wiki) {
                bail!(
                    "wiki path escapes wiki root: {} -> {}",
                    rel,
                    canon.display()
                );
            }
            break;
        }
        match check.parent() {
            Some(p) if p != check => check = p,
            _ => {
                // No existing ancestor found — path is entirely new under
                // wiki_dir which passed the component check above, so it's safe.
                break;
            }
        }
    }

    Ok(abs)
}

/// Append `content` to `path` with an inline `<!-- op:ID -->` marker; skip
/// when the marker is already present so crash replay never duplicates a
/// line (design doc line 418). The whole file is rewritten via
/// `atomic_write`, so the append itself is also crash-safe. Callers pass a
/// PER-OP marker (`{batch_op_id}#{index}`) so two appends to the same file
/// within one batch both land.
pub fn append_idempotent(path: &Path, content: &str, op_id: &str) -> Result<()> {
    let marker = format!("<!-- op:{op_id} -->");
    let existing = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    if existing.contains(&marker) {
        return Ok(());
    }
    let mut next = existing;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    next.push_str(content.trim_end());
    next.push('\n');
    next.push_str(&marker);
    next.push('\n');
    atomic_write(path, &next)
}

// ---------------------------------------------------------------------------
// Task 3: page frontmatter — render_page / parse_tier / parse_sources /
//         merge_sources
// ---------------------------------------------------------------------------

/// Render a wiki page with YAML frontmatter (`tier` + `sources`) prepended to
/// `body`. The frontmatter block is closed, so the LLM always sees a
/// well-formed page.
pub fn render_page(tier: &str, sources: &[String], body: &str) -> String {
    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("tier: {tier}\n"));
    out.push_str("sources:\n");
    for s in sources {
        out.push_str(&format!("  - {s}\n"));
    }
    out.push_str("---\n");
    // Ensure exactly one blank line between frontmatter and body.
    if !body.starts_with('\n') {
        out.push('\n');
    }
    out.push_str(body);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Extract the `tier:` value from the YAML frontmatter of a page, or `None`
/// if the page has no frontmatter or the field is absent.
pub fn parse_tier(page: &str) -> Option<String> {
    let fm = frontmatter_block(page)?;
    for line in fm.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("tier:") {
            return Some(val.trim().to_string());
        }
    }
    None
}

/// Extract the `sources:` list from the YAML frontmatter of a page.
/// Returns an empty vec if the page has no frontmatter or no sources.
pub fn parse_sources(page: &str) -> Vec<String> {
    let fm = match frontmatter_block(page) {
        Some(f) => f,
        None => return vec![],
    };
    let mut in_sources = false;
    let mut result = Vec::new();
    for line in fm.lines() {
        if line.trim() == "sources:" {
            in_sources = true;
            continue;
        }
        if in_sources {
            // A list item starts with optional whitespace then `- `.
            if let Some(rest) = line.trim_start().strip_prefix("- ") {
                result.push(rest.trim().to_string());
            } else if !line.trim().is_empty() {
                // Hit a different key — stop.
                break;
            }
        }
    }
    result
}

/// Merge `new_sources` into the existing source list, deduplicating.
/// Returns the combined list (existing first, new additions appended).
pub fn merge_sources(existing: &[String], new_sources: &[String]) -> Vec<String> {
    let mut out = existing.to_vec();
    for s in new_sources {
        if !out.contains(s) {
            out.push(s.clone());
        }
    }
    out
}

/// Returns the content between the opening `---` and closing `---` of the
/// YAML frontmatter, or `None` if the page does not have a valid frontmatter
/// block.
fn frontmatter_block(page: &str) -> Option<&str> {
    let rest = page.strip_prefix("---\n")?;
    let end = rest.find("\n---\n").or_else(|| {
        if rest.ends_with("\n---") {
            Some(rest.len() - 4)
        } else {
            None
        }
    })?;
    Some(&rest[..end])
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Paths;
    use tempfile::tempdir;

    // -- Task 1: atomic_write --

    #[test]
    fn atomic_write_creates_parents_and_writes() {
        let tmp = tempdir().unwrap();
        let target = tmp.path().join("nested/dir/page.md");
        atomic_write(&target, "hello").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "hello");
    }

    #[test]
    fn atomic_write_overwrites_existing() {
        let tmp = tempdir().unwrap();
        let target = tmp.path().join("page.md");
        atomic_write(&target, "old").unwrap();
        atomic_write(&target, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
    }

    #[test]
    fn atomic_write_empty_string() {
        let tmp = tempdir().unwrap();
        let target = tmp.path().join("empty.md");
        atomic_write(&target, "").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "");
    }

    #[test]
    fn init_wiki_creates_dirs_and_seed_files() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().to_path_buf());
        paths.ensure_layout().unwrap();
        init_wiki(&paths).unwrap();
        let wiki = paths.wiki_dir();
        assert!(wiki.join("index.md").is_file());
        assert!(wiki.join("log.md").is_file());
        assert!(wiki.join("schema.md").is_file());
        assert!(wiki.join("pitfalls").is_dir());
        assert!(wiki.join("projects").is_dir());
    }

    #[test]
    fn init_wiki_does_not_overwrite_existing_files() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().to_path_buf());
        paths.ensure_layout().unwrap();
        let index = paths.wiki_dir().join("index.md");
        atomic_write(&index, "# My Index\n- custom entry\n").unwrap();
        init_wiki(&paths).unwrap();
        assert_eq!(
            std::fs::read_to_string(&index).unwrap(),
            "# My Index\n- custom entry\n"
        );
    }
}

#[cfg(test)]
mod fileop_tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn fileop_deserializes_design_doc_shape_with_defaults() {
        let json = r#"{"op":"upsert","path":"pitfalls/x.md","content":"body"}"#;
        let op: FileOp = serde_json::from_str(json).unwrap();
        match op {
            FileOp::Upsert {
                path,
                tier,
                content,
                overlap,
                target_path,
            } => {
                assert_eq!(path, "pitfalls/x.md");
                assert_eq!(tier, "episodic", "tier defaults to episodic");
                assert_eq!(content, "body");
                assert_eq!(overlap, "low", "overlap defaults to low");
                assert!(target_path.is_none());
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn fileop_append_roundtrips() {
        let op = FileOp::Append {
            path: "log.md".into(),
            content: "batch note".into(),
        };
        let json = serde_json::to_string(&op).unwrap();
        let back: FileOp = serde_json::from_str(&json).unwrap();
        assert_eq!(back, op);
    }

    #[test]
    fn validate_accepts_relative_path_inside_wiki() {
        let tmp = tempdir().unwrap();
        let wiki = tmp.path().join("wiki");
        std::fs::create_dir_all(&wiki).unwrap();
        let abs = validate_wiki_path(&wiki, "pitfalls/new-page.md").unwrap();
        assert!(abs.starts_with(&wiki));
    }

    #[test]
    fn validate_rejects_traversal_absolute_and_empty() {
        let tmp = tempdir().unwrap();
        let wiki = tmp.path().join("wiki");
        std::fs::create_dir_all(&wiki).unwrap();
        assert!(validate_wiki_path(&wiki, "../escape.md").is_err());
        assert!(validate_wiki_path(&wiki, "a/../../escape.md").is_err());
        assert!(validate_wiki_path(&wiki, "/etc/passwd").is_err());
        assert!(validate_wiki_path(&wiki, "").is_err());
        assert!(validate_wiki_path(&wiki, "page.txt").is_err(), "non-.md rejected");
        assert!(validate_wiki_path(&wiki, ".archive/old.md").is_err(), "archive off-limits");
    }

    #[test]
    fn append_idempotent_deduplicates_on_replay() {
        let tmp = tempdir().unwrap();
        let f = tmp.path().join("log.md");
        append_idempotent(&f, "batch one", "op1#0").unwrap();
        // Replay: same op_id must not duplicate.
        append_idempotent(&f, "batch one", "op1#0").unwrap();
        let body = std::fs::read_to_string(&f).unwrap();
        assert_eq!(body.matches("batch one").count(), 1);
    }

    #[test]
    fn append_idempotent_two_different_ops_both_land() {
        let tmp = tempdir().unwrap();
        let f = tmp.path().join("log.md");
        append_idempotent(&f, "batch one", "op1#0").unwrap();
        append_idempotent(&f, "batch two", "op2#0").unwrap();
        let body = std::fs::read_to_string(&f).unwrap();
        assert!(body.contains("batch one") && body.contains("batch two"));
    }

    #[cfg(unix)]
    #[test]
    fn validate_rejects_symlink_escape() {
        let tmp = tempdir().unwrap();
        let wiki = tmp.path().join("wiki");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&wiki).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        // Create a symlink inside the wiki that points outside.
        std::os::unix::fs::symlink(&outside, wiki.join("escape_link")).unwrap();
        assert!(validate_wiki_path(&wiki, "escape_link/evil.md").is_err());
    }
}

#[cfg(test)]
mod frontmatter_tests {
    use super::*;

    #[test]
    fn render_page_writes_tier_and_sources_frontmatter() {
        let page = render_page(
            "episodic",
            &["claude_code:s1:0-1024".to_string()],
            "# Title\n\nBody text.",
        );
        assert!(page.starts_with("---\n"));
        assert!(page.contains("tier: episodic"));
        assert!(page.contains("  - claude_code:s1:0-1024"));
        assert!(page.contains("# Title"));
        assert!(page.ends_with('\n'));
    }

    #[test]
    fn parse_tier_and_sources_roundtrip() {
        let page = render_page(
            "procedural",
            &[
                "codex:s2:10-99".to_string(),
                "claude_code:s3:0-5".to_string(),
            ],
            "body",
        );
        assert_eq!(parse_tier(&page).as_deref(), Some("procedural"));
        assert_eq!(
            parse_sources(&page),
            vec!["codex:s2:10-99".to_string(), "claude_code:s3:0-5".to_string()]
        );
    }

    #[test]
    fn parse_on_page_without_frontmatter_is_empty() {
        assert_eq!(parse_tier("# plain page\n"), None);
        assert!(parse_sources("# plain page\n").is_empty());
    }

    #[test]
    fn merge_sources_appends_and_dedupes() {
        let existing = vec!["codex:s1:0-10".to_string()];
        let new = vec![
            "codex:s1:0-10".to_string(),
            "claude_code:s2:0-5".to_string(),
        ];
        let merged = merge_sources(&existing, &new);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0], "codex:s1:0-10");
        assert_eq!(merged[1], "claude_code:s2:0-5");
    }
}
