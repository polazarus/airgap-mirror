//! Writing the documents of the staging area and the state.
//!
//! A file that publishes something a reader may look at while an import
//! runs is written atomically (`agm_core::fsio::write_atomic`, protocol
//! §2, §5.5), so no reader ever sees a half-written document.

use std::fs;
use std::path::Path;

use crate::error::Error;

/// Write `bytes` to `path` atomically, creating its directory first.
///
/// # Errors
/// Returns an error if the directory cannot be created or the write fails.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    agm_core::fsio::write_atomic(path, bytes)?;
    Ok(())
}
