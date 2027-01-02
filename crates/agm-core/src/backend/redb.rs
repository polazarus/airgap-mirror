//! The `redb` backend (R33, DESIGN §3.1).
//!
//! `redb` is a pure-Rust embedded store: one file, atomic commits, a page
//! cache. The store's four tables live here and nowhere else:
//!
//! - `blobs`: the inline blobs, keyed by their 32-byte hash;
//! - `histories`: one document per repository, its snapshots only;
//! - `transitions`: one entry per transition record, keyed
//!   `<repository>\0<result seq:020>\0<tid>`, so keys sort oldest first and
//!   two transitions that produce the same snapshot stay apart;
//! - `fetch_index`: one entry per upstream and URL, keyed
//!   `<upstream>\0<url>`, so an upstream's entries sort by URL (R72);
//! - `transition_files`: the files of each transition record, keyed by
//!   the record's key, a zero byte and the file's index on ten digits, so a
//!   record's files sort in index order (R73);
//! - `meta`: the format version.

use std::path::Path;

use redb::{Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition};

use super::{Backend, Batch, Snapshot};
use crate::store::{Error, Hash, Space};

const BLOBS_TABLE: TableDefinition<Hash, Vec<u8>> = TableDefinition::new("blobs");
const HISTORIES_TABLE: TableDefinition<&str, Vec<u8>> = TableDefinition::new("histories");
const TRANSITIONS_TABLE: TableDefinition<&str, Vec<u8>> = TableDefinition::new("transitions");
const META_TABLE: TableDefinition<&str, u64> = TableDefinition::new("meta");
const FETCH_TABLE: TableDefinition<&str, Vec<u8>> = TableDefinition::new("fetch_index");
const RECORD_FILES_TABLE: TableDefinition<&str, Vec<u8>> = TableDefinition::new("transition_files");

/// The key of the format version in the `meta` table.
const FORMAT_KEY: &str = "format";

impl redb::Value for Hash {
    type SelfType<'a>
        = Hash
    where
        Self: 'a;
    type AsBytes<'a>
        = [u8; 32]
    where
        Self: 'a;

    fn fixed_width() -> Option<usize> {
        Some(32)
    }

    fn from_bytes<'a>(data: &'a [u8]) -> Self::SelfType<'a>
    where
        Self: 'a,
    {
        let mut out = [0u8; 32];
        out.copy_from_slice(data);
        Hash::from_bytes(out)
    }

    fn as_bytes<'a, 'b: 'a>(value: &'a Self::SelfType<'b>) -> Self::AsBytes<'a>
    where
        Self: 'b,
    {
        *value.as_bytes()
    }

    fn type_name() -> redb::TypeName {
        redb::TypeName::new("agm_core::store::Hash")
    }
}

impl redb::Key for Hash {
    fn compare(data1: &[u8], data2: &[u8]) -> std::cmp::Ordering {
        data1.cmp(data2)
    }
}

/// The `redb` database of one store.
pub(crate) struct Redb {
    db: Database,
}

/// Open the database in `root`, `store.redb`, with a page cache of
/// `cache_bytes`.
pub(crate) fn open(root: &Path, cache_bytes: usize) -> Result<Redb, Error> {
    let db = Database::builder()
        .set_cache_size(cache_bytes)
        .create(root.join(crate::store::DB_FILE))
        .map_err(|error| match error {
            redb::DatabaseError::DatabaseAlreadyOpen => Error::InUse {
                path: root.to_path_buf(),
            },
            other => err(other),
        })?;
    Ok(Redb { db })
}

/// An in-memory database, for tests: the same code paths, no fsync per
/// commit.
#[cfg(test)]
pub(crate) fn open_in_memory() -> Result<Redb, Error> {
    let db = Database::builder()
        .create_with_backend(redb::backends::InMemoryBackend::new())
        .map_err(err)?;
    Ok(Redb { db })
}

