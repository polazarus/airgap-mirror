//! The staging area (protocol §2, §6.2, §6.3).
//!
//! Staging holds the blobs of a verified volume that cannot be applied
//! yet, or the payload a transition still needs. It is not part of the
//! repository state: `commit_staged` moves a blob into the main store and
//! drops its staging copy, `apply` commits a transition's blobs into the
//! main store and leaves the staging copies to `drop_pending` or the
//! caller's GC, and the whole area can be dropped at once.
//!
//! A staged blob lives at `staging/blobs/<hh>/<hex>` and is written to a
//! temporary file and renamed into place, so a reader never sees a
//! partial blob.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use agm_core::store::Hash;

use crate::error::Error;
use crate::fsutil;

/// The directory that holds the staged blobs, below [`STAGING_DIR`].
pub const BLOBS_DIR: &str = "blobs";

/// The path of the staged copy of `hash`: `blobs/<hh>/<hex>`.
#[must_use]
pub fn blob_path(staging: &Path, hash: &Hash) -> PathBuf {
    let hex = hash.to_hex();
    staging.join(BLOBS_DIR).join(&hex[..2]).join(&hex[2..])
}

/// Create the staging area and its blob directory.
///
/// # Errors
/// Returns an error if the directories cannot be created.
pub(crate) fn prepare(staging: &Path) -> Result<(), Error> {
    fs::create_dir_all(staging.join(BLOBS_DIR))?;
    Ok(())
}

/// Copy `bytes` into staging under `hash`.
///
/// The bytes are checked against `hash` first, so staging never holds a
/// blob whose content does not match its name.
///
/// # Errors
/// Returns an error if `bytes` is not the SHA-256 of `hash`, or if the
/// file cannot be written.
pub(crate) fn write(staging: &Path, hash: &Hash, bytes: &[u8]) -> Result<(), Error> {
    let actual = Hash::of(bytes);
    if actual != *hash {
        return Err(Error::Store(agm_core::store::Error::HashMismatch {
            expected: *hash,
            actual,
        }));
    }
    fsutil::write_atomic(&blob_path(staging, hash), bytes)
}

/// The directory for blobs being streamed in, below the staging area.
const INCOMING_DIR: &str = "incoming";

/// A blob streamed into staging whose hash is known but which is not
/// placed yet: [`Incoming::keep`] renames it to its staged path, and
/// dropping it removes the temporary file.
#[derive(Debug)]
pub struct Incoming {
    /// The temporary file.
    path: PathBuf,
    /// The staging area it belongs to.
    staging: PathBuf,
    /// The SHA-256 of the streamed bytes.
    hash: Hash,
    /// How many bytes were streamed.
    size: u64,
}

impl Incoming {
    /// The SHA-256 of the streamed bytes.
    #[must_use]
    pub fn hash(&self) -> Hash {
        self.hash
    }

    /// How many bytes were streamed.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Place the blob at its staged path and return whether it is new; a
    /// blob that was already staged is left as it was.
    ///
    /// # Errors
    /// Returns an error if the file cannot be renamed into place.
    pub fn keep(self) -> Result<bool, Error> {
        let hex = self.hash.to_hex();
        let directory = self.staging.join(BLOBS_DIR).join(&hex[..2]);
        let target = directory.join(&hex[2..]);
        if target.is_file() {
            return Ok(false);
        }
        fs::create_dir_all(&directory)?;
        fs::rename(&self.path, &target)?;
        fsutil::sync_dir(&directory)?;
        Ok(true)
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        // After `keep` the file is gone, and this does nothing.
        let _ = fs::remove_file(&self.path);
    }
}

/// Stream `reader` to a temporary file in staging while hashing it.
///
/// Nothing is placed until the caller, who now knows the hash, calls
/// [`Incoming::keep`].
///
/// # Errors
/// Returns an error if the reader fails or the file cannot be written.
pub(crate) fn receive(staging: &Path, mut reader: impl Read) -> Result<Incoming, Error> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let directory = staging.join(INCOMING_DIR);
    fs::create_dir_all(&directory)?;
    let path = directory.join(format!(
        "{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut incoming = Incoming {
        path,
        staging: staging.to_path_buf(),
        hash: Hash::from_bytes([0; 32]),
        size: 0,
    };
    let mut file = fs::File::create(&incoming.path)?;
    let (hash, size) = Hash::of_reader(Tee {
        reader: &mut reader,
        file: &mut file,
    })?;
    file.sync_all()?;
    incoming.hash = hash;
    incoming.size = size;
    Ok(incoming)
}

/// A reader that writes everything it reads to `file`.
struct Tee<'a, R: Read> {
    /// Where the bytes come from.
    reader: &'a mut R,
    /// Where they are copied.
    file: &'a mut fs::File,
}

