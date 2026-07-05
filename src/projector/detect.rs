//! Confirmed project root detection. Design doc §"项目模式" step 1 (line 581)
//! + §"安全边界" project-root confirmation (line 618).

use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectKind {
    Rust,
    Node,
    Python,
    Go,
    Java,
    Unknown,
}

impl ProjectKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProjectKind::Rust => "rust",
            ProjectKind::Node => "node",
            ProjectKind::Python => "python",
            ProjectKind::Go => "go",
            ProjectKind::Java => "java",
            ProjectKind::Unknown => "unknown",
        }
    }
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> ProjectKind {
        match s {
            "rust" => ProjectKind::Rust,
            "node" => ProjectKind::Node,
            "python" => ProjectKind::Python,
            "go" => ProjectKind::Go,
            "java" => ProjectKind::Java,
            _ => ProjectKind::Unknown,
        }
    }
}

/// Return `Some(kind)` if `root` is a confirmed project directory, `None` otherwise.
/// Checks for well-known manifest files and `.git`. A bare directory with no
/// markers returns `None`.
pub fn detect_project(root: &Path) -> Option<ProjectKind> {
    if !root.is_dir() {
        return None;
    }

    if root.join("Cargo.toml").exists() {
        return Some(ProjectKind::Rust);
    }
    if root.join("package.json").exists() {
        return Some(ProjectKind::Node);
    }
    if root.join("pyproject.toml").exists() || root.join("setup.py").exists() {
        return Some(ProjectKind::Python);
    }
    if root.join("go.mod").exists() {
        return Some(ProjectKind::Go);
    }
    if root.join("pom.xml").exists() || root.join("build.gradle").exists() {
        return Some(ProjectKind::Java);
    }
    if root.join(".git").exists() {
        return Some(ProjectKind::Unknown);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn detects_rust_and_node() {
        let tmp = tempdir().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[package]").unwrap();
        assert!(matches!(detect_project(tmp.path()), Some(ProjectKind::Rust)));

        let tmp2 = tempdir().unwrap();
        std::fs::write(tmp2.path().join("package.json"), "{}").unwrap();
        assert!(matches!(detect_project(tmp2.path()), Some(ProjectKind::Node)));
    }

    #[test]
    fn git_only_is_unknown_but_confirmed() {
        let tmp = tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        assert!(matches!(detect_project(tmp.path()), Some(ProjectKind::Unknown)));
    }

    #[test]
    fn bare_dir_is_not_a_project() {
        let tmp = tempdir().unwrap();
        assert!(detect_project(tmp.path()).is_none());
    }

    #[test]
    fn nonexistent_is_none() {
        assert!(detect_project(std::path::Path::new("/nonexistent/xyz")).is_none());
    }

    #[test]
    fn kind_str_roundtrip() {
        for k in [ProjectKind::Rust, ProjectKind::Node, ProjectKind::Python,
                  ProjectKind::Go, ProjectKind::Java, ProjectKind::Unknown] {
            assert_eq!(ProjectKind::from_str(k.as_str()), k);
        }
    }

    #[test]
    fn detects_python_and_go_and_java() {
        let tmp = tempdir().unwrap();
        std::fs::write(tmp.path().join("pyproject.toml"), "").unwrap();
        assert!(matches!(detect_project(tmp.path()), Some(ProjectKind::Python)));

        let tmp2 = tempdir().unwrap();
        std::fs::write(tmp2.path().join("go.mod"), "").unwrap();
        assert!(matches!(detect_project(tmp2.path()), Some(ProjectKind::Go)));

        let tmp3 = tempdir().unwrap();
        std::fs::write(tmp3.path().join("pom.xml"), "").unwrap();
        assert!(matches!(detect_project(tmp3.path()), Some(ProjectKind::Java)));
    }
}