/// Create every table in this transaction, so a new store has the current
/// layout and a read of an empty table works.
fn create_tables(txn: &redb::WriteTransaction) -> Result<(), Error> {
    let _blobs = txn.open_table(BLOBS_TABLE).map_err(err)?;
    let _histories = txn.open_table(HISTORIES_TABLE).map_err(err)?;
    let _records = txn.open_table(TRANSITIONS_TABLE).map_err(err)?;
    let _meta = txn.open_table(META_TABLE).map_err(err)?;
    let _fetch = txn.open_table(FETCH_TABLE).map_err(err)?;
    let _files = txn.open_table(RECORD_FILES_TABLE).map_err(err)?;
    Ok(())
}

/// The key of a fetch entry: the upstream, a zero byte, the URL. Neither
/// holds a zero byte: an upstream is a configured id, a URL is printable.
fn fetch_key(upstream: &str, url: &str) -> String {
    format!("{upstream}\u{0}{url}")
}

/// The key prefix of a repository's transition records.
fn record_prefix(repository: &str) -> String {
    format!("{repository}\u{0}")
}

/// The key of one transition record: the repository, the result sequence
/// number padded so keys sort oldest first, and the `tid` (protocol §4.2.2).
fn record_key(repository: &str, seq: u64, tid: &str) -> String {
    format!("{repository}\u{0}{seq:020}\u{0}{tid}")
}

/// The key of one file of a transition record: the record's key, then the
/// index padded so a record's files sort in order.
fn record_file_key(repository: &str, seq: u64, tid: &str, index: u64) -> String {
    format!("{}\u{0}{index:010}", record_key(repository, seq, tid))
}

/// Remove every key of `table` that starts with `prefix`.
fn remove_prefix(
    txn: &redb::WriteTransaction,
    table: TableDefinition<&str, Vec<u8>>,
    prefix: &str,
) -> Result<(), Error> {
    let mut keys: Vec<String> = Vec::new();
    {
        let table = txn.open_table(table).map_err(err)?;
        for item in table.range(prefix..).map_err(err)? {
            let (key, _value) = item.map_err(err)?;
            let key = key.value();
            if !key.starts_with(prefix) {
                break;
            }
            keys.push(key.to_string());
        }
    }
    let mut table = txn.open_table(table).map_err(err)?;
    for key in keys {
        table.remove(key.as_str()).map_err(err)?;
    }
    Ok(())
}

impl Backend for Redb {
    fn read(&self) -> Result<Box<dyn Snapshot + '_>, Error> {
        Ok(Box::new(Readers {
            txn: self.db.begin_read().map_err(err)?,
        }))
    }

    fn write(&self) -> Result<Box<dyn Batch + '_>, Error> {
        Ok(Box::new(Writers {
            txn: self.db.begin_write().map_err(err)?,
        }))
    }

    fn space(&self) -> Result<Space, Error> {
        let txn = self.db.begin_write().map_err(err)?;
        let stats = txn.stats().map_err(err)?;
        let inline_blobs =
            ReadableTableMetadata::len(&txn.open_table(BLOBS_TABLE).map_err(err)?).map_err(err)?;
        txn.abort().map_err(err)?;
        let page = stats.page_size() as u64;
        Ok(Space {
            inline_blobs,
            allocated_bytes: stats.allocated_pages() * page,
            stored_bytes: stats.stored_bytes(),
            metadata_bytes: stats.metadata_bytes(),
            fragmented_bytes: stats.fragmented_bytes(),
        })
    }

    fn savepoint(&self) -> Result<u64, Error> {
        let txn = self.db.begin_write().map_err(err)?;
        let id = txn.persistent_savepoint().map_err(err)?;
        txn.commit().map_err(err)?;
        Ok(id)
    }

    fn has_savepoint(&self, id: u64) -> Result<bool, Error> {
        let txn = self.db.begin_write().map_err(err)?;
        let found = txn
            .list_persistent_savepoints()
            .map_err(err)?
            .any(|saved| saved == id);
        txn.abort().map_err(err)?;
        Ok(found)
    }

    fn restore(&self, id: u64) -> Result<(), Error> {
        let mut txn = self.db.begin_write().map_err(err)?;
        let savepoint = txn.get_persistent_savepoint(id).map_err(err)?;
        txn.restore_savepoint(&savepoint).map_err(err)?;
        drop(savepoint);
        txn.delete_persistent_savepoint(id).map_err(err)?;
        txn.commit().map_err(err)
    }

    fn release(&self, id: u64) -> Result<(), Error> {
        let txn = self.db.begin_write().map_err(err)?;
        txn.delete_persistent_savepoint(id).map_err(err)?;
        txn.commit().map_err(err)
    }
}

