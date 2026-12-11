//! The staging area (protocol §2, §6.2, §6.3).
//!
//! Staging holds the blobs of a verified volume that cannot be applied
//! yet, or the payload a transition still needs. It is not part of the
//! repository state: `commit_staged` moves a blob into the main store and
//! drops its staging copy, `apply` commits a transition's blobs into the
//! main store and leaves the staging copies to `prune_staging` or
//! `drop_pending`, and the whole area can be dropped at once.
//!
//! The staged blobs are a store of their own, `staging/blobs/`, laid out
//! like the main one (DESIGN §3.1): a blob under the inline limit is a
//! database entry, a larger one a file. A file per small blob would cost an
//! inode, two fsyncs and a rename each (check C5), so small blobs are
//! buffered in memory and written in batches of up to [`FLUSH_BYTES`], one
//! transaction each. Every read flushes first, and so does
//! `ImportStore::stage_volume`: a volume is staged only once its blobs are
//! durable.
//!
//! A large blob is streamed to `staging/incoming/` while it is hashed and
//! renamed into the staging store once the caller keeps it, so a reader
//! never sees a partial blob.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use agm_core::store::{BlobReader, DEFAULT_INLINE_MAX, Hash, Store};

use crate::error::Error;

/// The directory of the staging store, below the staging area.
pub const BLOBS_DIR: &str = "blobs";

/// The directory for large blobs being streamed in.
pub const INCOMING_DIR: &str = "incoming";

/// How many bytes of small blobs wait in memory before they are written.
pub const FLUSH_BYTES: usize = 8 * 1024 * 1024;

/// The staged blobs: a store, and the small blobs not written to it yet.
pub(crate) struct Staging {
    /// The staging area.
    root: PathBuf,
    /// The staging store, `blobs/` below the area.
    store: Store,
    /// Small blobs kept but not written yet.
    pending: Mutex<Pending>,
}

/// Small blobs waiting for the next flush.
#[derive(Default)]
struct Pending {
    /// The blobs, by hash.
    blobs: BTreeMap<Hash, Vec<u8>>,
    /// Their total size.
    bytes: usize,
}

impl Staging {
    /// Open the staging area in `root`, creating it if needed.
    ///
    /// # Errors
    /// Returns an error if a directory or the staging store cannot be
    /// created.
    pub(crate) fn open(root: &Path) -> Result<Self, Error> {
        fs::create_dir_all(root.join(INCOMING_DIR))?;
        let store = Store::open(&root.join(BLOBS_DIR))?;
        Ok(Self {
            root: root.to_path_buf(),
            store,
            pending: Mutex::new(Pending::default()),
        })
    }

