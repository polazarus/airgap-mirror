//! The store's database backend (R33).
//!
//! [`crate::store`] keeps the store's behaviour: which blobs are inline,
//! how a history is split into records, the format version and its
//! migrations. This module is the seam under it, and the only place in the
//! crate where the engine is named. R34 measured a second engine (fjall)
//! against redb through these traits and kept redb (DESIGN §12, decision
//! 28); the traits stay for the next one, a pack-file backend.
//!
//! The traits are deliberately semantic rather than a generic key-value
//! table: a blob, a history document, a transition record and the format
//! number are the only things the store keeps, so an engine that maps them
//! on its own layout needs no table model to imitate.
//!
//! An implementation must give:
//!
//! - **blobs:** get, contains, list, insert, remove, for the blobs stored in
//!   the database (the ones under the store's inline limit);
//! - **histories:** the document of a repository, the ids of the
//!   repositories, the transition records of one repository (oldest first)
//!   and whether one holds a given `tid`;
//! - **fetch entries** (R72): one small value per upstream and URL, read
//!   one at a time or walked in URL order;
//! - **the format number**, read and written in the opening transaction;
//! - **batches:** writes are staged and visible only when committed, and a
//!   batch can read what it has staged (a transition is checked against the
//!   snapshots written in the same transaction);
//! - **space statistics** ([`crate::store::Space`]),
//! - **the backend's name**, recorded in a marker file in the store root so
//!   that a store of another engine is refused rather than misread.

use crate::store::{Error, Hash, Space};

pub(crate) mod redb;

/// The name of the backend this build uses.
pub(crate) const NAME: &str = "redb";

/// The marker file, in the store root, that records which backend wrote the
/// store.
///
/// The two engines lay their files out differently and cannot read each
/// other's, so a store of the other backend is refused with a clear message
/// rather than opened and misread, as a newer format is ([`crate::store::
/// Error::DifferentBackend`]).
pub(crate) const MARKER: &str = "backend";

/// Open the database a store keeps its inline blobs and metadata in,
/// refusing one written by the other backend.
///
/// # Errors
/// Returns an error if the database cannot be opened, or if `root` holds a
/// store of the other backend.
pub(crate) fn open(root: &std::path::Path, cache_bytes: usize) -> Result<Box<dyn Backend>, Error> {
    let marker = root.join(MARKER);
    let found = std::fs::read_to_string(&marker)
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        // A store made before backends were recorded is redb's, which its
        // file on disk tells: never adopt it as another backend's and
        // leave its blobs behind.
        .or_else(|| {
            root.join(crate::store::DB_FILE)
                .is_file()
                .then(|| "redb".to_string())
        });
    if let Some(found) = &found
        && found != NAME
    {
        return Err(Error::DifferentBackend {
            found: found.clone(),
            used: NAME,
        });
    }
    let backend: Box<dyn Backend> = Box::new(self::redb::open(root, cache_bytes)?);
    if found.is_none() {
        std::fs::write(&marker, format!("{NAME}\n"))?;
    }
    Ok(backend)
}

/// The format a store at `root` records, for the store's own tests.
#[cfg(test)]
pub(crate) fn test_format(root: &std::path::Path) -> Option<u64> {
    let backend = open(root, 0).ok()?;
    let mut batch = backend.write().ok()?;
    batch.prepare().ok()?;
    batch.format().ok()?
}

/// Record a format in the store at `root`, for the store's own tests.
#[cfg(test)]
pub(crate) fn test_set_format(root: &std::path::Path, format: Option<u64>) {
    let backend = open(root, 0).expect("open the store");
    let mut batch = backend.write().expect("begin a batch");
    batch.prepare().expect("prepare the batch");
    batch.set_format(format).expect("set the format");
    batch.commit().expect("commit the format");
}

/// Write a history the way format 1 did: one document holding its
/// snapshots and every transition record, for the store's own tests.
#[cfg(test)]
pub(crate) fn test_put_format_1_history(root: &std::path::Path, repository: &str, document: &[u8]) {
    let backend = open(root, 0).expect("open the store");
    let mut batch = backend.write().expect("begin a batch");
    batch.prepare().expect("prepare the batch");
    batch
        .put_history_document(repository, document)
        .expect("write the document");
    batch.set_format(Some(1)).expect("set the format");
    batch.commit().expect("commit the document");
}

/// Write a history the way format 3 did: its snapshots in its document,
/// and each transition record as one value, files included, for the
/// store's own tests.
#[cfg(test)]
pub(crate) fn test_put_format_3_history(
    root: &std::path::Path,
    repository: &str,
    document: &[u8],
    records: &[(u64, String, Vec<u8>)],
) {
    let backend = open(root, 0).expect("open the store");
    let mut batch = backend.write().expect("begin a batch");
    batch.prepare().expect("prepare the batch");
    batch
        .delete_records(repository)
        .expect("forget the records");
    batch
        .put_history_document(repository, document)
        .expect("write the document");
    for (seq, tid, text) in records {
        batch
            .put_record(repository, *seq, tid, text)
            .expect("write a record");
    }
    batch.set_format(Some(3)).expect("set the format");
    batch.commit().expect("commit the history");
}

/// An in-memory database, for tests: the same code paths, no fsync per
/// commit. The tests that need the store on disk open one in a directory.
#[cfg(test)]
pub(crate) fn open_in_memory() -> Result<Box<dyn Backend>, Error> {
    Ok(Box::new(self::redb::open_in_memory()?))
}

