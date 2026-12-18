//! Hybrid blob store (protocol §2, DESIGN §3.1).
//!
//! A blob is identified by the SHA-256 of its bytes ([`Hash`]). Blobs
//! under [`DEFAULT_INLINE_MAX`] are stored in the database, behind the
//! backend trait of [`crate::backend`]; larger blobs are stored as files
//! under `objects/<hh>/<hex>`, written to a temporary file, checked against
//! their hash and renamed into place.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use sha2::{Digest, Sha256};

use crate::backend::{Backend, Batch, Snapshot};

/// Blobs with fewer than this many bytes are stored in the database.
///
/// Below one 4 KiB `redb` page, with room for the key and the page
/// header. Check C5 measured the cliff: values of 3.5 KB cost no more
/// pages than 250-byte ones, values of 3.9 KB double the file, and a few
/// values of 4 KB or more among many small ones made the file 10 to 17
/// times the data (they then cost 2.5 times their own size), so a blob
/// that does not fit in a page is a file.
pub const DEFAULT_INLINE_MAX: usize = 3 * 1024;

/// The default `redb` page cache of one open store: 64 MiB.
///
/// `redb`'s own default is 1 GiB per database, and a site holds two (the
/// store and staging). Check C5 measured 736 MiB at the peak of a
/// 100,000-file import with the 1 GiB default and 366 MiB with 64 MiB, at
/// the same speed (DESIGN §11.3).
pub const DEFAULT_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// The cache [`StoreOptions::default`] gives, set once from `--db-cache`.
static CACHE_BYTES: AtomicUsize = AtomicUsize::new(DEFAULT_CACHE_BYTES);

/// Set the page cache of every store opened from now on with the default
/// options (`agm --db-cache`).
pub fn set_default_cache_bytes(bytes: usize) {
    CACHE_BYTES.store(bytes, Ordering::Relaxed);
}

/// The database file, in the store root.
pub const DB_FILE: &str = "store.redb";

/// The marker file, in the store root, naming the backend that wrote the
/// store.
pub const BACKEND_MARKER: &str = crate::backend::MARKER;

/// The directory that holds the large blobs.
pub const OBJECTS_DIR: &str = "objects";

/// A blob hash: the SHA-256 of the blob's bytes.
///
/// The hash is binary (32 bytes), so it is also the database key type;
/// [`Hash::from_hex`] only accepts exactly 64 lowercase hex characters.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hash([u8; 32]);

/// The SHA-256 of bytes fed in pieces, and how many there were
/// ([`Hash::hasher`]).
pub struct Hasher {
    /// The digest so far.
    sha256: Sha256,
    /// The bytes fed so far.
    size: u64,
}

impl Hasher {
    /// Feed `bytes`.
    pub fn update(&mut self, bytes: &[u8]) {
        self.size += bytes.len() as u64;
        self.sha256.update(bytes);
    }

    /// The hash of everything fed, and its size.
    #[must_use]
    pub fn finish(self) -> (Hash, u64) {
        let mut out = [0u8; 32];
        out.copy_from_slice(&self.sha256.finalize());
        (Hash(out), self.size)
    }
}

impl Hash {
    /// The SHA-256 of `bytes`.
    #[must_use]
    pub fn of(bytes: &[u8]) -> Self {
        let digest = Sha256::digest(bytes);
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        Self(out)
    }

    /// The SHA-256 of everything `reader` yields, and how many bytes that
    /// was, read in 64 KiB chunks so a large blob is never held whole.
    ///
    /// # Errors
    /// Returns an error if the reader fails.
    pub fn of_reader(mut reader: impl Read) -> std::io::Result<(Self, u64)> {
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut size = 0u64;
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            size += n as u64;
            hasher.update(&buf[..n]);
        }
        let mut out = [0u8; 32];
        out.copy_from_slice(&hasher.finalize());
        Ok((Self(out), size))
    }

    /// A hash computed piece by piece, for bytes that arrive as a stream.
    #[must_use]
    pub fn hasher() -> Hasher {
        Hasher {
            sha256: Sha256::new(),
            size: 0,
        }
    }

    /// A hash from its 32 raw bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Parse a hash from its lowercase hex encoding.
    ///
    /// # Errors
    /// Returns [`Error::InvalidHash`] unless `hex` is exactly 64
    /// lowercase hex characters.
    pub fn from_hex(hex: &str) -> Result<Self, Error> {
        let bytes = hex.as_bytes();
        if bytes.len() != 64 || !bytes.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(Error::InvalidHash {
                hex: hex.to_string(),
            });
        }
        let mut out = [0u8; 32];
        for (i, chunk) in bytes.as_chunks::<2>().0.iter().enumerate() {
            out[i] = (hex_value(chunk[0]) << 4) | hex_value(chunk[1]);
        }
        Ok(Self(out))
    }

    /// The 32 raw bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// The lowercase hex encoding.
    #[must_use]
    pub fn to_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for byte in &self.0 {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
        out
    }
}

/// One hex digit as its value; the caller has already validated it.
fn hex_value(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        _ => unreachable!("hex digit validated by Hash::from_hex"),
    }
}

impl fmt::Display for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Hash({})", self.to_hex())
    }
}

impl std::str::FromStr for Hash {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_hex(s)
    }
}

/// A hash in a document is its lowercase hex (protocol §1).
impl serde::Serialize for Hash {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> serde::Deserialize<'de> for Hash {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct HexVisitor;

        impl serde::de::Visitor<'_> for HexVisitor {
            type Value = Hash;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("64 lowercase hex characters")
            }

            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Hash, E> {
                Hash::from_hex(text).map_err(|_| E::custom(format!("{text:?} is not a hash")))
            }
        }

        deserializer.deserialize_str(HexVisitor)
    }
}

/// The store format this build writes and reads.
///
/// A store records its format when it is created. Opening a store with a
/// newer format fails with [`Error::UnsupportedFormat`]; a store with an
/// older one is brought up to date by [`migrate`] before anything else
/// reads it. A store made before formats were recorded has the format 1
/// layout and is brought up to date on its next open.
///
/// - **2:** each transition record of a history is a value of its own
///   ([`TRANSITIONS_TABLE`]); format 1 held the whole history in one value
///   per repository.
/// - **3:** the fetch index of each upstream is a table of the store, one
///   entry per URL ([`FetchTable`], R72); format 2 kept it in a document
///   per upstream beside the store, which the online directory imports
///   once when it opens a store of format 3 and finds one. A store of
///   format 2 needs no change, but an older `agm` must not open it and
///   read the old files, which are gone.
/// - **4:** a transition record's row is its head, with no files; each of
///   its files is a row of its own (R73), so a record is written a file
///   at a time and one file is read without the rest. Format 3 held the
///   whole list in the record's row.
pub const FORMAT_VERSION: u64 = 4;

/// The error type of the store.
#[derive(Debug)]
pub enum Error {
    /// The given hash is not the SHA-256 of the given bytes.
    HashMismatch {
        /// The hash that was given.
        expected: Hash,
        /// The hash of the bytes.
        actual: Hash,
    },
    /// A hash that is not 64 lowercase hex characters.
    InvalidHash {
        /// The rejected hex string.
        hex: String,
    },
    /// A size mismatch: the reader produced a different number of bytes
    /// than `expected_size` said.
    SizeMismatch {
        /// The expected size.
        expected: u64,
        /// The actual size.
        actual: u64,
    },
    /// An I/O error.
    Io(std::io::Error),
    /// The storage backend failed.
    Backend(Box<dyn std::error::Error + Send + Sync>),
    /// Another process has the store open: one process opens a store at a
    /// time.
    InUse {
        /// The store's directory.
        path: std::path::PathBuf,
    },
    /// A transition record was staged for a repository with no history.
    NoHistory {
        /// The repository id.
        repository: String,
    },
    /// The store was written by another backend, whose files this build
    /// cannot read.
    DifferentBackend {
        /// The backend the store records.
        found: String,
        /// The backend this build uses.
        used: &'static str,
    },
    /// The store was written by a newer `agm`, in a format this build
    /// does not know.
    UnsupportedFormat {
        /// The format the store records.
        found: u64,
        /// The newest format this build reads ([`FORMAT_VERSION`]).
        supported: u64,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::HashMismatch { expected, actual } => {
                write!(f, "hash mismatch: expected {expected}, got {actual}")
            }
            Error::InvalidHash { hex } => {
                write!(
                    f,
                    "invalid hash: {hex:?} is not 64 lowercase hex characters"
                )
            }
            Error::SizeMismatch { expected, actual } => {
                write!(f, "size mismatch: expected {expected} bytes, got {actual}")
            }
            Error::Io(e) => write!(f, "io error: {e}"),
            Error::Backend(e) => write!(f, "storage backend: {e}"),
            Error::InUse { path } => write!(
                f,
                "{} is open in another agm process, such as `agm serve` or an import: \
                 one process opens a store at a time. Stop it and run this again, \
                 or serve the static tree (`agm static`) instead",
                path.display()
            ),
            Error::NoHistory { repository } => {
                write!(f, "{repository}: no history to record a transition in")
            }
            Error::DifferentBackend { found, used } => write!(
                f,
                "this store was written with the {found} backend and this agm uses {used}; \
                 use an agm built with {found}"
            ),
            Error::UnsupportedFormat { found, supported } => write!(
                f,
                "store format {found} is newer than this agm reads (format {supported}); \
                 update agm"
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            Error::Backend(e) => Some(e.as_ref()),
            Error::HashMismatch { .. }
            | Error::InvalidHash { .. }
            | Error::SizeMismatch { .. }
            | Error::DifferentBackend { .. }
            | Error::NoHistory { .. }
            | Error::InUse { .. }
            | Error::UnsupportedFormat { .. } => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

/// Options for opening a store.
#[derive(Debug, Clone)]
pub struct StoreOptions {
    /// Blobs below this size are stored in the database.
    pub inline_max: usize,
    /// The database's page cache, in bytes.
    pub cache_bytes: usize,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            inline_max: DEFAULT_INLINE_MAX,
            cache_bytes: CACHE_BYTES.load(Ordering::Relaxed),
        }
    }
}

/// How a store's database uses its space ([`Store::space`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Space {
    /// Blobs held in the database.
    pub inline_blobs: u64,
    /// Bytes of allocated pages.
    pub allocated_bytes: u64,
    /// Bytes of keys and values.
    pub stored_bytes: u64,
    /// Bytes of branch keys and other metadata.
    pub metadata_bytes: u64,
    /// Bytes lost to fragmentation.
    pub fragmented_bytes: u64,
}

