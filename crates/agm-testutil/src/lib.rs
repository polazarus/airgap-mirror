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
        remove(&dir);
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
        remove(&self.0);
    }
}

/// Remove `dir` and all it holds, best effort. A directory without its
/// owner's write permission, as virtualenv leaves in its wheel cache
/// (H18), keeps its files: then every directory below is made the
/// owner's to write, and the removal tried again.
fn remove(dir: &Path) {
    if std::fs::remove_dir_all(dir).is_ok() || !dir.exists() {
        return;
    }
    writable(dir);
    let _ = std::fs::remove_dir_all(dir);
}

/// Give the owner write and search permission on `dir` and every
/// directory below it, not following links.
fn writable(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let Ok(metadata) = std::fs::symlink_metadata(dir) else {
            return;
        };
        if !metadata.is_dir() {
            return;
        }
        let mut permissions = metadata.permissions();
        permissions.set_mode(permissions.mode() | 0o700);
        let _ = std::fs::set_permissions(dir, permissions);
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                writable(&entry.path());
            }
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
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

    /// A directory its owner cannot write, as virtualenv's cache has,
    /// goes with the rest (H18).
    #[cfg(unix)]
    #[test]
    fn a_read_only_directory_goes_too() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = TestDir::new("testutil-read-only");
        let locked = dir.join("cache/locked");
        std::fs::create_dir_all(locked.join("inner")).unwrap();
        std::fs::write(locked.join("inner/file"), b"x").unwrap();
        for path in [locked.join("inner"), locked.clone()] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o500)).unwrap();
        }
        let path = dir.to_path_buf();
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