/// The database a store keeps its inline blobs and metadata in.
pub(crate) trait Backend: Send + Sync {
    /// A read snapshot, consistent as of now and unaffected by later
    /// writes.
    fn read(&self) -> Result<Box<dyn Snapshot + '_>, Error>;

    /// A batch of staged writes; nothing is visible until it commits. A
    /// batch dropped without committing is aborted.
    fn write(&self) -> Result<Box<dyn Batch + '_>, Error>;

    /// How the database's space is used.
    fn space(&self) -> Result<Space, Error>;
}

/// Reads from one consistent view of the database.
pub(crate) trait Snapshot {
    /// The inline blob `hash`, if the database holds it.
    fn blob(&self, hash: &Hash) -> Result<Option<Vec<u8>>, Error>;

    /// Whether the database holds the inline blob `hash`, without reading
    /// it.
    fn contains_blob(&self, hash: &Hash) -> Result<bool, Error>;

    /// Every inline blob hash, sorted.
    fn blobs(&self) -> Result<Vec<Hash>, Error>;

    /// The history document of `repository`, as stored: its snapshots,
    /// with no transition records.
    fn history_document(&self, repository: &str) -> Result<Option<Vec<u8>>, Error>;

    /// The repositories with a history document, sorted.
    fn history_ids(&self) -> Result<Vec<String>, Error>;

    /// The transition records of `repository`, oldest first: each its
    /// head, with no files (R73).
    fn records(&self, repository: &str) -> Result<Vec<Vec<u8>>, Error>;

    /// Hand `visit` each file of the record `(repository, seq, tid)`, in
    /// index order, until it returns an error.
    fn record_files(
        &self,
        repository: &str,
        seq: u64,
        tid: &str,
        visit: &mut dyn FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error>;

    /// The file `index` of the record `(repository, seq, tid)`.
    fn record_file(
        &self,
        repository: &str,
        seq: u64,
        tid: &str,
        index: u64,
    ) -> Result<Option<Vec<u8>>, Error>;

    /// Whether `repository` holds a record with the transition id `tid`.
    fn has_record(&self, repository: &str, tid: &str) -> Result<bool, Error>;

    /// The fetch entry of `url` under `upstream`, as stored.
    fn fetch_entry(&self, upstream: &str, url: &str) -> Result<Option<Vec<u8>>, Error>;

    /// Hand `visit` each fetch entry of `upstream`, in URL order, until it
    /// returns an error.
    fn fetch_entries(
        &self,
        upstream: &str,
        visit: &mut crate::store::FetchVisit<'_>,
    ) -> Result<(), Error>;
}

/// A batch of staged writes, with the reads a writer needs to validate
/// them.
pub(crate) trait Batch {
    /// Stage the inline blob `hash`. `bytes` is already known to hash to
    /// `hash`.
    fn insert_blob(&mut self, hash: &Hash, bytes: &[u8]) -> Result<(), Error>;

    /// Stage the removal of the inline blob `hash`. Removing one that is
    /// not there is not an error.
    fn remove_blob(&mut self, hash: &Hash) -> Result<(), Error>;

    /// Stage the history document of `repository`.
    fn put_history_document(&mut self, repository: &str, text: &[u8]) -> Result<(), Error>;

    /// Stage one transition record of `repository`, keyed by its result
    /// sequence number and its `tid`.
    fn put_record(
        &mut self,
        repository: &str,
        seq: u64,
        tid: &str,
        text: &[u8],
    ) -> Result<(), Error>;

    /// Stage one file of a transition record, by its index in the
    /// record's `files` (R73).
    fn put_record_file(
        &mut self,
        repository: &str,
        seq: u64,
        tid: &str,
        index: u64,
        text: &[u8],
    ) -> Result<(), Error>;

    /// Stage the removal of every transition record of `repository`, and
    /// of their files.
    fn delete_records(&mut self, repository: &str) -> Result<(), Error>;

    /// Stage the removal of one transition record and of its files.
    fn delete_record(&mut self, repository: &str, seq: u64, tid: &str) -> Result<(), Error>;

    /// The transition records of `repository` as this batch sees them, as
    /// stored: before format 4, each with its files.
    fn staged_records(&mut self, repository: &str) -> Result<Vec<Vec<u8>>, Error>;

    /// Stage the fetch entry of `url` under `upstream`.
    fn put_fetch_entry(&mut self, upstream: &str, url: &str, value: &[u8]) -> Result<(), Error>;

    /// The fetch entry of `url` under `upstream` as this batch sees it.
    fn staged_fetch_entry(&mut self, upstream: &str, url: &str) -> Result<Option<Vec<u8>>, Error>;

    /// The history document of `repository` as this batch sees it.
    fn history_document(&mut self, repository: &str) -> Result<Option<Vec<u8>>, Error>;

    /// The repositories with a history document, as this batch sees them.
    fn history_ids(&mut self) -> Result<Vec<String>, Error>;

    /// Create whatever this backend needs to exist, inside this batch, so
    /// that an empty database can be read. The opening transaction calls it
    /// before it reads the format, so a store this build refuses is left
    /// unwritten.
    fn prepare(&mut self) -> Result<(), Error>;

    /// The store format this database records, if it records one.
    fn format(&mut self) -> Result<Option<u64>, Error>;

    /// Record the store format, or forget it with `None` (only a test
    /// needs that).
    fn set_format(&mut self, format: Option<u64>) -> Result<(), Error>;

    /// Persist everything staged, atomically.
    ///
    /// # Errors
    /// Returns an error if the batch cannot be committed.
    fn commit(self: Box<Self>) -> Result<(), Error>;
}
