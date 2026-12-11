//! Test support shared by the workspace's crates. Only ever a
//! dev-dependency.

use std::ops::Deref;
use std::path::{Path, PathBuf};

/// A temporary directory, `$TMPDIR/agm-<tag>-<pid>`, emptied and created
/// when made and removed when dropped, so a test run leaves nothing
/// behind, even when an assertion fails and the test unwinds.
#[derive(Debug)]
pub struct TestDir(PathBuf);

impl TestDir {
    /// Make the directory for `tag`, which must be unique within one test
    /// binary.
    ///
    /// # Panics
    /// When the directory cannot be created.
    #[must_use]
    pub fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("agm-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the test directory");
        Self(dir)
    }

    /// The directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Deref for TestDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TestDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::TestDir;

    #[test]
    fn the_directory_goes_with_the_guard() {
        let dir = TestDir::new("testutil-drop");
        std::fs::write(dir.join("file"), b"x").unwrap();
        let path = dir.to_path_buf();
        assert!(path.join("file").is_file());
        drop(dir);
        assert!(!path.exists());
    }
}
