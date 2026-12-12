//! The store's database backend (R33).
//!
//! [`crate::store`] keeps the store's behaviour: which blobs are inline,
//! how a history is split into records, the format version and its
//! migrations. This module is the seam under it, and the only place in the
//! crate where the engine is named. A second engine (R34) implements these
//! traits and nothing else.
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
//! - **the format number**, read and written in the opening transaction;
//! - **batches:** writes are staged and visible only when committed, and a
//!   batch can read what it has staged (a transition is checked against the
//!   snapshots written in the same transaction);
//! - **space statistics** ([`crate::store::Space`]).

use crate::store::{Error, Hash, Space};

pub(crate) mod redb;

/// Open the database a store keeps its inline blobs and metadata in.
///
/// # Errors
/// Returns an error if the database cannot be opened.
pub(crate) fn open(path: &std::path::Path, cache_bytes: usize) -> Result<Box<dyn Backend>, Error> {
    Ok(Box::new(redb::open(path, cache_bytes)?))
}

/// An in-memory database, for tests: the same code paths, no fsync per
/// commit.
#[cfg(test)]
pub(crate) fn open_in_memory() -> Result<Box<dyn Backend>, Error> {
    Ok(Box::new(redb::open_in_memory()?))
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

    /// The transition records of `repository`, oldest first.
    fn records(&self, repository: &str) -> Result<Vec<Vec<u8>>, Error>;

    /// Whether `repository` holds a record with the transition id `tid`.
    fn has_record(&self, repository: &str, tid: &str) -> Result<bool, Error>;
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

    /// Stage the removal of every transition record of `repository`.
    fn delete_records(&mut self, repository: &str) -> Result<(), Error>;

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

    /// Record the store format.
    fn set_format(&mut self, format: u64) -> Result<(), Error>;

    /// Persist everything staged, atomically.
    ///
    /// # Errors
    /// Returns an error if the batch cannot be committed.
    fn commit(self: Box<Self>) -> Result<(), Error>;
}
