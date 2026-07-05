//! 活跃项目追踪：cwd→root 向父级查找、upsert first/last_seen、候选 + 超期查询。
use crate::db::Db;
use crate::projector::detect::{detect_project, ProjectKind};
use anyhow::Result;
use rusqlite::params;
use std::path::{Path, PathBuf};

pub fn find_project_root(cwd: &Path) -> Option<(PathBuf, ProjectKind)> {
    let mut cur = cwd;
    loop {
        if let Some(kind) = detect_project(cur) {
            let root = std::fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
            return Some((root, kind));
        }
        cur = cur.parent()?;
    }
}

pub fn record_active_project(db: &Db, root: &Path, kind: ProjectKind, now_ms: i64) -> Result<()> {
    let r = root.to_string_lossy();
    db.conn().execute(
        "INSERT INTO active_projects(root, kind, first_seen_ms, last_seen_ms) VALUES (?1,?2,?3,?3)\
         ON CONFLICT(root) DO UPDATE SET last_seen_ms=?3, kind=?2",
        params![r.as_ref(), kind.as_str(), now_ms],
    )?;
    Ok(())
}

pub fn projection_candidates(
    db: &Db,
    recency_days: u32,
    now_ms: i64,
) -> Result<Vec<(PathBuf, ProjectKind)>> {
    let cutoff = now_ms - (recency_days as i64) * 86_400_000;
    let mut stmt = db
        .conn()
        .prepare("SELECT root, kind FROM active_projects WHERE last_seen_ms >= ?1")?;
    let rows = stmt
        .query_map(params![cutoff], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .filter_map(|x| x.ok())
        .map(|(root, kind)| (PathBuf::from(root), ProjectKind::from_str(&kind)))
        .collect();
    Ok(rows)
}

pub fn stale_projects(db: &Db, recency_days: u32, now_ms: i64) -> Result<Vec<PathBuf>> {
    let cutoff = now_ms - (recency_days as i64) * 86_400_000;
    let mut stmt = db
        .conn()
        .prepare("SELECT root FROM active_projects WHERE last_seen_ms < ?1")?;
    let rows = stmt
        .query_map(params![cutoff], |r| r.get::<_, String>(0))?
        .filter_map(|x| x.ok())
        .map(PathBuf::from)
        .collect();
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn find_root_walks_up_from_subdir() {
        let tmp = tempdir().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[package]").unwrap();
        let sub = tmp.path().join("src/deep");
        std::fs::create_dir_all(&sub).unwrap();
        let (root, kind) = find_project_root(&sub).unwrap();
        assert_eq!(root, std::fs::canonicalize(tmp.path()).unwrap());
        assert_eq!(kind, ProjectKind::Rust);
        // 无标记目录 → None
        let bare = tempdir().unwrap();
        assert!(find_project_root(bare.path()).is_none());
    }

    #[test]
    fn candidates_and_stale_split_by_last_seen() {
        let db = Db::open_in_memory().unwrap();
        let day = 86_400_000i64;
        let now = 100 * day;
        record_active_project(&db, Path::new("/fresh"), ProjectKind::Rust, now - 5 * day).unwrap();
        record_active_project(&db, Path::new("/old"), ProjectKind::Node, now - 40 * day).unwrap();
        let cand: Vec<_> = projection_candidates(&db, 30, now)
            .unwrap()
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        assert!(
            cand.contains(&PathBuf::from("/fresh")) && !cand.contains(&PathBuf::from("/old"))
        );
        let stale = stale_projects(&db, 30, now).unwrap();
        assert!(
            stale.contains(&PathBuf::from("/old")) && !stale.contains(&PathBuf::from("/fresh"))
        );
    }

    #[test]
    fn record_upserts_last_seen() {
        let db = Db::open_in_memory().unwrap();
        record_active_project(&db, Path::new("/p"), ProjectKind::Rust, 100).unwrap();
        record_active_project(&db, Path::new("/p"), ProjectKind::Rust, 500).unwrap();
        let (first, last): (i64, i64) = db
            .conn()
            .query_row(
                "SELECT first_seen_ms, last_seen_ms FROM active_projects WHERE root='/p'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((first, last), (100, 500), "first_seen preserved, last_seen bumped");
    }
}