impl<R: Read> Read for Tee<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.reader.read(buf)?;
        self.file.write_all(&buf[..n])?;
        Ok(n)
    }
}

/// The staged copy of `hash`, opened for reading, and its size; `None`
/// when the hash is not staged.
///
/// # Errors
/// Returns an error if the file exists but cannot be opened.
pub(crate) fn open(staging: &Path, hash: &Hash) -> Result<Option<(fs::File, u64)>, Error> {
    match fs::File::open(blob_path(staging, hash)) {
        Ok(file) => {
            let size = file.metadata()?.len();
            Ok(Some((file, size)))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The staged bytes of `hash`, or `None` when the hash is not staged.
///
/// # Errors
/// Returns an error if the staging file cannot be read for a reason other
/// than being absent.
pub(crate) fn read(staging: &Path, hash: &Hash) -> Result<Option<Vec<u8>>, Error> {
    match fs::read(blob_path(staging, hash)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Whether `hash` is staged.
#[must_use]
pub(crate) fn contains(staging: &Path, hash: &Hash) -> bool {
    blob_path(staging, hash).is_file()
}

/// Remove the staged copy of `hash`.
///
/// Removing a blob that is not staged is not an error.
///
/// # Errors
/// Returns an error if the file cannot be removed for a reason other than
/// being absent.
pub(crate) fn remove(staging: &Path, hash: &Hash) -> Result<(), Error> {
    match fs::remove_file(blob_path(staging, hash)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Every staged blob, by the hash its path names, sorted. A file whose
/// path is not a hash is not a staged blob and is left out.
///
/// # Errors
/// Returns an error if the blob directory cannot be read.
pub(crate) fn list(staging: &Path) -> Result<Vec<Hash>, Error> {
    let mut hashes = Vec::new();
    let shards = match fs::read_dir(staging.join(BLOBS_DIR)) {
        Ok(shards) => shards,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(hashes),
        Err(error) => return Err(error.into()),
    };
    for shard in shards {
        let shard = shard?;
        if !shard.file_type()?.is_dir() {
            continue;
        }
        let prefix = shard.file_name().to_string_lossy().into_owned();
        for file in fs::read_dir(shard.path())? {
            let rest = file?.file_name().to_string_lossy().into_owned();
            if let Ok(hash) = Hash::from_hex(&format!("{prefix}{rest}")) {
                hashes.push(hash);
            }
        }
    }
    hashes.sort_unstable();
    Ok(hashes)
}

/// Remove the whole staging area and return how many blobs were dropped.
///
/// The staging directory is recreated empty, so the store stays usable.
///
/// # Errors
/// Returns an error if the staging area cannot be read or removed.
pub(crate) fn drop(staging: &Path) -> Result<u64, Error> {
    let blobs = staging.join(BLOBS_DIR);
    let mut count = 0u64;
    count_blobs(&blobs, &mut count)?;
    match fs::remove_dir_all(staging) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    fs::create_dir_all(staging.join(BLOBS_DIR))?;
    fsutil::sync_dir(staging)?;
    Ok(count)
}

/// Count the regular files under `dir`, following the shard directories.
fn count_blobs(dir: &Path, count: &mut u64) -> Result<(), Error> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            // Blobs live at `blobs/<hh>/<hex>`, so the shards are
            // directories and the blobs are the files below them.
            count_blobs(&entry.path(), count)?;
        } else if file_type.is_file() {
            *count += 1;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use agm_core::store::Hash;

    use super::{blob_path, drop, prepare, read, write};

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agm-import-staging-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create the staging directory");
        dir
    }

    #[test]
    fn write_read_and_drop() {
        let staging = temp_dir("area");
        prepare(&staging).expect("prepare");
        let bytes = b"staged blob";
        let hash = Hash::of(bytes);
        write(&staging, &hash, bytes).expect("write");
        assert!(blob_path(&staging, &hash).is_file());
        assert_eq!(
            read(&staging, &hash).expect("read").as_deref(),
            Some(&bytes[..])
        );
        assert!(
            read(&staging, &Hash::of(b"absent"))
                .expect("read absent")
                .is_none()
        );
        // A hash that does not match the bytes leaves nothing behind.
        let wrong = Hash::of(b"something else");
        assert!(write(&staging, &hash, b"other").is_err());
        assert!(!blob_path(&staging, &wrong).exists());
        // The blob directory holds only the blob, no temporary file.
        let entries = fs::read_dir(blob_path(&staging, &hash).parent().expect("parent"))
            .expect("read the shard")
            .count();
        assert_eq!(entries, 1);
        assert_eq!(drop(&staging).expect("drop"), 1);
        assert!(!blob_path(&staging, &hash).exists());
        assert_eq!(drop(&staging).expect("drop empty"), 0);
        let _ = fs::remove_dir_all(&staging);
    }
}