/// The store: a database for small blobs, behind the backend trait, and
/// the `objects/` files for large blobs.
pub struct Store {
    backend: std::sync::Arc<dyn Backend>,
    objects_root: PathBuf,
    inline_max: usize,
    /// The directory an in-memory store's files would go to, removed
    /// with the store.
    #[cfg(test)]
    _objects: Option<agm_testutil::TestDir>,
}

impl Store {
    /// Open the store in `root`.
    ///
    /// The database is `root/store.redb`; large blobs are stored under
    /// `root/objects/<hh>/<hex>`.
    ///
    /// # Errors
    /// Returns an error if the directories or the database cannot be opened.
    pub fn open(root: &Path) -> Result<Self, Error> {
        Self::open_with(root, &StoreOptions::default())
    }

    /// Open the store in `root` with the given options.
    ///
    /// # Errors
    /// Returns an error if the directories or the database cannot be opened.
    pub fn open_with(root: &Path, options: &StoreOptions) -> Result<Self, Error> {
        fs::create_dir_all(root)?;
        fs::create_dir_all(root.join(OBJECTS_DIR))?;
        remove_stale_tmp_files(root)?;
        let backend = crate::backend::open(root, options.cache_bytes)?;
        check_format(backend.as_ref())?;
        Ok(Self {
            backend: backend.into(),
            objects_root: root.join(OBJECTS_DIR),
            inline_max: options.inline_max,
            #[cfg(test)]
            _objects: None,
        })
    }

    /// An in-memory store for tests: the same code paths, but no fsync
    /// per commit.
    #[cfg(test)]
    pub(crate) fn open_in_memory() -> Result<Self, Error> {
        let backend = crate::backend::open_in_memory()?;
        check_format(backend.as_ref())?;
        let objects = agm_testutil::TestDir::new(&format!("mem-{}", tmp_counter()));
        Ok(Self {
            backend: backend.into(),
            objects_root: objects.to_path_buf(),
            inline_max: usize::MAX,
            _objects: Some(objects),
        })
    }

    /// How the database's space is used, for `agm status` and the scale
    /// check (DESIGN §11.3, C5).
    ///
    /// # Errors
    /// Returns an error if the database cannot be read.
    pub fn space(&self) -> Result<Space, Error> {
        self.backend.space()
    }

