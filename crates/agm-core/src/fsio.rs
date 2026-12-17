//! Reading a file under a size bound, and writing one atomically.
//!
//! Every read of a file that comes from transfer media or from upstream is
//! bounded (AGENTS.md, "Strict parsing"), and a document a reader may look
//! at while it changes is written next to its final name, synced, then
//! renamed into place, so no reader sees half of it (protocol §2, §5.5).

use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Why [`read_bounded`] failed.
#[derive(Debug)]
pub enum BoundedError {
    /// The file does not exist.
    Missing,
    /// The file is larger than the bound, in bytes.
    TooLarge {
        /// The bound.
        limit: u64,
    },
    /// Opening or reading failed.
    Io(io::Error),
}

impl fmt::Display for BoundedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => write!(f, "missing"),
            Self::TooLarge { limit } => write!(f, "larger than {limit} bytes"),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for BoundedError {}

/// Read the whole file at `path`, refusing one larger than `limit` bytes
/// without reading past `limit + 1`: a file that grows while it is read
/// is still refused, and nothing larger is ever held.
///
/// # Errors
/// Returns [`BoundedError::Missing`] when there is no file,
/// [`BoundedError::TooLarge`] when it is larger than `limit`, and
/// [`BoundedError::Io`] when it cannot be read.
pub fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, BoundedError> {
    let file = fs::File::open(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            BoundedError::Missing
        } else {
            BoundedError::Io(error)
        }
    })?;
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(BoundedError::Io)?;
    if bytes.len() as u64 > limit {
        return Err(BoundedError::TooLarge { limit });
    }
    Ok(bytes)
}

/// A process-wide suffix for temporary file names, so two writers of one
/// path never share one. It never enters what is written.
fn tmp_counter() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// Write `bytes` to `path` through a temporary file beside it: written,
/// synced, renamed into place, then the directory synced, so the file is
/// either the old one or the new one, also after a crash. The directory
/// must exist. A temporary file left by a failure is removed.
///
/// # Errors
/// Returns the error of the step that failed; `InvalidInput` when `path`
/// has no directory or file name.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_with(path, |file| file.write_all(bytes))
}

/// [`write_atomic`], the contents written by `write` through a buffer, so
/// a large document is never whole in memory (E11).
///
/// # Errors
/// As [`write_atomic`], and the error of `write`.
pub fn write_atomic_with(
    path: &Path,
    write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no directory or file name", path.display()),
        )
    };
    let directory = path.parent().ok_or_else(invalid)?;
    let name = path.file_name().ok_or_else(invalid)?;
    let directory = if directory.as_os_str().is_empty() {
        Path::new(".")
    } else {
        directory
    };
    let temporary = directory.join(format!(
        ".tmp-{}-{}-{}",
        name.to_string_lossy(),
        std::process::id(),
        tmp_counter()
    ));
    let written = (|| {
        let mut file = io::BufWriter::new(fs::File::create(&temporary)?);
        write(&mut file)?;
        let file = file.into_inner().map_err(io::IntoInnerError::into_error)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        sync_dir(directory)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// Sync a directory, so a rename inside it is durable.
///
/// # Errors
/// Returns the error when the directory cannot be opened or synced.
pub fn sync_dir(directory: &Path) -> io::Result<()> {
    fs::File::open(directory)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agm_testutil::TestDir;

    #[test]
    fn a_bounded_read_takes_up_to_the_limit_and_refuses_more() {
        let dir = TestDir::new("fsio-bounded");
        let path = dir.path().join("f");
        fs::write(&path, b"12345").unwrap();
        assert_eq!(read_bounded(&path, 5).unwrap(), b"12345");
        assert!(matches!(
            read_bounded(&path, 4),
            Err(BoundedError::TooLarge { limit: 4 })
        ));
        assert!(matches!(
            read_bounded(&dir.path().join("none"), 5),
            Err(BoundedError::Missing)
        ));
        assert!(matches!(
            read_bounded(dir.path(), 5),
            Err(BoundedError::Io(_))
        ));
        assert_eq!(
            read_bounded(&path, 4).unwrap_err().to_string(),
            "larger than 4 bytes"
        );
    }

    #[test]
    fn an_atomic_write_replaces_the_file_and_leaves_nothing_else() {
        let dir = TestDir::new("fsio-atomic");
        let path = dir.path().join("doc.json");
        write_atomic(&path, b"one").unwrap();
        write_atomic(&path, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["doc.json"]);
        // A missing directory fails, and leaves nothing.
        let error = write_atomic(&dir.path().join("no/doc.json"), b"x").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!dir.path().join("no").exists());
        // A path that is a directory fails at the rename, and the
        // temporary file is gone.
        fs::create_dir(dir.path().join("sub")).unwrap();
        assert!(write_atomic(&dir.path().join("sub"), b"x").is_err());
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().all(|name| !name.starts_with(".tmp-")),
            "{names:?}"
        );
    }
}