/// The reads of one view, over a read transaction or a write one.
macro_rules! reads {
    ($type:ty) => {
        impl $type {
            fn blob(&self, hash: &Hash) -> Result<Option<Vec<u8>>, Error> {
                let table = self.txn.open_table(BLOBS_TABLE).map_err(err)?;
                let entry = table.get(hash).map_err(err)?;
                Ok(entry.map(|guard| guard.value()))
            }

            fn contains_blob(&self, hash: &Hash) -> Result<bool, Error> {
                let table = self.txn.open_table(BLOBS_TABLE).map_err(err)?;
                // The guard is dropped without copying the blob.
                Ok(table.get(hash).map_err(err)?.is_some())
            }

            fn blobs(&self) -> Result<Vec<Hash>, Error> {
                let table = self.txn.open_table(BLOBS_TABLE).map_err(err)?;
                let mut hashes = Vec::new();
                for item in table.iter().map_err(err)? {
                    let (key, _value) = item.map_err(err)?;
                    hashes.push(key.value());
                }
                Ok(hashes)
            }

            fn history_document(&self, repository: &str) -> Result<Option<Vec<u8>>, Error> {
                let table = self.txn.open_table(HISTORIES_TABLE).map_err(err)?;
                let entry = table.get(repository).map_err(err)?;
                Ok(entry.map(|guard| guard.value()))
            }

            fn history_ids(&self) -> Result<Vec<String>, Error> {
                let table = self.txn.open_table(HISTORIES_TABLE).map_err(err)?;
                let mut ids = Vec::new();
                for item in table.iter().map_err(err)? {
                    let (key, _value) = item.map_err(err)?;
                    ids.push(key.value().to_string());
                }
                Ok(ids)
            }

            fn records(&self, repository: &str) -> Result<Vec<Vec<u8>>, Error> {
                let table = self.txn.open_table(TRANSITIONS_TABLE).map_err(err)?;
                let prefix = record_prefix(repository);
                let mut records = Vec::new();
                for item in table.range(prefix.as_str()..).map_err(err)? {
                    let (key, value) = item.map_err(err)?;
                    if !key.value().starts_with(prefix.as_str()) {
                        break;
                    }
                    records.push(value.value());
                }
                Ok(records)
            }

            fn record_files(
                &self,
                repository: &str,
                seq: u64,
                tid: &str,
                visit: &mut dyn FnMut(&[u8]) -> Result<(), Error>,
            ) -> Result<(), Error> {
                let table = self.txn.open_table(RECORD_FILES_TABLE).map_err(err)?;
                let prefix = format!("{}\u{0}", record_key(repository, seq, tid));
                for item in table.range(prefix.as_str()..).map_err(err)? {
                    let (key, value) = item.map_err(err)?;
                    if !key.value().starts_with(prefix.as_str()) {
                        break;
                    }
                    visit(&value.value())?;
                }
                Ok(())
            }

            fn record_file(
                &self,
                repository: &str,
                seq: u64,
                tid: &str,
                index: u64,
            ) -> Result<Option<Vec<u8>>, Error> {
                let table = self.txn.open_table(RECORD_FILES_TABLE).map_err(err)?;
                let key = record_file_key(repository, seq, tid, index);
                Ok(table
                    .get(key.as_str())
                    .map_err(err)?
                    .map(|guard| guard.value()))
            }

            fn has_record(&self, repository: &str, tid: &str) -> Result<bool, Error> {
                let table = self.txn.open_table(TRANSITIONS_TABLE).map_err(err)?;
                let prefix = record_prefix(repository);
                for item in table.range(prefix.as_str()..).map_err(err)? {
                    let (key, _value) = item.map_err(err)?;
                    let key = key.value();
                    if !key.starts_with(prefix.as_str()) {
                        break;
                    }
                    if key.rsplit('\u{0}').next() == Some(tid) {
                        return Ok(true);
                    }
                }
                Ok(false)
            }

            fn fetch_entry(&self, upstream: &str, url: &str) -> Result<Option<Vec<u8>>, Error> {
                let table = self.txn.open_table(FETCH_TABLE).map_err(err)?;
                let entry = table.get(fetch_key(upstream, url).as_str()).map_err(err)?;
                Ok(entry.map(|guard| guard.value()))
            }

            fn fetch_entries(
                &self,
                upstream: &str,
                visit: &mut crate::store::FetchVisit<'_>,
            ) -> Result<(), Error> {
                let table = self.txn.open_table(FETCH_TABLE).map_err(err)?;
                let prefix = fetch_key(upstream, "");
                for item in table.range(prefix.as_str()..).map_err(err)? {
                    let (key, value) = item.map_err(err)?;
                    let Some(url) = key.value().strip_prefix(prefix.as_str()) else {
                        break;
                    };
                    visit(url, &value.value())?;
                }
                Ok(())
            }
        }

        impl Snapshot for $type {
            fn blob(&self, hash: &Hash) -> Result<Option<Vec<u8>>, Error> {
                self.blob(hash)
            }

            fn contains_blob(&self, hash: &Hash) -> Result<bool, Error> {
                self.contains_blob(hash)
            }

            fn blobs(&self) -> Result<Vec<Hash>, Error> {
                self.blobs()
            }

            fn history_document(&self, repository: &str) -> Result<Option<Vec<u8>>, Error> {
                self.history_document(repository)
            }

            fn history_ids(&self) -> Result<Vec<String>, Error> {
                self.history_ids()
            }

            fn records(&self, repository: &str) -> Result<Vec<Vec<u8>>, Error> {
                self.records(repository)
            }

            fn has_record(&self, repository: &str, tid: &str) -> Result<bool, Error> {
                self.has_record(repository, tid)
            }

            fn record_files(
                &self,
                repository: &str,
                seq: u64,
                tid: &str,
                visit: &mut dyn FnMut(&[u8]) -> Result<(), Error>,
            ) -> Result<(), Error> {
                self.record_files(repository, seq, tid, visit)
            }

            fn record_file(
                &self,
                repository: &str,
                seq: u64,
                tid: &str,
                index: u64,
            ) -> Result<Option<Vec<u8>>, Error> {
                self.record_file(repository, seq, tid, index)
            }

            fn fetch_entry(&self, upstream: &str, url: &str) -> Result<Option<Vec<u8>>, Error> {
                self.fetch_entry(upstream, url)
            }

            fn fetch_entries(
                &self,
                upstream: &str,
                visit: &mut crate::store::FetchVisit<'_>,
            ) -> Result<(), Error> {
                self.fetch_entries(upstream, visit)
            }
        }
    };
}