    /// A reader over one read transaction, for walks that look up many
    /// blobs: each lookup through [`Store::get`] or [`Store::contains`]
    /// opens a transaction of its own, which costs more than the lookup
    /// (check C5). The reader sees the store as it was when it was made.
    ///
    /// # Errors
    /// Returns an error if the database cannot begin a read transaction.
    pub fn reader(&self) -> Result<StoreReader<'_>, Error> {
        Ok(StoreReader {
            store: self,
            snapshot: self.backend.read()?,
        })
    }

    /// Begin a write transaction (S2).
    ///
    /// `WriteTxn::insert` and `WriteTxn::remove` stage changes in the
    /// transaction; `WriteTxn::commit` persists them. Many staged
    /// inserts share one commit. Dropping the `WriteTxn` without
    /// committing aborts: staged database entries are not visible.
    ///
    /// # Errors
    /// Returns an error if the database cannot begin a write transaction.
    pub fn begin_write(&self) -> Result<WriteTxn<'_>, Error> {
        Ok(WriteTxn {
            batch: self.backend.write()?,
            store: self,
        })
    }

    /// Insert a blob identified by `hash` and `bytes`.
    ///
    /// `hash` must be the SHA-256 of `bytes`; otherwise an error is
    /// returned and nothing is stored.
    ///
    /// Blobs with fewer than the store's `inline_max` bytes are stored
    /// in the database; larger ones are stored as files under
    /// `objects/<hh>/<hex>`.
    ///
    /// # Errors
    /// Returns an error if the hash does not match the bytes, or if the
    /// blob cannot be stored.
    pub fn insert(&self, hash: &Hash, bytes: &[u8]) -> Result<Hash, Error> {
        let actual = Hash::of(bytes);
        if *hash != actual {
            return Err(Error::HashMismatch {
                expected: *hash,
                actual,
            });
        }
        if self.contains(&actual)? {
            return Ok(actual);
        }
        if bytes.len() < self.inline_max {
            let mut txn = self.begin_write()?;
            txn.insert(&actual, bytes)?;
            txn.commit()?;
        } else {
            self.write_file_bytes(&actual, bytes)?;
        }
        Ok(actual)
    }

    /// Insert a blob read from `reader`, without buffering it in memory.
    ///
    /// The bytes are copied to a temporary file while their SHA-256 is
    /// computed. The blob is rejected if it has a different hash than
    /// `expected` or, when `expected_size` is `Some`, a different size;
    /// nothing is stored in either case.
    ///
    /// Blobs with fewer than the store's `inline_max` bytes end up in
    /// the database; larger ones stay as files under
    /// `objects/<hh>/<hex>`.
    ///
    /// # Errors
    /// Returns an error if the reader fails, if the size or hash does
    /// not match, or if the blob cannot be stored.
    pub fn insert_reader(
        &self,
        expected: &Hash,
        expected_size: Option<u64>,
        mut reader: impl Read,
    ) -> Result<Hash, Error> {
        let (tmp, dir, final_path) = self.prepare_file(expected)?;
        let (digest, size) = {
            let mut file = match fs::File::create(&tmp) {
                Ok(file) => file,
                Err(e) => return Err(Error::Io(e)),
            };
            let mut hasher = Sha256::new();
            let mut buf = vec![0u8; 64 * 1024];
            let mut size = 0u64;
            loop {
                let n = match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) => {
                        let _ = fs::remove_file(&tmp);
                        return Err(Error::Io(e));
                    }
                };
                size += n as u64;
                if let Some(want) = expected_size
                    && size > want
                {
                    let _ = fs::remove_file(&tmp);
                    return Err(Error::SizeMismatch {
                        expected: want,
                        actual: size,
                    });
                }
                hasher.update(&buf[..n]);
                if let Err(e) = file.write_all(&buf[..n]) {
                    let _ = fs::remove_file(&tmp);
                    return Err(Error::Io(e));
                }
            }
            if let Err(e) = file.sync_all() {
                let _ = fs::remove_file(&tmp);
                return Err(Error::Io(e));
            }
            (hasher.finalize(), size)
        };
        if let Some(want) = expected_size
            && size != want
        {
            let _ = fs::remove_file(&tmp);
            return Err(Error::SizeMismatch {
                expected: want,
                actual: size,
            });
        }
        let mut array = [0u8; 32];
        array.copy_from_slice(&digest);
        let actual = Hash::from_bytes(array);
        if actual != *expected {
            let _ = fs::remove_file(&tmp);
            return Err(Error::HashMismatch {
                expected: *expected,
                actual,
            });
        }
        if size < self.inline_max as u64 {
            // Small enough for the database: move it inline.
            let bytes = fs::read(&tmp)?;
            let _ = fs::remove_file(&tmp);
            let mut txn = self.begin_write()?;
            txn.insert(&actual, &bytes)?;
            txn.commit()?;
            return Ok(actual);
        }
        fs::rename(&tmp, &final_path)?;
        sync_dir(&dir)?;
        Ok(actual)
    }

    /// Place the file at `path`, which holds the blob `hash`, under
    /// `objects/` by renaming it, and return whether the blob is new.
    ///
    /// The caller vouches for the file: its bytes were hashed to `hash` as
    /// they were written, and it was synced. It must be on the store's
    /// filesystem. A blob the store already holds keeps its copy, and the
    /// file at `path` is removed.
    ///
    /// # Errors
    /// Returns an error if the file cannot be renamed or removed.
    pub fn adopt_file(&self, hash: &Hash, path: &Path) -> Result<bool, Error> {
        if self.contains(hash)? {
            fs::remove_file(path)?;
            return Ok(false);
        }
        let (_tmp, dir, final_path) = self.prepare_file(hash)?;
        fs::rename(path, &final_path)?;
        sync_dir(&dir)?;
        Ok(true)
    }

    /// Open the blob `hash` for reading, without loading a large one.
    ///
    /// An inline blob comes back as an in-memory cursor (it is below
    /// `inline_max`); a large one as its open file. Either way the reader
    /// is owned, so it can move to another thread.
    ///
    /// Returns `Ok(None)` if the store does not contain the blob.
    ///
    /// # Errors
    /// Returns an error if the blob cannot be read or opened.
    pub fn open_blob(&self, hash: &Hash) -> Result<Option<BlobReader>, Error> {
        if let Some(bytes) = self.get_inline(hash)? {
            let len = bytes.len() as u64;
            return Ok(Some(BlobReader {
                inner: BlobInner::Inline(std::io::Cursor::new(bytes)),
                len,
            }));
        }
        match fs::File::open(self.object_path(hash)) {
            Ok(file) => {
                let len = file.metadata()?.len();
                Ok(Some(BlobReader {
                    inner: BlobInner::File(file),
                    len,
                }))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::Io(e)),
        }
    }

    /// Get the bytes of the blob `hash`.
    ///
    /// Returns `Ok(None)` if the store does not contain the blob.
    ///
    /// # Errors
    /// Returns an error if the blob cannot be read.
    pub fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, Error> {
        if let Some(bytes) = self.get_inline(hash)? {
            return Ok(Some(bytes));
        }
        match fs::read(self.object_path(hash)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::Io(e)),
        }
    }

    /// Whether the store contains the blob `hash`.
    ///
    /// # Errors
    /// Returns an error if the store cannot be read.
    pub fn contains(&self, hash: &Hash) -> Result<bool, Error> {
        if self.contains_inline(hash)? {
            return Ok(true);
        }
        Ok(self.object_path(hash).exists())
    }

    /// The size of the blob `hash` in bytes, without reading a large one:
    /// a file's length comes from its metadata.
    ///
    /// Returns `Ok(None)` if the store does not contain the blob.
    ///
    /// # Errors
    /// Returns an error if the store cannot be read.
    pub fn size(&self, hash: &Hash) -> Result<Option<u64>, Error> {
        let snapshot = self.backend.read()?;
        if let Some(bytes) = snapshot.blob(hash)? {
            // Inline blobs are below `inline_max`: the copy is small.
            return Ok(Some(bytes.len() as u64));
        }
        drop(snapshot);
        match fs::metadata(self.object_path(hash)) {
            Ok(metadata) => Ok(Some(metadata.len())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::Io(e)),
        }
    }

    /// Remove the blob `hash`, if present.
    ///
    /// Removing a blob that is not present is not an error.
    ///
    /// # Errors
    /// Returns an error if the blob cannot be removed.
    pub fn remove(&self, hash: &Hash) -> Result<(), Error> {
        let mut txn = self.begin_write()?;
        txn.remove(hash)?;
        txn.commit()?;
        Ok(())
    }

    /// The stored history of `repository`, parsed (protocol §4.0).
    ///
    /// This reads every transition record too, file lists included. Use
    /// [`Store::snapshots`] for the snapshot list alone.
    ///
    /// # Errors
    /// Returns an error if the store cannot be read or a document does
    /// not parse.
    pub fn history(&self, repository: &str) -> Result<Option<crate::history::History>, Error> {
        let snapshot = self.backend.read()?;
        let Some(mut history) = read_history_document(&*snapshot, repository)? else {
            return Ok(None);
        };
        history.transitions = read_heads(&*snapshot, repository)?;
        for record in &mut history.transitions {
            snapshot.record_files(repository, record.result.seq, &record.tid, &mut |bytes| {
                record.files.push(file_of(bytes)?);
                Ok(())
            })?;
        }
        history.validate().map_err(|e| history_err(&e))?;
        Ok(Some(history))
    }

    /// The transition records of `repository`, oldest first, each without
    /// its files (R73): what GC needs to trim a history.
    ///
    /// # Errors
    /// Returns an error if the store cannot be read or a record does not
    /// parse.
    pub fn transition_heads(
        &self,
        repository: &str,
    ) -> Result<Vec<crate::history::TransitionRecord>, Error> {
        read_heads(&*self.backend.read()?, repository)
    }

    /// The file `index` of the transition `tid` of `repository`, read
    /// alone: what a repair line names (protocol §4.5, R73).
    ///
    /// # Errors
    /// Returns an error if the store cannot be read or the file does not
    /// parse.
    pub fn transition_file(
        &self,
        repository: &str,
        tid: &str,
        index: u64,
    ) -> Result<Option<crate::volume::File>, Error> {
        let snapshot = self.backend.read()?;
        let Some(record) = read_heads(&*snapshot, repository)?
            .into_iter()
            .find(|record| record.tid == tid)
        else {
            return Ok(None);
        };
        snapshot
            .record_file(repository, record.result.seq, tid, index)?
            .map(|bytes| file_of(&bytes))
            .transpose()
    }

    /// The snapshots of `repository`, with no transition records: what
    /// `agm plan`, `agm verify --online` and an import need, without
    /// loading every file list of the history (check C5).
    ///
    /// # Errors
    /// Returns an error if the store cannot be read or the document does
    /// not parse.
    pub fn snapshots(&self, repository: &str) -> Result<Option<crate::history::History>, Error> {
        let snapshot = self.backend.read()?;
        read_history_document(&*snapshot, repository)
    }

    /// Whether `repository`'s history holds a record with the transition
    /// id `tid` (protocol §4.2.2).
    ///
    /// # Errors
    /// Returns an error if the store cannot be read.
    pub fn has_transition(&self, repository: &str, tid: &str) -> Result<bool, Error> {
        self.backend.read()?.has_record(repository, tid)
    }

    /// The fetch index of `upstream` in this store (R72): a handle that
    /// reads and writes its entries, and can be kept apart from the store.
    #[must_use]
    pub fn fetch_table(&self, upstream: &str) -> FetchTable {
        FetchTable {
            backend: std::sync::Arc::clone(&self.backend),
            upstream: upstream.to_string(),
        }
    }

    /// The ids of the repositories that have a stored history, sorted.
    ///
    /// # Errors
    /// Returns an error if the store cannot be read.
    pub fn histories(&self) -> Result<Vec<String>, Error> {
        self.backend.read()?.history_ids()
    }

    /// The hashes of all blobs in the store, sorted.
    ///
    /// # Errors
    /// Returns an error if the store cannot be read.
    pub fn list(&self) -> Result<Vec<Hash>, Error> {
        let mut set: BTreeSet<Hash> = self.list_inline()?.into_iter().collect();
        for hash in self.list_files()? {
            set.insert(hash);
        }
        Ok(set.into_iter().collect())
    }

    /// The path of the file that holds the blob `hash`.
    fn object_path(&self, hash: &Hash) -> PathBuf {
        let hex = hash.to_hex();
        self.objects_root.join(&hex[..2]).join(&hex[2..])
    }

    /// Read the blob from the database, if it is stored there.
    fn get_inline(&self, hash: &Hash) -> Result<Option<Vec<u8>>, Error> {
        self.backend.read()?.blob(hash)
    }

    /// Whether the store contains the blob `hash` inline, without
    /// reading the value (S7).
    fn contains_inline(&self, hash: &Hash) -> Result<bool, Error> {
        self.backend.read()?.contains_blob(hash)
    }

    /// Write `bytes` as a file under `objects/<hh>/<hex>`.
    ///
    /// `hash` is already known to be the SHA-256 of `bytes`.
    fn write_file_bytes(&self, hash: &Hash, bytes: &[u8]) -> Result<(), Error> {
        let (tmp, dir, final_path) = self.prepare_file(hash)?;
        {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(bytes)?;
            // Protocol §2: the content must be durable before the
            // rename that publishes it.
            file.sync_all()?;
        }
        fs::rename(&tmp, &final_path)?;
        sync_dir(&dir)?;
        Ok(())
    }

    /// Create the shard directory for `hash` and return the temporary
    /// file path, the directory and the final path.
    fn prepare_file(&self, hash: &Hash) -> Result<(PathBuf, PathBuf, PathBuf), Error> {
        let hex = hash.to_hex();
        let dir = self.objects_root.join(&hex[..2]);
        fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!(".tmp-{hex}-{}", tmp_counter()));
        let final_path = dir.join(&hex[2..]);
        Ok((tmp, dir, final_path))
    }

    /// The hashes of the blobs stored in the database.
    fn list_inline(&self) -> Result<Vec<Hash>, Error> {
        self.backend.read()?.blobs()
    }

    /// The hashes of the blobs stored as files under `objects/`.
    fn list_files(&self) -> Result<Vec<Hash>, Error> {
        let mut hashes = Vec::new();
        for entry in fs::read_dir(&self.objects_root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let shard = entry.file_name();
            let shard = shard.to_string_lossy();
            for file in fs::read_dir(entry.path())? {
                let file = file?;
                let name = file.file_name();
                let name = name.to_string_lossy();
                if name.starts_with('.') {
                    continue;
                }
                if let Ok(hash) = Hash::from_hex(&format!("{shard}{name}")) {
                    hashes.push(hash);
                }
            }
        }
        Ok(hashes)
    }
}

/// Blob lookups in one read transaction ([`Store::reader`]).
///
/// The methods are those of [`Store`] with the same names; large blobs
/// are files, read as they are when asked for.
pub struct StoreReader<'a> {
    /// The store, for its files.
    store: &'a Store,
    /// The database's view, as of the reader's start.
    snapshot: Box<dyn Snapshot + 'a>,
}

