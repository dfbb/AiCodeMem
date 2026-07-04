//! Path safety: resolve a relative path under an allowed root, rejecting `..`
//! and symlink escapes. Design doc §"安全边界" (lines 609–621).

use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

/// Resolve `rel` relative to `allowed_root` and verify the result stays inside
/// the canonical `allowed_root`. Rejects absolute paths, `..` traversals, and
/// symlinks that point outside the root.
pub fn resolve_write_path(allowed_root: &Path, rel: &str) -> Result<PathBuf> {
    let rel_path = Path::new(rel);

    // Reject absolute paths outright.
    if rel_path.is_absolute() {
        bail!("relative path required, got absolute: {rel}");
    }

    // Canonicalize the allowed root (must exist).
    let canon_root = std::fs::canonicalize(allowed_root)
        .map_err(|e| anyhow::anyhow!("cannot canonicalize root {}: {e}", allowed_root.display()))?;

    // Build the target by joining.
    let target = canon_root.join(rel_path);

    // Normalize without requiring the path to exist: walk components, resolving
    // `.` and `..` lexically, then confirm no escapes.
    let mut normalized = PathBuf::new();
    for component in target.components() {
        match component {
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    bail!("path escapes root: {rel}");
                }
            }
            std::path::Component::CurDir => {}
            c => normalized.push(c),
        }
    }

    // If the path exists, canonicalize it to catch symlink escapes.
    let resolved = if normalized.exists() {
        std::fs::canonicalize(&normalized)
            .map_err(|e| anyhow::anyhow!("canonicalize {}: {e}", normalized.display()))?
    } else {
        // For a non-existent path: canonicalize the nearest existing parent and
        // rejoin the remaining (already vetted) suffix.
        let mut existing = normalized.clone();
        let mut suffix = Vec::new();
        while !existing.exists() && existing.parent().is_some() {
            if let Some(name) = existing.file_name() {
                suffix.push(name.to_os_string());
            }
            existing.pop();
        }
        let mut canon_parent = std::fs::canonicalize(&existing)
            .map_err(|e| anyhow::anyhow!("canonicalize parent {}: {e}", existing.display()))?;
        for part in suffix.into_iter().rev() {
            canon_parent.push(part);
        }
        canon_parent
    };

    // Final prefix check.
    if !resolved.starts_with(&canon_root) {
        bail!("path escapes allowed root: {rel}");
    }

    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn allows_path_inside_root_new_file() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let p = resolve_write_path(root, "sub/memory.md").unwrap();
        assert!(p.starts_with(std::fs::canonicalize(root).unwrap()));
    }

    #[test]
    fn rejects_dotdot_escape() {
        let tmp = tempdir().unwrap();
        assert!(resolve_write_path(tmp.path(), "../evil.md").is_err());
        assert!(resolve_write_path(tmp.path(), "a/../../evil.md").is_err());
    }

    #[test]
    fn rejects_absolute() {
        let tmp = tempdir().unwrap();
        assert!(resolve_write_path(tmp.path(), "/etc/passwd").is_err());
    }

    #[test]
    fn real_existing_path_inside_root() {
        let tmp = tempdir().unwrap();
        let file = tmp.path().join("real.md");
        std::fs::write(&file, "x").unwrap();
        let p = resolve_write_path(tmp.path(), "real.md").unwrap();
        assert_eq!(p, std::fs::canonicalize(&file).unwrap());
    }
}
