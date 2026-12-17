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
        let dir = Self::unmade(tag);
        std::fs::create_dir_all(&dir.0).expect("create the test directory");
        dir
    }

    /// The path for `tag`, as [`Self::new`], emptied but not made: for a
    /// directory the code under test makes itself, such as a store or an
    /// export's output. It is removed when dropped all the same.
    #[must_use]
    pub fn unmade(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("agm-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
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

    #[test]
    fn an_unmade_directory_is_not_there_until_made_and_goes_all_the_same() {
        let dir = TestDir::unmade("testutil-unmade");
        let path = dir.to_path_buf();
        assert!(!path.exists());
        std::fs::create_dir_all(path.join("sub")).unwrap();
        drop(dir);
        assert!(!path.exists());
    }
}
