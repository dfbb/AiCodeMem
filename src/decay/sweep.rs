//! forget-sweep: score episodic pages, archive (or hard-delete) cold ones, and
//! purge over-retention archived files. Archived pages leave FTS + vector index.
use crate::config::DecaySettings;
use crate::db::Db;
use crate::decay::{age_days, parse_frontmatter, retention_score};
use crate::paths::Paths;
use crate::retrieval::fts;
use anyhow::Result;

#[derive(Debug, Default, PartialEq)]
pub struct SweepReport {
    pub scanned: usize,
    pub archived: usize,
    pub hard_deleted: usize,
    pub purged_from_archive: usize,
}

pub fn forget_sweep(db: &Db, paths: &Paths, cfg: &DecaySettings, now_ms: i64) -> Result<SweepReport> {
    let mut report = SweepReport::default();
    let wiki = paths.wiki_dir();
    let archive = paths.wiki_archive_dir();
    let hard = cfg.forget_mode == "hard";
    let mut removed_rels: Vec<String> = Vec::new();

    let mut stack = vec![wiki.clone()];
    while let Some(dir) = stack.pop() {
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
            // Never sweep the special root files.
            let rel = path.strip_prefix(&wiki).unwrap().to_string_lossy().replace('\\', "/");
            if matches!(rel.as_str(), "index.md" | "log.md" | "schema.md") {
                continue;
            }
            report.scanned += 1;
            let md = std::fs::read_to_string(&path)?;
            let mtime = file_mtime_ms(&path);
            let meta = parse_frontmatter(&md, mtime);
            if meta.pinned || !meta.tier.decays() {
                continue;
            }
            let score = retention_score(cfg.salience_default, cfg.lambda, age_days(meta.updated_at_ms, now_ms));
            if score >= cfg.cold_threshold {
                continue;
            }
            // Cold. Remove from indexes first.
            fts::remove_page(db, &rel)?;
            db.conn().execute("DELETE FROM page_embeddings WHERE page_id = ?1", rusqlite::params![rel])?;
            if hard {
                std::fs::remove_file(&path)?;
                report.hard_deleted += 1;
            } else {
                let dest = archive.join(&rel);
                std::fs::create_dir_all(dest.parent().unwrap())?;
                let dest = unique_dest(dest, now_ms);
                std::fs::rename(&path, &dest)?;
                report.archived += 1;
            }
            removed_rels.push(rel);
        }
    }

    // Drop index.md lines that link to swept pages (design doc §forget-sweep:
    // archived pages leave FTS, vector index, AND index.md — no dead links).
    if !removed_rels.is_empty() {
        remove_index_entries(&wiki.join("index.md"), &removed_rels)?;
    }

    // Retention purge of the archive.
    if cfg.archive_retention_days > 0 {
        let cutoff = now_ms - (cfg.archive_retention_days as i64) * 86_400_000;
        report.purged_from_archive += purge_archive(&archive, cutoff)?;
    }
    Ok(report)
}

/// Remove any index.md line containing a markdown link to a removed page.
fn remove_index_entries(index_path: &std::path::Path, removed_rels: &[String]) -> Result<()> {
    let Ok(index) = std::fs::read_to_string(index_path) else { return Ok(()) };
    let needles: Vec<String> = removed_rels.iter().map(|r| format!("({r})")).collect();
    let kept: Vec<&str> = index
        .lines()
        .filter(|line| !needles.iter().any(|n| line.contains(n.as_str())))
        .collect();
    let mut out = kept.join("\n");
    if index.ends_with('\n') {
        out.push('\n');
    }
    if out != index {
        crate::wiki::atomic_write(index_path, &out)?;
    }
    Ok(())
}

fn unique_dest(dest: std::path::PathBuf, now_ms: i64) -> std::path::PathBuf {
    if !dest.exists() {
        return dest;
    }
    let stem = dest.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = dest.extension().and_then(|e| e.to_str()).unwrap_or("md");
    let mut i = 0u32;
    loop {
        let name = if i == 0 {
            format!("{stem}.{now_ms}.{ext}")
        } else {
            format!("{stem}.{now_ms}.{i}.{ext}")
        };
        let candidate = dest.with_file_name(name);
        if !candidate.exists() {
            return candidate;
        }
        i += 1;
    }
}