/// A read snapshot: one read transaction.
struct Readers {
    txn: redb::ReadTransaction,
}

/// A batch: one write transaction, which also reads what it stages.
struct Writers {
    txn: redb::WriteTransaction,
}

reads!(Readers);
reads!(Writers);

impl Batch for Writers {
    fn insert_blob(&mut self, hash: &Hash, bytes: &[u8]) -> Result<(), Error> {
        let mut table = self.txn.open_table(BLOBS_TABLE).map_err(err)?;
        table.insert(hash, bytes.to_vec()).map_err(err)?;
        Ok(())
    }

    fn remove_blob(&mut self, hash: &Hash) -> Result<(), Error> {
        let mut table = self.txn.open_table(BLOBS_TABLE).map_err(err)?;
        table.remove(hash).map_err(err)?;
        Ok(())
    }

    fn put_history_document(&mut self, repository: &str, text: &[u8]) -> Result<(), Error> {
        let mut table = self.txn.open_table(HISTORIES_TABLE).map_err(err)?;
        table.insert(repository, text.to_vec()).map_err(err)?;
        Ok(())
    }

    fn put_record(
        &mut self,
        repository: &str,
        seq: u64,
        tid: &str,
        text: &[u8],
    ) -> Result<(), Error> {
        let key = record_key(repository, seq, tid);
        let mut table = self.txn.open_table(TRANSITIONS_TABLE).map_err(err)?;
        table.insert(key.as_str(), text.to_vec()).map_err(err)?;
        Ok(())
    }