    /// The pending blobs. A panic while they were held cannot leave them
    /// inconsistent, so a poisoned lock is taken over.
    fn pending(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Copy `bytes` into staging under `hash`.
    ///
    /// The bytes are checked against `hash` first, so staging never holds a
    /// blob whose content does not match its name.
    ///
    /// # Errors
    /// Returns an error if `bytes` is not the SHA-256 of `hash`, or if the
    /// blob cannot be written.
    pub(crate) fn write(&self, hash: &Hash, bytes: &[u8]) -> Result<(), Error> {
        let actual = Hash::of(bytes);
        if actual != *hash {
            return Err(Error::Store(agm_core::store::Error::HashMismatch {
                expected: *hash,
                actual,
            }));
        }
        if bytes.len() < DEFAULT_INLINE_MAX {
            self.add(actual, bytes.to_vec())?;
            return Ok(());
        }
        self.store.insert(&actual, bytes)?;
        Ok(())
    }

    /// Stream `reader` into staging while hashing it.
    ///
    /// A blob under the inline limit is held in memory; a larger one is
    /// written to a temporary file in `incoming/` and synced. Nothing is
    /// staged until the caller, who now knows the hash, calls
    /// [`Staging::keep`].
    ///
    /// # Errors
    /// Returns an error if the reader fails or the file cannot be written.
    pub(crate) fn receive(&self, mut reader: impl Read) -> Result<Incoming, Error> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let mut head = Vec::new();
        (&mut reader)
            .take(DEFAULT_INLINE_MAX as u64)
            .read_to_end(&mut head)?;
        if head.len() < DEFAULT_INLINE_MAX {
            return Ok(Incoming {
                hash: Hash::of(&head),
                size: head.len() as u64,
                body: Body::Bytes(head),
            });
        }
        let path = self.root.join(INCOMING_DIR).join(format!(
            "{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        // From here on, dropping `incoming` removes the file.
        let mut incoming = Incoming {
            hash: Hash::from_bytes([0; 32]),
            size: 0,
            body: Body::File(path),
        };
        let Body::File(path) = &incoming.body else {
            unreachable!("the body was just made a file");
        };
        let mut file = fs::File::create(path)?;
        let (hash, size) = Hash::of_reader(Tee {
            reader: std::io::Cursor::new(head).chain(reader),
            file: &mut file,
        })?;
        file.sync_all()?;
        incoming.hash = hash;
        incoming.size = size;
        Ok(incoming)
    }

    /// Stage a received blob and return whether it is new; a blob that is
    /// already staged is left as it was.
    ///
    /// # Errors
    /// Returns an error if the blob cannot be written.
    pub(crate) fn keep(&self, mut incoming: Incoming) -> Result<bool, Error> {
        if self.contains(&incoming.hash)? {
            return Ok(false);
        }
        match std::mem::replace(&mut incoming.body, Body::Bytes(Vec::new())) {
            Body::Bytes(bytes) => self.add(incoming.hash, bytes),
            Body::File(path) => Ok(self.store.adopt_file(&incoming.hash, &path)?),
        }
    }

    /// Add a small blob to the pending batch, writing the batch when it is
    /// full, and return whether the blob is new.
    fn add(&self, hash: Hash, bytes: Vec<u8>) -> Result<bool, Error> {
        let full = {
            let mut pending = self.pending();
            let size = bytes.len();
            if pending.blobs.insert(hash, bytes).is_some() {
                return Ok(false);
            }
            pending.bytes += size;
            pending.bytes >= FLUSH_BYTES
        };
        if full {
            self.flush()?;
        }
        Ok(true)
    }

    /// Write the pending small blobs in one transaction.
    ///
    /// # Errors
    /// Returns an error if the transaction cannot be committed; the blobs
    /// stay pending then.
    pub(crate) fn flush(&self) -> Result<(), Error> {
        let mut pending = self.pending();
        if pending.blobs.is_empty() {
            return Ok(());
        }
        let mut txn = self.store.begin_write()?;
        for (hash, bytes) in &pending.blobs {
            txn.insert(hash, bytes)?;
        }
        txn.commit()?;
        *pending = Pending::default();
        Ok(())
    }

    /// Whether `hash` is staged.
    ///
    /// # Errors
    /// Returns an error if the staging store cannot be read.
    pub(crate) fn contains(&self, hash: &Hash) -> Result<bool, Error> {
        if self.pending().blobs.contains_key(hash) {
            return Ok(true);
        }
        Ok(self.store.contains(hash)?)
    }

    /// The staged blob `hash`, opened for reading, or `None` when it is
    /// not staged.
    ///
    /// # Errors
    /// Returns an error if the pending blobs cannot be written or the blob
    /// cannot be opened.
    pub(crate) fn open_blob(&self, hash: &Hash) -> Result<Option<BlobReader>, Error> {
        self.flush()?;
        Ok(self.store.open_blob(hash)?)
    }

    /// The staged bytes of `hash`, or `None` when it is not staged.
    ///
    /// # Errors
    /// Returns an error if the blob cannot be read.
    pub(crate) fn read(&self, hash: &Hash) -> Result<Option<Vec<u8>>, Error> {
        if let Some(bytes) = self.pending().blobs.get(hash) {
            return Ok(Some(bytes.clone()));
        }
        Ok(self.store.get(hash)?)
    }

    /// Remove the staged copies of `hashes`, in one transaction. A hash
    /// that is not staged is not an error.
    ///
    /// # Errors
    /// Returns an error if a blob cannot be removed.
    pub(crate) fn remove_all(&self, hashes: &[Hash]) -> Result<(), Error> {
        {
            let mut pending = self.pending();
            for hash in hashes {
                if let Some(bytes) = pending.blobs.remove(hash) {
                    pending.bytes -= bytes.len();
                }
            }
        }
        let mut txn = self.store.begin_write()?;
        for hash in hashes {
            txn.remove(hash)?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Every staged blob, sorted.
    ///
    /// # Errors
    /// Returns an error if the pending blobs cannot be written or the
    /// staging store cannot be read.
    pub(crate) fn list(&self) -> Result<Vec<Hash>, Error> {
        self.flush()?;
        Ok(self.store.list()?)
    }

    /// Remove every staged blob and every half-received one, and return
    /// how many blobs were dropped.
    ///
    /// # Errors
    /// Returns an error if the staging store cannot be read or a blob
    /// cannot be removed.
    pub(crate) fn clear(&self) -> Result<u64, Error> {
        let hashes = self.list()?;
        self.remove_all(&hashes)?;
        let incoming = self.root.join(INCOMING_DIR);
        match fs::remove_dir_all(&incoming) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        fs::create_dir_all(&incoming)?;
        Ok(hashes.len() as u64)
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // Best effort: what is lost here comes back with the volume.
        let _ = self.flush();
    }
}

/// A blob received into staging whose hash is known but which is not
/// staged yet: [`ImportStore::keep`](crate::ImportStore::keep) stages it,
/// and dropping it discards it.
#[derive(Debug)]
pub struct Incoming {
    /// The SHA-256 of the received bytes.
    hash: Hash,
    /// How many bytes were received.
    size: u64,
    /// Where the bytes are.
    body: Body,
}

/// Where a received blob's bytes are.
#[derive(Debug)]
enum Body {
    /// In memory: a blob under the inline limit.
    Bytes(Vec<u8>),
    /// In a temporary file in `incoming/`.
    File(PathBuf),
}

impl Incoming {
    /// The SHA-256 of the received bytes.
    #[must_use]
    pub fn hash(&self) -> Hash {
        self.hash
    }

    /// How many bytes were received.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.size
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        // After `keep` the file is gone, or the body is no longer a file.
        if let Body::File(path) = &self.body {
            let _ = fs::remove_file(path);
        }
    }
}

/// A reader that writes everything it reads to `file`.
struct Tee<'a, R: Read> {
    /// Where the bytes come from.
    reader: R,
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

#[cfg(test)]
mod tests {
    use std::fs;

    use agm_core::store::{DEFAULT_INLINE_MAX, Hash};

    use super::{FLUSH_BYTES, INCOMING_DIR, Staging};

    #[test]
    fn write_read_and_clear() {
        let dir = agm_testutil::TestDir::new("import-staging-area");
        let staging = Staging::open(&dir).expect("open");
        let bytes = b"staged blob";
        let hash = Hash::of(bytes);
        staging.write(&hash, bytes).expect("write");
        assert!(staging.contains(&hash).expect("contains"));
        assert_eq!(
            staging.read(&hash).expect("read").as_deref(),
            Some(&bytes[..])
        );
        assert!(
            staging
                .read(&Hash::of(b"absent"))
                .expect("read absent")
                .is_none()
        );
        // A hash that does not match the bytes leaves nothing behind.
        let wrong = Hash::of(b"something else");
        assert!(staging.write(&wrong, b"other").is_err());
        assert!(!staging.contains(&wrong).expect("contains"));
        assert_eq!(staging.list().expect("list"), vec![hash]);
        assert_eq!(staging.clear().expect("clear"), 1);
        assert!(!staging.contains(&hash).expect("contains"));
        assert_eq!(staging.clear().expect("clear empty"), 0);
    }

    #[test]
    fn small_blobs_wait_in_memory_and_survive_a_reopen() {
        let dir = agm_testutil::TestDir::new("import-staging-batch");
        let hashes: Vec<Hash> = {
            let staging = Staging::open(&dir).expect("open");
            (0..10u8)
                .map(|i| {
                    let incoming = staging.receive(&[i; 100][..]).expect("receive");
                    let hash = incoming.hash();
                    assert!(staging.keep(incoming).expect("keep"));
                    hash
                })
                .collect()
            // Dropped: the pending blobs are written.
        };
        let staging = Staging::open(&dir).expect("reopen");
        for hash in &hashes {
            assert!(staging.contains(hash).expect("contains"));
        }
        // Keeping one again is not new.
        let again = staging.receive(&[0u8; 100][..]).expect("receive");
        assert!(!staging.keep(again).expect("keep"));
        // A full batch is written without waiting for a read.
        let big = vec![7u8; DEFAULT_INLINE_MAX - 1];
        let mut count = 0;
        for i in 0..=FLUSH_BYTES / big.len() {
            let mut bytes = big.clone();
            bytes[..8].copy_from_slice(&(i as u64).to_le_bytes());
            staging.write(&Hash::of(&bytes), &bytes).expect("write");
            count += 1;
        }
        assert!(staging.pending().blobs.len() < count);
    }

    #[test]
    fn a_large_blob_is_a_file_until_kept() {
        let dir = agm_testutil::TestDir::new("import-staging-large");
        let staging = Staging::open(&dir).expect("open");
        let bytes = vec![3u8; DEFAULT_INLINE_MAX * 3 + 1];
        let incoming = staging.receive(&bytes[..]).expect("receive");
        assert_eq!(incoming.hash(), Hash::of(&bytes));
        assert_eq!(incoming.size(), bytes.len() as u64);
        let incoming_dir = dir.join(INCOMING_DIR);
        assert_eq!(fs::read_dir(&incoming_dir).expect("read").count(), 1);
        assert!(staging.keep(incoming).expect("keep"));
        assert_eq!(fs::read_dir(&incoming_dir).expect("read").count(), 0);
        assert_eq!(
            staging.read(&Hash::of(&bytes)).expect("read").as_deref(),
            Some(&bytes[..])
        );
        // Received and dropped: nothing is left.
        let dropped = staging.receive(&vec![4u8; DEFAULT_INLINE_MAX][..]);
        drop(dropped);
        assert_eq!(fs::read_dir(&incoming_dir).expect("read").count(), 0);
        assert!(
            !staging
                .contains(&Hash::of(&vec![4u8; DEFAULT_INLINE_MAX]))
                .expect("contains")
        );
    }
}