impl StoreReader<'_> {
    /// The bytes of the blob `hash`, or `None` if the store does not
    /// contain it.
    ///
    /// # Errors
    /// Returns an error if the blob cannot be read.
    pub fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>, Error> {
        if let Some(bytes) = self.snapshot.blob(hash)? {
            return Ok(Some(bytes));
        }
        match fs::read(self.store.object_path(hash)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::Io(e)),
        }
    }

    /// Whether the store contains the blob `hash`.
    ///
    /// # Errors
    /// Returns an error if the store cannot be read.
    pub fn contains(&self, hash: &Hash) -> Result<bool, Error> {
        if self.snapshot.contains_blob(hash)? {
            return Ok(true);
        }
        Ok(self.store.object_path(hash).exists())
    }

    /// The size of the blob `hash`, without reading a large one, or
    /// `None` if the store does not contain it.
    ///
    /// # Errors
    /// Returns an error if the store cannot be read.
    pub fn size(&self, hash: &Hash) -> Result<Option<u64>, Error> {
        if let Some(bytes) = self.snapshot.blob(hash)? {
            return Ok(Some(bytes.len() as u64));
        }
        match fs::metadata(self.store.object_path(hash)) {
            Ok(metadata) => Ok(Some(metadata.len())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::Io(e)),
        }
    }

    /// The blob `hash` opened for reading, or `None` if the store does not
    /// contain it.
    ///
    /// # Errors
    /// Returns an error if the blob cannot be read or opened.
    pub fn open_blob(&self, hash: &Hash) -> Result<Option<BlobReader>, Error> {
        if let Some(bytes) = self.snapshot.blob(hash)? {
            let len = bytes.len() as u64;
            return Ok(Some(BlobReader {
                inner: BlobInner::Inline(std::io::Cursor::new(bytes)),
                len,
            }));
        }
        match fs::File::open(self.store.object_path(hash)) {
            Ok(file) => {
                let len = file.metadata()?.len();
                Ok(Some(BlobReader {
                    inner: BlobInner::File(file),
                    len,
                }))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::Io(e)),
        }
    }

    /// The hashes of all blobs in the store, sorted.
    ///
    /// # Errors
    /// Returns an error if the store cannot be read.
    pub fn list(&self) -> Result<Vec<Hash>, Error> {
        let mut set: BTreeSet<Hash> = self.snapshot.blobs()?.into_iter().collect();
        set.extend(self.store.list_files()?);
        Ok(set.into_iter().collect())
    }
}

/// A blob opened by [`Store::open_blob`]: readable and seekable, and owned.
#[derive(Debug)]
pub struct BlobReader {
    /// Where the bytes are.
    inner: BlobInner,
    /// The blob's size in bytes.
    len: u64,
}

/// The two places a blob lives.
#[derive(Debug)]
enum BlobInner {
    /// A blob from the database, already in memory.
    Inline(std::io::Cursor<Vec<u8>>),
    /// A blob file under `objects/`.
    File(fs::File),
}

impl BlobReader {
    /// The blob's size in bytes.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the blob is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Read for BlobReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.inner {
            BlobInner::Inline(cursor) => cursor.read(buf),
            BlobInner::File(file) => file.read(buf),
        }
    }
}

impl std::io::Seek for BlobReader {
    fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
        match &mut self.inner {
            BlobInner::Inline(cursor) => cursor.seek(position),
            BlobInner::File(file) => file.seek(position),
        }
    }
}

/// A write transaction (S2).
///
/// `insert` stages a blob in the transaction and `remove` stages a
/// removal; `commit` persists them. Dropping a `WriteTxn` without
/// committing aborts the transaction: staged database entries are
/// not visible. Large blobs are written (and synced) when `insert`
/// is called, before the commit.
pub struct WriteTxn<'a> {
    batch: Box<dyn Batch + 'a>,
    store: &'a Store,
}

impl WriteTxn<'_> {
    /// Insert a blob into this transaction.
    ///
    /// `hash` must be the SHA-256 of `bytes`; otherwise an error is
    /// returned and nothing is staged.
    ///
    /// Blobs below the store's `inline_max` are staged in the
    /// database; larger ones are written to disk immediately.
    ///
    /// # Errors
    /// Returns an error if the hash does not match the bytes, or if
    /// the blob cannot be staged.
    pub fn insert(&mut self, hash: &Hash, bytes: &[u8]) -> Result<(), Error> {
        let actual = Hash::of(bytes);
        if *hash != actual {
            return Err(Error::HashMismatch {
                expected: *hash,
                actual,
            });
        }
        if bytes.len() < self.store.inline_max {
            self.batch.insert_blob(hash, bytes)?;
        } else {
            self.store.write_file_bytes(&actual, bytes)?;
        }
        Ok(())
    }

    /// Insert a blob of `size` bytes read from `reader` into this
    /// transaction, without buffering a large one.
    ///
    /// A blob below the store's `inline_max` is read (bounded by `size`)
    /// and staged in the database; a larger one is streamed to its file
    /// under `objects/` immediately, as [`WriteTxn::insert`] writes it.
    ///
    /// # Errors
    /// Returns an error if the reader fails, if the size or hash does not
    /// match, or if the blob cannot be staged.
    pub fn insert_reader(
        &mut self,
        hash: &Hash,
        size: u64,
        reader: impl Read,
    ) -> Result<(), Error> {
        if size < self.store.inline_max as u64 {
            let mut bytes = Vec::new();
            reader
                .take(size.saturating_add(1))
                .read_to_end(&mut bytes)?;
            if bytes.len() as u64 != size {
                return Err(Error::SizeMismatch {
                    expected: size,
                    actual: bytes.len() as u64,
                });
            }
            return self.insert(hash, &bytes);
        }
        self.store.insert_reader(hash, Some(size), reader)?;
        Ok(())
    }

    /// Remove the blob `hash`, if present.
    ///
    /// Removing a blob that is not present is not an error.
    ///
    /// # Errors
    /// Returns an error if the blob cannot be removed.
    pub fn remove(&mut self, hash: &Hash) -> Result<(), Error> {
        // Remove the entry from the database, if any.
        self.batch.remove_blob(hash)?;
        // Remove the file, if any.
        let path = self.store.object_path(hash);
        if path.exists() {
            fs::remove_file(&path)?;
        }
        Ok(())
    }

    /// Stage a repository history (protocol §4.0): its snapshots and every
    /// transition record it holds. Records the history does not hold are
    /// removed, so the stored history is exactly the given one.
    ///
    /// Use [`WriteTxn::put_snapshots`] and [`WriteTxn::put_transition`] to
    /// add a snapshot or a record without rewriting the rest.
    ///
    /// # Errors
    /// Returns an error if the history is invalid or cannot be staged.
    pub fn put_history(&mut self, history: &crate::history::History) -> Result<(), Error> {
        history.validate().map_err(|e| history_err(&e))?;
        {
            let snapshots = crate::history::History {
                repository: history.repository.clone(),
                snapshots: history.snapshots.clone(),
                transitions: Vec::new(),
            };
            let document = snapshots.to_cjson().map_err(|e| history_err(&e))?;
            self.batch
                .put_history_document(&history.repository, document.as_bytes())?;
        }
        self.batch.delete_records(&history.repository)?;
        for record in &history.transitions {
            self.insert_record(&history.repository, record.as_ref())?;
        }
        Ok(())
    }

    /// Stage the snapshots of a history, leaving its stored transition
    /// records as they are (protocol §4.0): what `agm plan` does when it
    /// adds a snapshot.
    ///
    /// # Errors
    /// Returns an error if the snapshots are invalid or cannot be staged.
    pub fn put_snapshots(&mut self, history: &crate::history::History) -> Result<(), Error> {
        let snapshots = crate::history::History {
            repository: history.repository.clone(),
            snapshots: history.snapshots.clone(),
            transitions: Vec::new(),
        };
        let document = snapshots.to_cjson().map_err(|e| history_err(&e))?;
        self.batch
            .put_history_document(&history.repository, document.as_bytes())
    }

    /// Stage one transition record of `repository` (protocol §4.0),
    /// checked against the snapshots the history holds.
    ///
    /// # Errors
    /// Returns an error if the repository has no history, the record names
    /// a snapshot it does not hold, or it cannot be staged.
    pub fn put_transition(
        &mut self,
        repository: &str,
        record: crate::history::RecordRef<'_>,
    ) -> Result<(), Error> {
        let Some(document) = self.batch.history_document(repository)? else {
            return Err(Error::NoHistory {
                repository: repository.to_string(),
            });
        };
        let snapshots = {
            let text = text_of(&document)?;
            crate::history::History::from_cjson(text).map_err(|e| history_err(&e))?
        };
        snapshots
            .validate_record(record, "transition")
            .map_err(|e| history_err(&e))?;
        self.insert_record(repository, record)
    }

    /// Stage one record, without checking it against a history: its head,
    /// then its files a row each (R73), so its file list is never one
    /// value.
    fn insert_record(
        &mut self,
        repository: &str,
        record: crate::history::RecordRef<'_>,
    ) -> Result<(), Error> {
        put_record_rows(&mut *self.batch, repository, record)
    }

    /// Stage the removal of every transition record of `repository` that
    /// `keep` refuses, with its files, without reading them: what GC does
    /// when snapshots leave the history (§3.5).
    ///
    /// # Errors
    /// Returns an error if a record cannot be read or removed.
    pub fn retain_transitions(
        &mut self,
        repository: &str,
        keep: &mut dyn FnMut(&crate::history::TransitionRecord) -> bool,
    ) -> Result<(), Error> {
        for text in self.batch.staged_records(repository)? {
            let record = head_of(&text)?;
            if !keep(&record) {
                self.batch
                    .delete_record(repository, record.result.seq, &record.tid)?;
            }
        }
        Ok(())
    }

    /// Commit the transaction, persisting all staged changes.
    ///
    /// # Errors
    /// Returns an error if the commit fails.
    pub fn commit(self) -> Result<(), Error> {
        self.batch.commit()
    }
}

/// What [`FetchTable::walk`] hands each URL and its stored value to.
pub type FetchVisit<'a> = dyn FnMut(&str, &[u8]) -> Result<(), Error> + 'a;

