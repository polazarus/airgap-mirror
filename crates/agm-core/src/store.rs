//! Hybrid blob store (protocol §2, DESIGN §3.1).
//!
//! A blob is identified by the SHA-256 of its bytes. Blobs under
//! [`DEFAULT_INLINE_MAX`] are stored in the `redb` database; larger blobs
//! are stored as files under `objects/<hh>/<hex>`, written to a temporary
//! file, checked against their hash and renamed into place.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use sha2::{Digest, Sha256};

/// Blobs with fewer than this many bytes are stored in the database.
pub const DEFAULT_INLINE_MAX: usize = 64 * 1024;

/// The database file, in the store root.
pub const DB_FILE: &str = "store.redb";

/// The directory that holds the large blobs.
pub const OBJECTS_DIR: &str = "objects";

/// A blob hash: the SHA-256 of the blob's bytes, as lowercase hex.
pub type Hash = String;

const BLOBS_TABLE: TableDefinition<String, Vec<u8>> = TableDefinition::new("blobs");

/// The error type of the store.
#[derive(Debug)]
pub enum Error {
    /// The given hash is not the SHA-256 of the given bytes.
    HashMismatch {
        /// The hash that was given.
        expected: String,
        /// The hash of the bytes.
        actual: String,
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
    /// A redb error.
    Redb(redb::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::HashMismatch { expected, actual } => {
                write!(f, "hash mismatch: expected {expected}, got {actual}")
            }
            Error::SizeMismatch { expected, actual } => {
                write!(f, "size mismatch: expected {expected} bytes, got {actual}")
            }
            Error::Io(e) => write!(f, "io error: {e}"),
            Error::Redb(e) => write!(f, "redb error: {e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            Error::Redb(e) => Some(e),
            Error::HashMismatch { .. } | Error::SizeMismatch { .. } => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<redb::Error> for Error {
    fn from(e: redb::Error) -> Self {
        Error::Redb(e)
    }
}

/// The SHA-256 of `bytes`, as lowercase hex.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> Hash {
    digest_to_hash(&Sha256::digest(bytes))
}

/// The lowercase hex encoding of a SHA-256 digest.
fn digest_to_hash(digest: &[u8]) -> Hash {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Options for opening a store.
#[derive(Debug, Clone)]
pub struct StoreOptions {
    /// Blobs below this size are stored in the database.
    pub inline_max: usize,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            inline_max: DEFAULT_INLINE_MAX,
        }
    }
}

/// The store: a `redb` database for small blobs and the `objects/` files
/// for large blobs.
pub struct Store {
    db: Database,
    objects_root: PathBuf,
    inline_max: usize,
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
        let db = Database::create(root.join(DB_FILE)).map_err(redb_err)?;
        ensure_blob_table(&db)?;
        let inline_max = options.inline_max;
        Ok(Self {
            db,
            objects_root: root.join(OBJECTS_DIR),
            inline_max,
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
        let txn = self.db.begin_write().map_err(redb_err)?;
        Ok(WriteTxn { txn, store: self })
    }

    /// Insert a blob identified by `hash` and `bytes`.
    ///
    /// `hash` must be the SHA-256 of `bytes`; otherwise an error is
    /// returned and nothing is stored.
    ///
    /// Blobs with fewer than [`DEFAULT_INLINE_MAX`] bytes are stored in
    /// the database; larger ones are stored as files under
    /// `objects/<hh>/<hex>`.
    ///
    /// # Errors
    /// Returns an error if the hash does not match the bytes, or if the
    /// blob cannot be stored.
    pub fn insert(&self, hash: &str, bytes: &[u8]) -> Result<String, Error> {
        let actual = sha256_hex(bytes);
        if hash != actual {
            return Err(Error::HashMismatch {
                expected: hash.to_string(),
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
        expected: &str,
        expected_size: Option<u64>,
        mut reader: impl Read,
    ) -> Result<Hash, Error> {
        let (tmp, dir, final_path) = self.prepare_file(expected)?;
        let (digest, size) = {
            let mut file = fs::File::create(&tmp)?;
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
        let actual = digest_to_hash(&digest);
        if actual != expected {
            let _ = fs::remove_file(&tmp);
            return Err(Error::HashMismatch {
                expected: expected.to_string(),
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

    /// Get the bytes of the blob `hash`.
    ///
    /// Returns `Ok(None)` if the store does not contain the blob.
    ///
    /// # Errors
    /// Returns an error if the blob cannot be read.
    pub fn get(&self, hash: &str) -> Result<Option<Vec<u8>>, Error> {
        if let Some(bytes) = self.get_inline(hash)? {
            return Ok(Some(bytes));
        }
        match self.object_path(hash) {
            Some(path) => match fs::read(&path) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(Error::Io(e)),
            },
            None => Ok(None),
        }
    }

    /// Whether the store contains the blob `hash`.
    ///
    /// # Errors
    /// Returns an error if the store cannot be read.
    pub fn contains(&self, hash: &str) -> Result<bool, Error> {
        if self.contains_inline(hash)? {
            return Ok(true);
        }
        match self.object_path(hash) {
            Some(path) => Ok(path.exists()),
            None => Ok(false),
        }
    }

    /// Remove the blob `hash`, if present.
    ///
    /// Removing a blob that is not present is not an error.
    ///
    /// # Errors
    /// Returns an error if the blob cannot be removed.
    pub fn remove(&self, hash: &str) -> Result<(), Error> {
        let mut txn = self.begin_write()?;
        txn.remove(hash)?;
        txn.commit()?;
        Ok(())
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

    /// The path of the file that would hold the blob `hash`, if `hash` is
    /// a valid blob hash.
    fn object_path(&self, hash: &str) -> Option<PathBuf> {
        let bytes = hash.as_bytes();
        if bytes.len() != 64 || !bytes.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        Some(self.objects_root.join(&hash[..2]).join(&hash[2..]))
    }

    /// Read the blob from the database, if it is stored there.
    fn get_inline(&self, hash: &str) -> Result<Option<Vec<u8>>, Error> {
        let txn = self.db.begin_read().map_err(redb_err)?;
        let table = txn.open_table(BLOBS_TABLE).map_err(redb_err)?;
        let key = hash.to_string();
        let entry = table.get(&key).map_err(redb_err)?;
        match entry {
            Some(guard) => Ok(Some(guard.value())),
            None => Ok(None),
        }
    }

    /// Whether the store contains the blob `hash` inline, without
    /// reading the value (S7).
    fn contains_inline(&self, hash: &str) -> Result<bool, Error> {
        let txn = self.db.begin_read().map_err(redb_err)?;
        let table = txn.open_table(BLOBS_TABLE).map_err(redb_err)?;
        let key = hash.to_string();
        // `get` returns a guard; dropping it without calling `value()`
        // avoids copying the blob.
        Ok(table.get(&key).map_err(redb_err)?.is_some())
    }

    /// Write `bytes` as a file under `objects/<hh>/<hex>`.
    ///
    /// `hash` is already known to be the SHA-256 of `bytes`.
    fn write_file_bytes(&self, hash: &str, bytes: &[u8]) -> Result<(), Error> {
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
    fn prepare_file(&self, hash: &str) -> Result<(PathBuf, PathBuf, PathBuf), Error> {
        // `hash` is 64 hex characters (checked by the callers).
        let dir = self.objects_root.join(&hash[..2]);
        fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!(".tmp-{}-{}", hash, tmp_counter()));
        let final_path = dir.join(&hash[2..]);
        Ok((tmp, dir, final_path))
    }

    /// The hashes of the blobs stored in the database.
    fn list_inline(&self) -> Result<Vec<Hash>, Error> {
        let txn = self.db.begin_read().map_err(redb_err)?;
        let table = txn.open_table(BLOBS_TABLE).map_err(redb_err)?;
        let range = table.iter().map_err(redb_err)?;
        let mut hashes = Vec::new();
        for item in range {
            let (key, _value) = item.map_err(redb_err)?;
            hashes.push(key.value());
        }
        Ok(hashes)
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
                hashes.push(format!("{shard}{name}"));
            }
        }
        Ok(hashes)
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
    txn: redb::WriteTransaction,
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
    pub fn insert(&mut self, hash: &str, bytes: &[u8]) -> Result<(), Error> {
        let actual = sha256_hex(bytes);
        if hash != actual {
            return Err(Error::HashMismatch {
                expected: hash.to_string(),
                actual,
            });
        }
        if bytes.len() < self.store.inline_max {
            let mut table = self.txn.open_table(BLOBS_TABLE).map_err(redb_err)?;
            table
                .insert(&hash.to_string(), bytes.to_vec())
                .map_err(redb_err)?;
        } else {
            self.store.write_file_bytes(&actual, bytes)?;
        }
        Ok(())
    }

    /// Remove the blob `hash`, if present.
    ///
    /// Removing a blob that is not present is not an error.
    ///
    /// # Errors
    /// Returns an error if the blob cannot be removed.
    pub fn remove(&mut self, hash: &str) -> Result<(), Error> {
        // Remove the entry from the database, if any.
        {
            let mut table = self.txn.open_table(BLOBS_TABLE).map_err(redb_err)?;
            table.remove(&hash.to_string()).map_err(redb_err)?;
        }
        // Remove the file, if any.
        if let Some(path) = self.store.object_path(hash)
            && path.exists()
        {
            fs::remove_file(&path)?;
        }
        Ok(())
    }

    /// Commit the transaction, persisting all staged changes.
    ///
    /// # Errors
    /// Returns an error if the commit fails.
    pub fn commit(self) -> Result<(), Error> {
        self.txn.commit().map_err(redb_err)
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

fn ensure_blob_table(db: &Database) -> Result<(), Error> {
    let txn = db.begin_write().map_err(redb_err)?;
    {
        let _table = txn.open_table(BLOBS_TABLE).map_err(redb_err)?;
    }
    txn.commit().map_err(redb_err)?;
    Ok(())
}

/// Convert a redb error into the store error type.
fn redb_err<E>(e: E) -> Error
where
    E: Into<redb::Error>,
{
    Error::Redb(e.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test-only access to the private inline-contains check.
    fn contains_inline_for_test(store: &Store, hash: &str) -> Result<bool, Error> {
        store.contains_inline(hash)
    }

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agm-core-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn small_blob_roundtrip() {
        let root = temp_root("small");
        let store = Store::open(&root).unwrap();
        let bytes = b"hello agm";
        let hash = sha256_hex(bytes);
        store.insert(&hash, bytes).unwrap();
        assert!(store.contains(&hash).unwrap());
        assert_eq!(store.get(&hash).unwrap(), Some(bytes.to_vec()));
        let hashes = store.list().unwrap();
        assert_eq!(hashes, vec![hash]);
    }

    #[test]
    fn large_blob_file_storage() {
        let root = temp_root("large");
        let store = Store::open(&root).unwrap();
        let bytes = vec![0x5a; DEFAULT_INLINE_MAX + 1];
        let hash = sha256_hex(&bytes);
        store.insert(&hash, &bytes).unwrap();
        assert!(store.contains(&hash).unwrap());
        assert_eq!(store.get(&hash).unwrap(), Some(bytes.clone()));
        // The large blob is stored as a file under objects/<hh>/<hex>.
        let path = root.join(OBJECTS_DIR).join(&hash[..2]).join(&hash[2..]);
        assert!(path.is_file());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(store.list().unwrap(), vec![hash]);
    }

    #[test]
    fn wrong_hash_rejection() {
        let root = temp_root("wrong");
        let store = Store::open(&root).unwrap();
        let bytes = b"data";
        let wrong = "0".repeat(64);
        let err = store.insert(&wrong, bytes).unwrap_err();
        assert!(matches!(err, Error::HashMismatch { .. }));
        assert!(!store.contains(&wrong).unwrap());
        assert_eq!(store.list().unwrap(), Vec::<Hash>::new());
    }

    #[test]
    fn reopen_returns_same_blobs() {
        let root = temp_root("reopen");
        let store = Store::open(&root).unwrap();
        let bytes = b"hello agm";
        let hash = sha256_hex(bytes);
        store.insert(&hash, bytes).unwrap();
        drop(store);
        let store = Store::open(&root).unwrap();
        assert_eq!(store.list().unwrap(), vec![hash.clone()]);
        assert_eq!(store.get(&hash).unwrap(), Some(b"hello agm".to_vec()));
    }

    #[test]
    fn inline_max_boundary() {
        let root = temp_root("inline_max");
        let store = Store::open(&root).unwrap();
        // One byte less than the default inline max is inline.
        let small = vec![0x42; DEFAULT_INLINE_MAX - 1];
        let small_hash = sha256_hex(&small);
        store.insert(&small_hash, &small).unwrap();
        assert!(contains_inline_for_test(&store, &small_hash).unwrap());
        // Exactly the default inline max is a file.
        let big = vec![0x42; DEFAULT_INLINE_MAX];
        let big_hash = sha256_hex(&big);
        store.insert(&big_hash, &big).unwrap();
        let path = root
            .join(OBJECTS_DIR)
            .join(&big_hash[..2])
            .join(&big_hash[2..]);
        assert!(path.is_file());
        assert!(!contains_inline_for_test(&store, &big_hash).unwrap());
        let expected = vec![small_hash, big_hash];
        assert_eq!(store.list().unwrap(), expected);
    }

    #[test]
    fn open_with_custom_inline_max() {
        let (root, hash, bytes) = {
            let root = temp_root("inline_max_opt");
            // A store with a small inline_max stores a 10-byte blob as a file.
            let store = Store::open_with(&root, &StoreOptions { inline_max: 8 }).unwrap();
            let bytes = b"0123456789".to_vec();
            let hash = sha256_hex(&bytes);
            store.insert(&hash, &bytes).unwrap();
            let path = root.join(OBJECTS_DIR).join(&hash[..2]).join(&hash[2..]);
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
                let hash = sha256_hex(&bytes);
                txn.insert(&hash, &bytes).unwrap();
            }
            txn.commit().unwrap();
        }
        let hashes = store.list().unwrap();
        assert_eq!(hashes.len(), 10_000);
    }

    #[test]
    fn write_txn_drop_without_commit_is_invisible() {
        let root = temp_root("txn_rollback");
        let store = Store::open(&root).unwrap();
        let bytes = b"uncommitted".to_vec();
        let hash = sha256_hex(&bytes);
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
        let small_hash = sha256_hex(&small);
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
        let mut hasher = Sha256::new();
        let mut stream = Vec::new();
        for i in 0..size {
            let byte = (i % 251) as u8;
            hasher.update([byte]);
            stream.push(byte);
        }
        let hash = digest_to_hash(&hasher.finalize());
        let mut reader = std::io::Cursor::new(stream);
        let returned = store.insert_reader(&hash, Some(size), &mut reader).unwrap();
        assert_eq!(returned, hash);
        assert!(store.contains(&hash).unwrap());
        let path = root.join(OBJECTS_DIR).join(&hash[..2]).join(&hash[2..]);
        assert!(path.is_file());
        assert_eq!(fs::metadata(&path).unwrap().len(), size);
    }

    #[test]
    fn insert_reader_small_blob_goes_inline() {
        let root = temp_root("reader_small");
        let store = Store::open(&root).unwrap();
        let bytes = b"a small streamed blob".to_vec();
        let hash = sha256_hex(&bytes);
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
        let hash = sha256_hex(&bytes);
        let wrong_size = bytes.len() as u64 + 10;
        let err = store
            .insert_reader(&hash, Some(wrong_size), &bytes[..])
            .unwrap_err();
        assert!(matches!(err, Error::SizeMismatch { .. }));
        assert!(!store.contains(&hash).unwrap());
        assert_eq!(store.list().unwrap(), Vec::<Hash>::new());
        // No temporary or final file was left behind either.
        let dir = root.join(OBJECTS_DIR).join(&hash[..2]);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn insert_reader_hash_mismatch_leaves_nothing() {
        let root = temp_root("reader_hash");
        let store = Store::open(&root).unwrap();
        let bytes = vec![9u8; DEFAULT_INLINE_MAX * 2];
        let wrong = "0".repeat(64);
        let err = store
            .insert_reader(&wrong, Some(bytes.len() as u64), &bytes[..])
            .unwrap_err();
        assert!(matches!(err, Error::HashMismatch { .. }));
        assert!(!store.contains(&wrong).unwrap());
        assert_eq!(store.list().unwrap(), Vec::<Hash>::new());
        let dir = root.join(OBJECTS_DIR).join(&wrong[..2]);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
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
        let hash = sha256_hex(&bytes);
        store.insert(&hash, &bytes).unwrap();
        // Readers on several threads while another thread writes.
        let mut handles = Vec::new();
        for _ in 0..4 {
            let store = Arc::clone(&store);
            let hash = hash.clone();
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
                    let h = sha256_hex(&blob);
                    store.insert(&h, &blob).unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(store.list().unwrap().len(), 51);
    }

    #[test]
    fn remove_inline_and_file_blobs() {
        let root = temp_root("remove");
        let store = Store::open(&root).unwrap();
        let small = b"small".to_vec();
        let small_hash = sha256_hex(&small);
        store.insert(&small_hash, &small).unwrap();
        let large = vec![0x5a; DEFAULT_INLINE_MAX + 1];
        let large_hash = sha256_hex(&large);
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
        let hash = sha256_hex(&bytes);
        let dir = root.join(OBJECTS_DIR).join(&hash[..2]);
        fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join(format!(".tmp-{hash}-0"));
        fs::write(&tmp, b"partial").unwrap();
        Store::open(&root).unwrap();
        assert!(!tmp.exists());
    }
}