    fn put_fetch_entry(&mut self, upstream: &str, url: &str, value: &[u8]) -> Result<(), Error> {
        let mut table = self.txn.open_table(FETCH_TABLE).map_err(err)?;
        table
            .insert(fetch_key(upstream, url).as_str(), value.to_vec())
            .map_err(err)?;
        Ok(())
    }

    fn staged_fetch_entry(&mut self, upstream: &str, url: &str) -> Result<Option<Vec<u8>>, Error> {
        self.fetch_entry(upstream, url)
    }

    fn delete_records(&mut self, repository: &str) -> Result<(), Error> {
        let prefix = record_prefix(repository);
        remove_prefix(&self.txn, TRANSITIONS_TABLE, &prefix)?;
        remove_prefix(&self.txn, RECORD_FILES_TABLE, &prefix)
    }

    fn delete_record(&mut self, repository: &str, seq: u64, tid: &str) -> Result<(), Error> {
        let key = record_key(repository, seq, tid);
        self.txn
            .open_table(TRANSITIONS_TABLE)
            .map_err(err)?
            .remove(key.as_str())
            .map_err(err)?;
        remove_prefix(&self.txn, RECORD_FILES_TABLE, &format!("{key}\u{0}"))
    }

    fn put_record_file(
        &mut self,
        repository: &str,
        seq: u64,
        tid: &str,
        index: u64,
        text: &[u8],
    ) -> Result<(), Error> {
        let key = record_file_key(repository, seq, tid, index);
        let mut table = self.txn.open_table(RECORD_FILES_TABLE).map_err(err)?;
        table.insert(key.as_str(), text.to_vec()).map_err(err)?;
        Ok(())
    }

    fn staged_records(&mut self, repository: &str) -> Result<Vec<Vec<u8>>, Error> {
        Writers::records(self, repository)
    }

    fn history_document(&mut self, repository: &str) -> Result<Option<Vec<u8>>, Error> {
        Writers::history_document(self, repository)
    }

    fn prepare(&mut self) -> Result<(), Error> {
        create_tables(&self.txn)
    }

    fn format(&mut self) -> Result<Option<u64>, Error> {
        let table = self.txn.open_table(META_TABLE).map_err(err)?;
        Ok(table
            .get(FORMAT_KEY)
            .map_err(err)?
            .map(|value| value.value()))
    }

    fn set_format(&mut self, format: Option<u64>) -> Result<(), Error> {
        let mut table = self.txn.open_table(META_TABLE).map_err(err)?;
        match format {
            Some(format) => {
                table.insert(FORMAT_KEY, format).map_err(err)?;
            }
            None => {
                table.remove(FORMAT_KEY).map_err(err)?;
            }
        }
        Ok(())
    }

    fn commit(self: Box<Self>) -> Result<(), Error> {
        self.txn.commit().map_err(err)
    }
}

/// Wrap a `redb` error as the store's backend error.
fn err<E>(e: E) -> Error
where
    E: Into<redb::Error>,
{
    let e: redb::Error = e.into();
    Error::Backend(Box::new(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_is_a_fixed_width_key() {
        use redb::Value;
        // 32-byte keys instead of 64-byte hex strings (S6).
        assert_eq!(<Hash as Value>::fixed_width(), Some(32));
    }
}
