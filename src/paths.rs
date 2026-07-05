//! Resolve and create the `~/.aicodemem/` directory layout.
use anyhow::{Context, Result};
use std::path::PathBuf;

#[derive(Clone)]
pub struct Paths {
    pub root: PathBuf,
}

impl Paths {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn from_home() -> Result<Self> {
        if let Ok(explicit) = std::env::var("AICODEMEM_HOME") {
            return Ok(Self::new(PathBuf::from(explicit)));
        }
        let home = std::env::var("HOME").context("HOME not set")?;
        Ok(Self::new(PathBuf::from(home).join(".aicodemem")))
    }

    pub fn ensure_layout(&self) -> Result<()> {
        for dir in [
            self.root.clone(),
            self.wiki_dir(),
            self.wiki_archive_dir(),
            self.backups_dir(),
            self.log_file().parent().unwrap().to_path_buf(),
        ] {
            std::fs::create_dir_all(&dir)
                .with_context(|| format!("create dir {}", dir.display()))?;
            set_dir_0700(&dir)?;
        }
        Ok(())
    }

    pub fn settings_toml(&self) -> PathBuf { self.root.join("settings.toml") }
    pub fn master_key(&self) -> PathBuf { self.root.join("master.key") }
    pub fn web_token(&self) -> PathBuf { self.root.join("web.token") }
    pub fn db(&self) -> PathBuf { self.root.join("aicodemem.db") }
    pub fn wiki_dir(&self) -> PathBuf { self.root.join("wiki") }
    pub fn wiki_archive_dir(&self) -> PathBuf { self.wiki_dir().join(".archive") }
    pub fn backups_dir(&self) -> PathBuf { self.root.join("backups") }
    pub fn log_file(&self) -> PathBuf { self.root.join("logs").join("aicodemem.log") }
}

#[cfg(unix)]
fn set_dir_0700(dir: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}
#[cfg(not(unix))]
fn set_dir_0700(_dir: &std::path::Path) -> Result<()> { Ok(()) }

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn ensure_layout_creates_all_dirs_0700() {
        let tmp = tempdir().unwrap();
        let p = Paths::new(tmp.path().join(".aicodemem"));
        p.ensure_layout().unwrap();
        assert!(p.wiki_dir().is_dir());
        assert!(p.wiki_archive_dir().is_dir());
        assert!(p.backups_dir().is_dir());
        assert!(p.log_file().parent().unwrap().is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p.root).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }

    #[test]
    fn path_helpers_point_under_root() {
        let p = Paths::new(PathBuf::from("/x/.aicodemem"));
        assert_eq!(p.db(), PathBuf::from("/x/.aicodemem/aicodemem.db"));
        assert_eq!(p.master_key(), PathBuf::from("/x/.aicodemem/master.key"));
    }
}