/// The fetch index of one upstream in a store (R72, DESIGN §3.5): one
/// value per URL, its bytes the caller's (`agm-src-http` writes each entry
/// as a small CJSON object). Reads are each a read transaction of their
/// own; writes go in one transaction per call. A handle keeps the store's
/// database open, as the store does, until the last one is dropped.
#[derive(Clone)]
pub struct FetchTable {
    backend: std::sync::Arc<dyn Backend>,
    upstream: String,
}

impl FetchTable {
    /// The upstream whose entries these are.
    #[must_use]
    pub fn upstream(&self) -> &str {
        &self.upstream
    }

    /// The stored value of `url`, if it has one.
    ///
    /// # Errors
    /// Returns an error if the store cannot be read.
    pub fn get(&self, url: &str) -> Result<Option<Vec<u8>>, Error> {
        self.backend.read()?.fetch_entry(&self.upstream, url)
    }

    /// Hand `visit` each URL and its value, in URL order, until it returns
    /// an error, from one consistent view of the store.
    ///
    /// # Errors
    /// Returns an error if the store cannot be read, or `visit`'s.
    pub fn walk(&self, visit: &mut FetchVisit<'_>) -> Result<(), Error> {
        self.backend.read()?.fetch_entries(&self.upstream, visit)
    }

    /// Write every `(url, value)` of `entries` whose value is not already
    /// the stored one, in one transaction; how many were written.
    ///
    /// # Errors
    /// Returns an error if the store cannot be written.
    pub fn put<'a>(
        &self,
        entries: impl IntoIterator<Item = (&'a str, &'a [u8])>,
    ) -> Result<usize, Error> {
        let mut batch = self.backend.write()?;
        let mut written = 0;
        for (url, value) in entries {
            if batch.staged_fetch_entry(&self.upstream, url)?.as_deref() != Some(value) {
                batch.put_fetch_entry(&self.upstream, url, value)?;
                written += 1;
            }
        }
        batch.commit()?;
        Ok(written)
    }
}

/// A unique temporary-file suffix counter (S9).
fn tmp_counter() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// Sync a directory (Unix) so renames inside it are durable.
fn sync_dir(dir: &Path) -> Result<(), Error> {
    let file = fs::File::open(dir)?;
    file.sync_all()?;
    Ok(())
}

/// Remove leftover temporary files (`.tmp-*`) under the objects root.
fn remove_stale_tmp_files(root: &Path) -> Result<(), Error> {
    let objects = root.join(OBJECTS_DIR);
    if !objects.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(&objects)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        for file in fs::read_dir(entry.path())? {
            let file = file?;
            if !file.file_type()?.is_file() {
                continue;
            }
            if file.file_name().to_string_lossy().starts_with(".tmp-") {
                fs::remove_file(file.path())?;
            }
        }
    }
    Ok(())
}

/// Create the tables, then check the format version and migrate an older
/// store, all in one transaction: a store is either left as it was or
/// brought fully up to date.
fn check_format(backend: &dyn Backend) -> Result<(), Error> {
    let mut batch = backend.write()?;
    batch.prepare()?;
    let found = batch.format()?.unwrap_or(1);
    if found > FORMAT_VERSION {
        return Err(Error::UnsupportedFormat {
            found,
            supported: FORMAT_VERSION,
        });
    }
    migrate(&mut *batch, found)?;
    batch.set_format(Some(FORMAT_VERSION))?;
    batch.commit()
}

/// Bring a store from format `from` up to [`FORMAT_VERSION`], inside the
/// opening transaction. Each format change adds one step here, from the
/// oldest; format 1 is the first.
fn migrate(batch: &mut dyn Batch, from: u64) -> Result<(), Error> {
    debug_assert!(from <= FORMAT_VERSION);
    if from < 2 {
        records_one_by_one(batch)?;
    }
    if from < 4 {
        record_files_as_rows(batch)?;
    }
    Ok(())
}

/// Format 4 keeps a transition record's files as rows of their own (R73):
/// each record of format 3, files included, is written again as its head
/// and its rows.
fn record_files_as_rows(batch: &mut dyn Batch) -> Result<(), Error> {
    for repository in batch.history_ids()? {
        for text in batch.staged_records(&repository)? {
            let record = crate::history::TransitionRecord::from_cjson(text_of(&text)?)
                .map_err(|e| history_err(&e))?;
            put_record_rows(batch, &repository, record.as_ref())?;
        }
    }
    Ok(())
}

/// Stage a record as its head and one row per file (R73).
fn put_record_rows(
    batch: &mut dyn Batch,
    repository: &str,
    record: crate::history::RecordRef<'_>,
) -> Result<(), Error> {
    let head = crate::history::RecordRef {
        files: &[],
        ..record
    }
    .to_cjson()
    .map_err(|e| history_err(&e))?;
    batch.put_record(repository, record.result.seq, record.tid, head.as_bytes())?;
    for (index, file) in record.files.iter().enumerate() {
        let text = crate::cjson::to_cjson(&file.to_value()).map_err(|e| history_err(&e.into()))?;
        batch.put_record_file(
            repository,
            record.result.seq,
            record.tid,
            index as u64,
            text.as_bytes(),
        )?;
    }
    Ok(())
}

/// The heads of the transition records of `repository`, oldest first.
fn read_heads(
    snapshot: &dyn Snapshot,
    repository: &str,
) -> Result<Vec<crate::history::TransitionRecord>, Error> {
    snapshot
        .records(repository)?
        .iter()
        .map(|text| head_of(text))
        .collect()
}

/// A record's head, as stored.
fn head_of(bytes: &[u8]) -> Result<crate::history::TransitionRecord, Error> {
    crate::history::TransitionRecord::from_cjson(text_of(bytes)?).map_err(|e| history_err(&e))
}

/// One file of a record, as stored.
fn file_of(bytes: &[u8]) -> Result<crate::volume::File, Error> {
    let value = crate::cjson::from_cjson(text_of(bytes)?).map_err(|e| history_err(&e.into()))?;
    crate::volume::File::from_value(&value, "transition file").map_err(|e| history_err(&e.into()))
}

/// Format 2 stores each transition record as a value of its own, keyed by
/// the repository and the result sequence number, with the repository's
/// document holding only its snapshots (DESIGN §3.1).
fn records_one_by_one(batch: &mut dyn Batch) -> Result<(), Error> {
    let documents: Vec<(String, Vec<u8>)> = batch
        .history_ids()?
        .into_iter()
        .filter_map(|repository| {
            batch
                .history_document(&repository)
                .ok()
                .flatten()
                .map(|document| (repository, document))
        })
        .collect();
    for (repository, document) in documents {
        let text = text_of(&document)?;
        let history = crate::history::History::from_cjson(text).map_err(|e| history_err(&e))?;
        let snapshots = crate::history::History {
            repository: repository.clone(),
            snapshots: history.snapshots,
            transitions: Vec::new(),
        };
        let document = snapshots.to_cjson().map_err(|e| history_err(&e))?;
        for record in &history.transitions {
            let value = record.to_cjson().map_err(|e| history_err(&e))?;
            batch.put_record(
                &repository,
                record.result.seq,
                &record.tid,
                value.as_bytes(),
            )?;
        }
        batch.put_history_document(&repository, document.as_bytes())?;
    }
    Ok(())
}

/// A stored value as text, or the corruption report for one that is not
/// UTF-8.
fn text_of(bytes: &[u8]) -> Result<&str, Error> {
    std::str::from_utf8(bytes)
        .map_err(|e| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))
}

/// The repository's document: its snapshots, with no transition records.
fn read_history_document(
    snapshot: &dyn Snapshot,
    repository: &str,
) -> Result<Option<crate::history::History>, Error> {
    let Some(document) = snapshot.history_document(repository)? else {
        return Ok(None);
    };
    let text = text_of(&document)?;
    Ok(Some(
        crate::history::History::from_cjson(text).map_err(|e| history_err(&e))?,
    ))
}

