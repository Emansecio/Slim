//! Bidirectional filesystem boundary for LSP traffic.
//!
//! Inputs from the agent and file URIs returned by a language server are both
//! canonicalized through the filesystem. A result is usable only when the
//! resolved target remains under the canonical workspace root. This rejects
//! `..`, alternate spellings and symlink/junction escapes on both Unix and
//! Windows.

use std::path::{Path, PathBuf};

use url::Url;

pub(crate) fn canonical_root(root: &Path) -> Option<PathBuf> {
    let root = std::fs::canonicalize(root).ok()?;
    root.is_dir().then_some(root)
}

#[cfg(test)]
pub(crate) fn existing_workspace_path(root: &Path, candidate: &Path) -> Option<PathBuf> {
    let root = canonical_root(root)?;
    existing_workspace_path_canonical_root(&root, candidate)
}

pub(crate) fn existing_workspace_path_canonical_root(
    canonical_root: &Path,
    candidate: &Path,
) -> Option<PathBuf> {
    let resolved = if candidate.is_relative() {
        canonical_root.join(candidate)
    } else {
        candidate.to_path_buf()
    };
    let candidate = std::fs::canonicalize(resolved).ok()?;
    candidate.starts_with(canonical_root).then_some(candidate)
}

#[cfg(test)]
pub(crate) fn url_workspace_path(root: &Path, uri: &Url) -> Option<PathBuf> {
    let candidate = uri.to_file_path().ok()?;
    existing_workspace_path(root, &candidate)
}

pub(crate) fn url_workspace_path_canonical_root(
    canonical_root: &Path,
    uri: &Url,
) -> Option<PathBuf> {
    let candidate = uri.to_file_path().ok()?;
    existing_workspace_path_canonical_root(canonical_root, &candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "slim-lsp-path-policy-{label}-{}-{nonce}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create test directory");
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn accepts_existing_file_below_root() {
        let root = TestDir::new("inside");
        let nested = root.0.join("src");
        std::fs::create_dir_all(&nested).expect("create nested");
        let file = nested.join("main.rs");
        std::fs::write(&file, "fn main() {}\n").expect("write file");
        let resolved = existing_workspace_path(&root.0, &file).expect("inside path");
        assert_eq!(
            resolved,
            std::fs::canonicalize(&file).expect("canonical file")
        );
    }

    #[test]
    fn rejects_existing_file_outside_root() {
        let root = TestDir::new("root");
        let outside = TestDir::new("outside");
        let file = outside.0.join("secret.rs");
        std::fs::write(&file, "secret\n").expect("write file");
        assert!(existing_workspace_path(&root.0, &file).is_none());
        let uri = Url::from_file_path(&file).expect("file URI");
        assert!(url_workspace_path(&root.0, &uri).is_none());
    }

    #[test]
    fn accepts_relative_path_resolved_against_canonical_root() {
        let root = TestDir::new("rel");
        let nested = root.0.join("src");
        std::fs::create_dir_all(&nested).expect("create nested");
        let file = nested.join("lib.rs");
        std::fs::write(&file, "pub fn ok() {}\n").expect("write file");
        let resolved = existing_workspace_path(&root.0, Path::new("src/lib.rs"))
            .expect("relative path inside workspace must resolve against canonical_root");
        assert_eq!(resolved, std::fs::canonicalize(&file).unwrap());
    }
}