fn purge_archive(archive: &std::path::Path, cutoff_ms: i64) -> Result<usize> {
    let mut purged = 0;
    let mut stack = vec![archive.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if !dir.exists() {
            continue;
        }
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                stack.push(path);
            } else if file_mtime_ms(&path) < cutoff_ms {
                std::fs::remove_file(&path)?;
                purged += 1;
            }
        }
    }
    Ok(purged)
}

fn file_mtime_ms(path: &std::path::Path) -> i64 {
    std::fs::metadata(path).ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DecaySettings;
    use crate::db::Db;
    use crate::paths::Paths;
    use crate::retrieval::fts;
    use tempfile::tempdir;

    fn page(paths: &Paths, rel: &str, tier: &str, updated_at_ms: i64) {
        let full = paths.wiki_dir().join(rel);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(&full, format!("---\ntier: {tier}\nupdated_at: {updated_at_ms}\n---\nbody of {rel}")).unwrap();
    }

    #[test]
    fn cold_episodic_archived_semantic_untouched() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        let db = Db::open_in_memory().unwrap();

        // now = 200 days after these updated_at; lambda 0.02 => score ~ exp(-4) ~ 0.018 < 0.20 cold
        let old = 0i64;
        page(&paths, "episodic/e.md", "episodic", old);
        page(&paths, "concepts/s.md", "semantic", old);
        fts::index_page(&db, "episodic/e.md", "body").unwrap();
        fts::index_page(&db, "concepts/s.md", "body").unwrap();

        let cfg = DecaySettings::default(); // forget_mode = archive
        let now = 200 * 86_400_000i64;
        let report = forget_sweep(&db, &paths, &cfg, now).unwrap();
        assert_eq!(report.archived, 1);
        assert_eq!(report.hard_deleted, 0);
        // episodic file moved to .archive, semantic stays
        assert!(!paths.wiki_dir().join("episodic/e.md").exists());
        assert!(paths.wiki_archive_dir().join("episodic/e.md").exists());
        assert!(paths.wiki_dir().join("concepts/s.md").exists());
        // removed from FTS
        let n: i64 = db.conn().query_row("SELECT count(*) FROM pages_fts WHERE path='episodic/e.md'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn fresh_page_survives() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        let db = Db::open_in_memory().unwrap();
        let now = 10 * 86_400_000i64;
        page(&paths, "episodic/fresh.md", "episodic", now - 86_400_000); // 1 day old
        let report = forget_sweep(&db, &paths, &DecaySettings::default(), now).unwrap();
        assert_eq!(report.archived, 0);
        assert!(paths.wiki_dir().join("episodic/fresh.md").exists());
    }

    #[test]
    fn hard_mode_deletes() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        let db = Db::open_in_memory().unwrap();
        page(&paths, "episodic/e.md", "episodic", 0);
        let cfg = DecaySettings { forget_mode: "hard".into(), ..Default::default() };
        let report = forget_sweep(&db, &paths, &cfg, 200 * 86_400_000).unwrap();
        assert_eq!(report.hard_deleted, 1);
        assert!(!paths.wiki_archive_dir().join("episodic/e.md").exists());
    }

    #[test]
    fn sweep_removes_index_md_dead_links() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        let db = Db::open_in_memory().unwrap();
        page(&paths, "episodic/cold.md", "episodic", 0);
        page(&paths, "concepts/warm.md", "semantic", 0);
        std::fs::write(
            paths.wiki_dir().join("index.md"),
            "# Index\n- [cold](episodic/cold.md) gist\n- [warm](concepts/warm.md) gist\n",
        ).unwrap();

        let report = forget_sweep(&db, &paths, &DecaySettings::default(), 200 * 86_400_000).unwrap();
        assert_eq!(report.archived, 1);
        let index = std::fs::read_to_string(paths.wiki_dir().join("index.md")).unwrap();
        assert!(!index.contains("episodic/cold.md"), "dead link dropped from index");
        assert!(index.contains("concepts/warm.md"), "surviving page keeps its entry");
        assert!(index.contains("# Index"), "non-link lines untouched");
    }
}