/// Wrap a history error as an I/O error: the store only ever reads
/// documents it wrote, so this is a corruption report.
fn history_err(e: &crate::history::Error) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        e.to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test-only access to the private inline-contains check.
    fn contains_inline_for_test(store: &Store, hash: &Hash) -> Result<bool, Error> {
        store.contains_inline(hash)
    }

    fn temp_root(tag: &str) -> agm_testutil::TestDir {
        agm_testutil::TestDir::new(&format!("core-{tag}"))
    }

    fn format_of(root: &Path) -> Option<u64> {
        crate::backend::test_format(root)
    }

    fn set_format(root: &Path, format: Option<u64>) {
        crate::backend::test_set_format(root, format);
    }

    #[test]
    fn a_store_open_elsewhere_says_so() {
        let root = temp_root("in-use");
        let _first = Store::open(&root).expect("open");
        let error = Store::open(&root).err().expect("a second open is refused");
        assert!(matches!(error, Error::InUse { .. }), "{error}");
        let text = error.to_string();
        assert!(
            text.contains("agm serve") && text.contains("agm static"),
            "{text}"
        );
    }

    #[test]
    fn a_reader_sees_both_kinds_of_blob_as_of_its_start() {
        let root = temp_root("reader");
        let store = Store::open_with(
            &root,
            &StoreOptions {
                inline_max: 16,
                ..StoreOptions::default()
            },
        )
        .expect("open");
        let small = b"small".to_vec();
        let large = vec![9u8; 100];
        let small_hash = store.insert(&Hash::of(&small), &small).expect("small");
        let large_hash = store.insert(&Hash::of(&large), &large).expect("large");
        let reader = store.reader().expect("reader");
        assert_eq!(reader.get(&small_hash).expect("get"), Some(small.clone()));
        assert_eq!(reader.get(&large_hash).expect("get"), Some(large.clone()));
        assert!(reader.contains(&large_hash).expect("contains"));
        assert_eq!(reader.size(&small_hash).expect("size"), Some(5));
        assert_eq!(reader.size(&large_hash).expect("size"), Some(100));
        let mut opened = reader
            .open_blob(&large_hash)
            .expect("open")
            .expect("present");
        let mut read = Vec::new();
        opened.read_to_end(&mut read).expect("read");
        assert_eq!(read, large);
        let mut both = vec![small_hash, large_hash];
        both.sort();
        assert_eq!(reader.list().expect("list"), both);
        // A blob inserted after the reader began is not in its snapshot.
        let later = b"later".to_vec();
        let later_hash = store.insert(&Hash::of(&later), &later).expect("later");
        assert!(!reader.contains(&later_hash).expect("contains"));
        assert!(store.contains(&later_hash).expect("contains"));
        assert_eq!(reader.get(&Hash::of(b"absent")).expect("get"), None);
    }

    #[test]
    fn size_reads_neither_kind_of_blob() {
        let root = temp_root("size");
        let store = Store::open_with(
            &root,
            &StoreOptions {
                inline_max: 16,
                ..StoreOptions::default()
            },
        )
        .expect("open");
        let small = b"small".to_vec();
        let large = vec![7u8; 100];
        let small_hash = store.insert(&Hash::of(&small), &small).expect("small");
        let large_hash = store.insert(&Hash::of(&large), &large).expect("large");
        assert_eq!(store.size(&small_hash).expect("size"), Some(5));
        assert_eq!(store.size(&large_hash).expect("size"), Some(100));
        assert_eq!(store.size(&Hash::of(b"absent")).expect("size"), None);
    }

    #[test]
    fn space_counts_the_inline_blobs() {
        let root = temp_root("space");
        let store = Store::open(&root).unwrap();
        for n in 0..3u8 {
            store.insert(&Hash::of(&[n]), &[n]).unwrap();
        }
        let space = store.space().unwrap();
        assert_eq!(space.inline_blobs, 3);
        assert!(space.stored_bytes > 0 && space.allocated_bytes >= space.stored_bytes);
    }

    #[test]
    fn a_new_store_records_its_format() {
        let root = temp_root("format-new");
        drop(Store::open(&root).unwrap());
        assert_eq!(format_of(&root), Some(FORMAT_VERSION));
    }

    /// A format 2 store opens as format 3 (R72): its blobs kept, its fetch
    /// table there and empty, and an older `agm` then refuses it.
    #[test]
    fn a_format_2_store_gets_a_fetch_table() {
        let root = temp_root("format-2");
        let bytes = b"kept across the upgrade";
        let hash = Hash::of(bytes);
        {
            let store = Store::open(&root).unwrap();
            store.insert(&hash, bytes).unwrap();
        }
        set_format(&root, Some(2));
        let store = Store::open(&root).unwrap();
        assert_eq!(store.get(&hash).unwrap(), Some(bytes.to_vec()));
        let table = store.fetch_table("up");
        assert_eq!(table.get("u").unwrap(), None);
        table.put([("u", b"v".as_slice())]).unwrap();
        assert_eq!(table.get("u").unwrap(), Some(b"v".to_vec()));
        assert_eq!(store.fetch_table("other").get("u").unwrap(), None);
        // The handle keeps the database open, as the store does.
        drop((table, store));
        assert_eq!(format_of(&root), Some(FORMAT_VERSION));
    }

    #[test]
    fn a_store_from_before_formats_gets_the_current_format() {
        let root = temp_root("format-old");
        let bytes = b"kept across the upgrade";
        let hash = Hash::of(bytes);
        {
            let store = Store::open(&root).unwrap();
            store.insert(&hash, bytes).unwrap();
        }
        set_format(&root, None);
        assert_eq!(format_of(&root), None);
        let store = Store::open(&root).unwrap();
        assert_eq!(store.get(&hash).unwrap(), Some(bytes.to_vec()));
        drop(store);
        assert_eq!(format_of(&root), Some(FORMAT_VERSION));
    }

    #[test]
    fn a_format_1_history_is_split_into_records() {
        use crate::history::{History, Snapshot, TransitionRecord};
        use crate::volume::{Base, File, FileKind};
        let root = temp_root("format-1-records");
        let one = Hash::of(b"one");
        let two = Hash::of(b"two");
        let mut history = History::new("crates-top5000");
        for (seq, hash) in [(1, one), (2, two)] {
            history
                .push_snapshot(Snapshot {
                    seq,
                    root: hash,
                    created: "2026-01-01T00:00:00Z".to_string(),
                })
                .unwrap();
        }
        let mut record = TransitionRecord {
            bases: vec![Some(Base { seq: 1, root: one })],
            result: Base { seq: 2, root: two },
            keep: vec![one, two],
            tid: String::new(),
            files: vec![File {
                kind: FileKind::Blob,
                path: format!("files/{}/{}", &two.to_hex()[..2], &two.to_hex()[2..14]),
                sha256: two,
                size: 7,
                repo: None,
                prerequisites: vec![],
                tips: vec![],
            }],
        };
        record.tid = record.as_transition("crates-top5000").raw_tid();
        history.push_transition(record).unwrap();
        // Format 1 kept one value per repository, holding the whole
        // document.
        let document = history.to_cjson().unwrap();
        drop(Store::open(&root).unwrap());
        crate::backend::test_put_format_1_history(&root, "crates-top5000", document.as_bytes());
        let store = Store::open(&root).unwrap();
        let migrated = store.history("crates-top5000").unwrap().unwrap();
        assert_eq!(migrated, history);
        // The document reassembles byte for byte: splitting it changed
        // where the records live, not what a history is.
        assert_eq!(migrated.to_cjson().unwrap(), document);
        drop(store);
        assert_eq!(format_of(&root), Some(FORMAT_VERSION));
    }

    #[test]
    fn a_store_of_another_backend_is_refused() {
        // R34 removed the other engine; the marker stays, so a store written
        // by one is refused rather than misread.
        let root = temp_root("other-backend");
        drop(Store::open(&root).unwrap());
        std::fs::write(root.join(BACKEND_MARKER), b"fjall\n").unwrap();
        let Err(error) = Store::open(&root) else {
            panic!("a store of another backend opened");
        };
        assert!(
            matches!(error, Error::DifferentBackend { ref found, used: "redb" } if found == "fjall"),
            "{error}"
        );
        assert!(
            error.to_string().contains("use an agm built with fjall"),
            "{error}"
        );
    }

    #[test]
    fn a_newer_format_is_refused_and_left_alone() {
        let root = temp_root("format-newer");
        drop(Store::open(&root).unwrap());
        set_format(&root, Some(FORMAT_VERSION + 1));
        let Err(error) = Store::open(&root) else {
            panic!("a newer store format opened");
        };
        assert!(
            matches!(error, Error::UnsupportedFormat { found, supported }
                if found == FORMAT_VERSION + 1 && supported == FORMAT_VERSION),
            "{error}"
        );
        assert!(error.to_string().contains("update agm"), "{error}");
        assert_eq!(format_of(&root), Some(FORMAT_VERSION + 1));
    }

    #[test]
    fn small_blob_roundtrip() {
        let root = temp_root("small");
        let store = Store::open(&root).unwrap();
        let bytes = b"hello agm";
        let hash = Hash::of(bytes);
        store.insert(&hash, bytes).unwrap();
        assert!(store.contains(&hash).unwrap());
        assert_eq!(store.get(&hash).unwrap(), Some(bytes.to_vec()));
        assert_eq!(store.list().unwrap(), vec![hash]);
    }

    #[test]
    fn large_blob_file_storage() {
        let root = temp_root("large");
        let store = Store::open(&root).unwrap();
        let bytes = vec![0x5a; DEFAULT_INLINE_MAX + 1];
        let hash = Hash::of(&bytes);
        store.insert(&hash, &bytes).unwrap();
        assert!(store.contains(&hash).unwrap());
        assert_eq!(store.get(&hash).unwrap(), Some(bytes.clone()));
        // The large blob is stored as a file under objects/<hh>/<hex>.
        let hex = hash.to_hex();
        let path = root.join(OBJECTS_DIR).join(&hex[..2]).join(&hex[2..]);
        assert!(path.is_file());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(store.list().unwrap(), vec![hash]);
    }

    #[test]
    fn wrong_hash_rejection() {
        let root = temp_root("wrong");
        let store = Store::open(&root).unwrap();
        let bytes = b"data";
        let wrong = Hash::from_bytes([0u8; 32]);
        let err = store.insert(&wrong, bytes).unwrap_err();
        assert!(matches!(err, Error::HashMismatch { .. }));
        assert!(!store.contains(&wrong).unwrap());
        assert_eq!(store.list().unwrap(), Vec::<Hash>::new());
    }

    #[test]
    fn reopen_returns_same_blobs() {
        let root = temp_root("reopen");
        let bytes = b"hello agm";
        let hash = Hash::of(bytes);
        {
            let store = Store::open(&root).unwrap();
            store.insert(&hash, bytes).unwrap();
        }
        let store = Store::open(&root).unwrap();
        assert_eq!(store.list().unwrap(), vec![hash]);
        assert_eq!(store.get(&hash).unwrap(), Some(b"hello agm".to_vec()));
    }

    #[test]
    fn inline_max_boundary() {
        let root = temp_root("inline_max");
        let store = Store::open(&root).unwrap();
        // One byte less than the default inline max is inline.
        let small = vec![0x42; DEFAULT_INLINE_MAX - 1];
        let small_hash = Hash::of(&small);
        store.insert(&small_hash, &small).unwrap();
        assert!(contains_inline_for_test(&store, &small_hash).unwrap());
        // Exactly the default inline max is a file.
        let big = vec![0x42; DEFAULT_INLINE_MAX];
        let big_hash = Hash::of(&big);
        store.insert(&big_hash, &big).unwrap();
        let hex = big_hash.to_hex();
        let path = root.join(OBJECTS_DIR).join(&hex[..2]).join(&hex[2..]);
        assert!(path.is_file());
        assert!(!contains_inline_for_test(&store, &big_hash).unwrap());
        let mut expected = vec![small_hash, big_hash];
        expected.sort();
        assert_eq!(store.list().unwrap(), expected);
    }

    #[test]
    fn open_with_custom_inline_max() {
        let (root, hash, bytes) = {
            let root = temp_root("inline_max_opt");
            // A store with a small inline_max stores a 10-byte blob as a file.
            let store = Store::open_with(
                &root,
                &StoreOptions {
                    inline_max: 8,
                    ..StoreOptions::default()
                },
            )
            .unwrap();
            let bytes = b"0123456789".to_vec();
            let hash = Hash::of(&bytes);
            store.insert(&hash, &bytes).unwrap();
            let hex = hash.to_hex();
            let path = root.join(OBJECTS_DIR).join(&hex[..2]).join(&hex[2..]);
            assert!(path.is_file());
            (root, hash, bytes)
        };
        // Reopening with the default inline_max still finds the blob.
        let store = Store::open(&root).unwrap();
        assert_eq!(store.get(&hash).unwrap(), Some(bytes));
        assert!(store.contains(&hash).unwrap());
    }

    #[test]
    fn write_txn_many_inserts_share_one_commit() {
        let root = temp_root("txn_batch");
        let store = Store::open(&root).unwrap();
        {
            let mut txn = store.begin_write().unwrap();
            for i in 0..10_000u32 {
                let bytes = format!("batch blob {i}").into_bytes();
                txn.insert(&Hash::of(&bytes), &bytes).unwrap();
            }
            txn.commit().unwrap();
        }
        assert_eq!(store.list().unwrap().len(), 10_000);
    }

    #[test]
    fn write_txn_drop_without_commit_is_invisible() {
        let root = temp_root("txn_rollback");
        let store = Store::open(&root).unwrap();
        let bytes = b"uncommitted".to_vec();
        let hash = Hash::of(&bytes);
        {
            let mut txn = store.begin_write().unwrap();
            txn.insert(&hash, &bytes).unwrap();
            // Dropped without commit: nothing is visible.
        }
        assert_eq!(store.list().unwrap(), Vec::<Hash>::new());
        assert!(!store.contains(&hash).unwrap());
    }

    #[test]
    fn write_txn_remove_stages_a_removal() {
        let root = temp_root("txn_remove");
        let store = Store::open(&root).unwrap();
        let small = b"small".to_vec();
        let small_hash = Hash::of(&small);
        store.insert(&small_hash, &small).unwrap();
        {
            let mut txn = store.begin_write().unwrap();
            txn.remove(&small_hash).unwrap();
            txn.commit().unwrap();
        }
        assert!(!store.contains(&small_hash).unwrap());
        assert_eq!(store.list().unwrap(), Vec::<Hash>::new());
    }

    #[test]
    fn insert_reader_large_blob_without_buffering() {
        let root = temp_root("reader_large");
        let store = Store::open(&root).unwrap();
        // A deterministic byte stream larger than inline_max.
        let size = (DEFAULT_INLINE_MAX * 3) as u64;
        let mut stream = Vec::new();
        for i in 0..size {
            stream.push((i % 251) as u8);
        }
        let hash = Hash::of(&stream);
        let mut reader = std::io::Cursor::new(stream);
        let returned = store.insert_reader(&hash, Some(size), &mut reader).unwrap();
        assert_eq!(returned, hash);
        assert!(store.contains(&hash).unwrap());
        let hex = hash.to_hex();
        let path = root.join(OBJECTS_DIR).join(&hex[..2]).join(&hex[2..]);
        assert!(path.is_file());
        assert_eq!(fs::metadata(&path).unwrap().len(), size);
    }

    #[test]
    fn insert_reader_small_blob_goes_inline() {
        let root = temp_root("reader_small");
        let store = Store::open(&root).unwrap();
        let bytes = b"a small streamed blob".to_vec();
        let hash = Hash::of(&bytes);
        store
            .insert_reader(&hash, Some(bytes.len() as u64), &bytes[..])
            .unwrap();
        assert!(contains_inline_for_test(&store, &hash).unwrap());
        assert_eq!(store.get(&hash).unwrap(), Some(bytes));
    }

    #[test]
    fn insert_reader_size_mismatch_leaves_nothing() {
        let root = temp_root("reader_size");
        let store = Store::open(&root).unwrap();
        let bytes = vec![7u8; DEFAULT_INLINE_MAX * 2];
        let hash = Hash::of(&bytes);
        let wrong_size = bytes.len() as u64 + 10;
        let err = store
            .insert_reader(&hash, Some(wrong_size), &bytes[..])
            .unwrap_err();
        assert!(matches!(err, Error::SizeMismatch { .. }));
        assert!(!store.contains(&hash).unwrap());
        assert_eq!(store.list().unwrap(), Vec::<Hash>::new());
        // No temporary or final file was left behind either.
        let hex = hash.to_hex();
        let dir = root.join(OBJECTS_DIR).join(&hex[..2]);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn insert_reader_hash_mismatch_leaves_nothing() {
        let root = temp_root("reader_hash");
        let store = Store::open(&root).unwrap();
        let bytes = vec![9u8; DEFAULT_INLINE_MAX * 2];
        let wrong = Hash::from_bytes([0u8; 32]);
        let err = store
            .insert_reader(&wrong, Some(bytes.len() as u64), &bytes[..])
            .unwrap_err();
        assert!(matches!(err, Error::HashMismatch { .. }));
        assert!(!store.contains(&wrong).unwrap());
        assert_eq!(store.list().unwrap(), Vec::<Hash>::new());
        let hex = wrong.to_hex();
        let dir = root.join(OBJECTS_DIR).join(&hex[..2]);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn remove_inline_and_file_blobs() {
        let root = temp_root("remove");
        let store = Store::open(&root).unwrap();
        let small = b"small".to_vec();
        let small_hash = Hash::of(&small);
        store.insert(&small_hash, &small).unwrap();
        let large = vec![0x5a; DEFAULT_INLINE_MAX + 1];
        let large_hash = Hash::of(&large);
        store.insert(&large_hash, &large).unwrap();
        store.remove(&small_hash).unwrap();
        store.remove(&large_hash).unwrap();
        assert!(!store.contains(&small_hash).unwrap());
        assert!(!store.contains(&large_hash).unwrap());
        assert_eq!(store.list().unwrap(), Vec::<Hash>::new());
    }

    #[test]
    fn stale_tmp_files_are_removed_on_open() {
        let root = temp_root("stale_tmp");
        Store::open(&root).unwrap();
        let bytes = vec![0x5a; DEFAULT_INLINE_MAX + 1];
        let hash = Hash::of(&bytes);
        let hex = hash.to_hex();
        let dir = root.join(OBJECTS_DIR).join(&hex[..2]);
        fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join(format!(".tmp-{hex}-0"));
        fs::write(&tmp, b"partial").unwrap();
        Store::open(&root).unwrap();
        assert!(!tmp.exists());
    }

    #[test]
    fn store_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Store>();
    }

    #[test]
    fn readers_run_concurrently_with_a_writer() {
        use std::sync::Arc;
        let root = temp_root("concurrent");
        let store = Arc::new(Store::open(&root).unwrap());
        let bytes = b"shared readable blob".to_vec();
        let hash = Hash::of(&bytes);
        store.insert(&hash, &bytes).unwrap();
        // Readers on several threads while another thread writes.
        let mut handles = Vec::new();
        for _ in 0..4 {
            let store = Arc::clone(&store);
            let bytes = bytes.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..100 {
                    assert_eq!(store.get(&hash).unwrap(), Some(bytes.clone()));
                }
            }));
        }
        {
            let store = Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                for i in 0..50u32 {
                    let blob = format!("writer blob {i}").into_bytes();
                    store.insert(&Hash::of(&blob), &blob).unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(store.list().unwrap().len(), 51);
    }

    #[test]
    fn hash_hex_roundtrip() {
        let bytes = b"hex roundtrip";
        let hash = Hash::of(bytes);
        let hex = hash.to_hex();
        assert_eq!(hex.len(), 64);
        assert_eq!(hash.to_string(), hex);
        assert_eq!(Hash::from_hex(&hex).unwrap(), hash);
        assert_eq!(hex.parse::<Hash>().unwrap(), hash);
        assert_eq!(hash.as_bytes().len(), 32);
        // Display and Debug both use lowercase hex.
        assert_eq!(format!("{hash:?}"), format!("Hash({hex})"));
    }

    #[test]
    fn invalid_hex_rejected() {
        // Too short, too long, uppercase, non-hex characters.
        for bad in [
            "",
            "abc",
            &"a".repeat(63),
            &"a".repeat(65),
            &"A".repeat(64),
            &("a".repeat(62) + "zz"),
        ] {
            let err = Hash::from_hex(bad).unwrap_err();
            assert!(matches!(err, Error::InvalidHash { .. }), "accepted {bad:?}");
        }
        // Exactly 64 lowercase hex characters is accepted.
        assert!(Hash::from_hex(&"0".repeat(64)).is_ok());
        assert!(Hash::from_hex(&"f".repeat(64)).is_ok());
    }

    /// A repository with two snapshots and one whole transition record.
    fn history_with_a_record() -> crate::history::History {
        use crate::history::{History, Snapshot, TransitionRecord};
        use crate::volume::{Base, File, FileKind};
        let one = Hash::of(b"one");
        let two = Hash::of(b"two");
        let mut history = History::new("crates-top5000");
        for (seq, root) in [(1, one), (2, two)] {
            history
                .push_snapshot(Snapshot {
                    seq,
                    root,
                    created: "2026-12-08T19:47:50Z".to_string(),
                })
                .unwrap();
        }
        let hex = two.to_hex();
        let mut record = TransitionRecord {
            bases: vec![Some(Base { seq: 1, root: one })],
            result: Base { seq: 2, root: two },
            keep: vec![one, two],
            tid: String::new(),
            files: vec![File {
                kind: FileKind::Blob,
                path: format!("files/{}/{}", &hex[..2], &hex[2..14]),
                sha256: two,
                size: 4,
                repo: None,
                prerequisites: vec![],
                tips: vec![],
            }],
        };
        record.tid = record.as_transition("crates-top5000").raw_tid();
        history.push_transition(record).unwrap();
        history
    }

    #[test]
    fn a_record_and_the_snapshots_live_apart() {
        use crate::history::Snapshot;
        let root = temp_root("records_apart");
        let store = Store::open(&root).unwrap();
        let mut history = history_with_a_record();
        {
            let mut txn = store.begin_write().unwrap();
            txn.put_history(&history).unwrap();
            txn.commit().unwrap();
        }
        // The snapshots alone are what a reader that does not need the
        // file lists reads.
        let snapshots = store.snapshots("crates-top5000").unwrap().unwrap();
        assert_eq!(snapshots.snapshots, history.snapshots);
        assert_eq!(snapshots.transitions, Vec::new());
        // Adding a snapshot leaves the stored record alone.
        history
            .push_snapshot(Snapshot {
                seq: 3,
                root: Hash::of(b"three"),
                created: "2026-12-09T19:47:50Z".to_string(),
            })
            .unwrap();
        {
            let mut txn = store.begin_write().unwrap();
            txn.put_snapshots(&history).unwrap();
            txn.commit().unwrap();
        }
        let stored = store.history("crates-top5000").unwrap().unwrap();
        assert_eq!(stored.snapshots, history.snapshots);
        assert_eq!(stored.transitions, history.transitions);
        assert!(
            store
                .has_transition("crates-top5000", &history.transitions[0].tid)
                .unwrap()
        );
        assert!(!store.has_transition("crates-top5000", "00000000").unwrap());
    }

    /// A record's files are rows of their own (R73): the history reads
    /// them back in order, one reads alone by its index, the heads carry
    /// none, and trimming a record removes its rows.
    #[test]
    fn a_record_s_files_are_rows() {
        use crate::volume::{File, FileKind};
        let root = temp_root("record-rows");
        let store = Store::open(&root).unwrap();
        let mut history = history_with_a_record();
        let extra = Hash::of(b"extra");
        let hex = extra.to_hex();
        history.transitions[0].files.push(File {
            kind: FileKind::Blob,
            path: format!("files/{}/{}", &hex[..2], &hex[2..14]),
            sha256: extra,
            size: 5,
            repo: None,
            prerequisites: vec![],
            tips: vec![],
        });
        let record = history.transitions[0].clone();
        {
            let mut txn = store.begin_write().unwrap();
            txn.put_history(&history).unwrap();
            txn.commit().unwrap();
        }
        assert_eq!(store.history("crates-top5000").unwrap().unwrap(), history);
        let heads = store.transition_heads("crates-top5000").unwrap();
        assert_eq!(heads.len(), 1);
        assert_eq!(
            (heads[0].tid.as_str(), heads[0].files.len()),
            (record.tid.as_str(), 0)
        );
        assert_eq!(
            store
                .transition_file("crates-top5000", &record.tid, 1)
                .unwrap(),
            Some(record.files[1].clone())
        );
        assert_eq!(
            store
                .transition_file("crates-top5000", &record.tid, 2)
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .transition_file("crates-top5000", "00000000", 0)
                .unwrap(),
            None
        );
        {
            let mut txn = store.begin_write().unwrap();
            txn.retain_transitions("crates-top5000", &mut |_| false)
                .unwrap();
            txn.commit().unwrap();
        }
        assert_eq!(
            store.transition_heads("crates-top5000").unwrap(),
            Vec::new()
        );
        assert_eq!(
            store
                .transition_file("crates-top5000", &record.tid, 0)
                .unwrap(),
            None
        );
    }

    /// A format 3 record, files in its row, is split into a head and rows
    /// when the store opens (R73), and reads back the same.
    #[test]
    fn a_format_3_record_is_split_into_rows() {
        let root = temp_root("format-3-rows");
        let history = history_with_a_record();
        let snapshots = crate::history::History {
            transitions: Vec::new(),
            ..history.clone()
        };
        let record = &history.transitions[0];
        drop(Store::open(&root).unwrap());
        crate::backend::test_put_format_3_history(
            &root,
            "crates-top5000",
            snapshots.to_cjson().unwrap().as_bytes(),
            &[(
                record.result.seq,
                record.tid.clone(),
                record.to_cjson().unwrap().into_bytes(),
            )],
        );
        let store = Store::open(&root).unwrap();
        assert_eq!(store.history("crates-top5000").unwrap().unwrap(), history);
        assert_eq!(
            store
                .transition_file("crates-top5000", &record.tid, 0)
                .unwrap(),
            Some(record.files[0].clone())
        );
        assert_eq!(
            store.transition_heads("crates-top5000").unwrap()[0].files,
            Vec::new()
        );
        drop(store);
        assert_eq!(format_of(&root), Some(FORMAT_VERSION));
    }

    #[test]
    fn a_record_must_name_a_snapshot_the_history_holds() {
        let root = temp_root("records_checked");
        let store = Store::open(&root).unwrap();
        let history = history_with_a_record();
        {
            let mut txn = store.begin_write().unwrap();
            txn.put_history(&history).unwrap();
            txn.commit().unwrap();
        }
        // A record for a repository with no history is refused.
        let record = &history.transitions[0];
        let mut txn = store.begin_write().unwrap();
        let error = txn.put_transition("git-rust", record.as_ref()).unwrap_err();
        assert!(matches!(error, Error::NoHistory { .. }), "{error}");
        // So is a valid record whose result snapshot the history does not
        // hold.
        let four = Hash::of(b"four");
        let mut other = record.clone();
        other.bases = vec![Some(record.result)];
        other.result = crate::volume::Base { seq: 4, root: four };
        other.keep = vec![record.result.root, four];
        other.tid = other.as_transition("crates-top5000").raw_tid();
        let error = txn
            .put_transition("crates-top5000", other.as_ref())
            .unwrap_err();
        assert!(
            error.to_string().contains("is not in the history"),
            "{error}"
        );
    }

    #[test]
    fn histories_roundtrip_through_the_store() {
        use crate::history::{History, Snapshot};
        let root = temp_root("history");
        let store = Store::open(&root).unwrap();
        let mut history = History::new("crates-top5000");
        history
            .push_snapshot(Snapshot {
                seq: 1,
                root: Hash::of(b"snapshot 1"),
                created: "2026-12-08T19:47:50Z".to_string(),
            })
            .unwrap();
        {
            let mut txn = store.begin_write().unwrap();
            txn.put_history(&history).unwrap();
            txn.commit().unwrap();
        }
        assert_eq!(store.history("crates-top5000").unwrap(), Some(history));
        assert_eq!(store.history("git-rust").unwrap(), None);
        assert_eq!(
            store.histories().unwrap(),
            vec!["crates-top5000".to_string()]
        );
        drop(store);
        // Reopening keeps it.
        let store = Store::open(&root).unwrap();
        assert_eq!(
            store.history("crates-top5000").unwrap().unwrap().repository,
            "crates-top5000"
        );
    }

    #[test]
    fn an_uncommitted_history_is_not_visible() {
        use crate::history::{History, Snapshot};
        let root = temp_root("history_rollback");
        let store = Store::open(&root).unwrap();
        let mut history = History::new("debian-bookworm");
        history
            .push_snapshot(Snapshot {
                seq: 1,
                root: Hash::of(b"snapshot 1"),
                created: "2026-12-08T19:47:50Z".to_string(),
            })
            .unwrap();
        {
            let mut txn = store.begin_write().unwrap();
            txn.put_history(&history).unwrap();
            // Dropped without commit.
        }
        assert_eq!(store.history("debian-bookworm").unwrap(), None);
    }

    #[test]
    fn blobs_and_a_history_share_one_transaction() {
        use crate::history::{History, Snapshot};
        let root = temp_root("history_txn");
        let store = Store::open(&root).unwrap();
        let bytes = b"payload of a snapshot".to_vec();
        let hash = Hash::of(&bytes);
        let mut history = History::new("pypi-top");
        history
            .push_snapshot(Snapshot {
                seq: 1,
                root: hash,
                created: "2026-12-08T19:47:50Z".to_string(),
            })
            .unwrap();
        {
            let mut txn = store.begin_write().unwrap();
            txn.insert(&hash, &bytes).unwrap();
            txn.put_history(&history).unwrap();
            txn.commit().unwrap();
        }
        assert!(store.contains(&hash).unwrap());
        assert_eq!(store.history("pypi-top").unwrap(), Some(history));
    }
}
