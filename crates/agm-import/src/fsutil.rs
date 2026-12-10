//! Small filesystem helpers shared by the staging area and the state
//! documents.
//!
//! A file that publishes something a reader may look at while an import
//! runs is written to a temporary file next to its final name, synced, and
//! then renamed into place (protocol §2, §5.5), so no reader ever sees a
//! half-written document.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::Error;

/// A process-wide suffix for temporary file names.
///
/// The counter keeps two concurrent writers from sharing a temporary name.
/// It never enters a stored document, so the import stays deterministic.
fn tmp_counter() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// The error used when a path has no directory or file name to build a
/// temporary name from.
fn invalid_path() -> Error {
    Error::Store(agm_core::store::Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "a path has no parent directory or file name",
    )))
}

/// Write `bytes` to `path` through a temporary file and a rename.
///
/// The temporary file lives in the same directory as `path`, so the rename
/// stays within one filesystem, and the directory is synced after the
/// rename so the publish is durable.
///
/// # Errors
/// Returns an error if the temporary file cannot be created, written,
/// synced or renamed, or if the directory cannot be synced. A temporary
/// file left behind by a failure is removed.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let directory = path.parent().ok_or_else(invalid_path)?;
    fs::create_dir_all(directory)?;
    let name = path.file_name().ok_or_else(invalid_path)?;
    let temporary = directory.join(format!(".tmp-{}-{}", name.to_string_lossy(), tmp_counter()));
    let written = (|| -> Result<(), Error> {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        sync_dir(directory)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// Sync a directory so a rename inside it is durable (Unix).
///
/// # Errors
/// Returns an error if the directory cannot be opened or synced.
pub(crate) fn sync_dir(dir: &Path) -> Result<(), Error> {
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}
