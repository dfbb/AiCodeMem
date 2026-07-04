//! scan --reset: back up the wiki, then wipe wiki files + SQLite derived state.
use crate::paths::Paths;
use anyhow::{Context, Result};
use std::path::PathBuf;

pub fn backup_wiki(paths: &Paths, now_ms: i64) -> Result<PathBuf> {
    let dest = paths.backups_dir().join(format!("wiki-{now_ms}.tar.gz"));
    std::fs::create_dir_all(paths.backups_dir())?;
    let file = create_0600(&dest)?;
    let enc = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut tar = tar::Builder::new(enc);
    if paths.wiki_dir().is_dir() {
        tar.append_dir_all("wiki", paths.wiki_dir()).context("archive wiki")?;
    }
    tar.into_inner()?.finish()?;
    Ok(dest)
}

/// Back up (unless `backup=false`), delete the wiki dir and the SQLite file,
/// then re-create the empty layout + schema. Returns the backup path if made.
pub fn reset_all(paths: &Paths, now_ms: i64, backup: bool) -> Result<Option<PathBuf>> {
    let archive = if backup { Some(backup_wiki(paths, now_ms)?) } else { None };
    if paths.wiki_dir().exists() {
        std::fs::remove_dir_all(paths.wiki_dir())?;
    }
    if paths.db().exists() {
        std::fs::remove_file(paths.db())?;
        // Remove WAL sidecars if present.
        for ext in ["-wal", "-shm"] {
            let side = paths.db().with_file_name(format!("aicodemem.db{ext}"));
            let _ = std::fs::remove_file(side);
        }
    }
    paths.ensure_layout()?;
    // Recreate schema.
    let _ = crate::db::Db::open(&paths.db())?;
    Ok(archive)
}

#[cfg(unix)]
fn create_0600(path: &std::path::Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    Ok(std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?)
}
#[cfg(not(unix))]
fn create_0600(path: &std::path::Path) -> Result<std::fs::File> {
    Ok(std::fs::File::create(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Paths;
    use tempfile::tempdir;

    #[test]
    fn backup_then_reset_clears_wiki_and_db() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        std::fs::write(paths.wiki_dir().join("index.md"), "content").unwrap();
        let db = crate::db::Db::open(&paths.db()).unwrap();
        db.conn().execute("INSERT INTO pages_fts(path, body) VALUES ('a.md','x')", []).unwrap();
        drop(db);

        let archive = reset_all(&paths, 1234, true).unwrap().unwrap();
        assert!(archive.exists(), "backup archive created");
        assert!(archive.to_string_lossy().contains("wiki-1234"));
        // wiki wiped (re-created empty layout), db metadata cleared
        assert!(!paths.wiki_dir().join("index.md").exists());
        let db2 = crate::db::Db::open(&paths.db()).unwrap();
        let n: i64 = db2.conn().query_row("SELECT count(*) FROM pages_fts", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn reset_without_backup_returns_none() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join(".aicodemem"));
        paths.ensure_layout().unwrap();
        assert!(reset_all(&paths, 1, false).unwrap().is_none());
    }
}
