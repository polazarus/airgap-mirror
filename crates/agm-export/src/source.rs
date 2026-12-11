//! Where the blobs of a volume come from.

use std::io::{Cursor, Read, Seek};

use agm_core::store::{Hash, Store, StoreReader};

use crate::error::Error;

/// The blobs a volume is built from.
///
/// The exporter asks for blobs by hash only: a payload file and a
/// structural blob come from the same place, so a map filled by a test is
/// as good a source as the online store.
pub trait BlobSource {
    /// The bytes of `hash`, or `None` if the source does not hold it.
    ///
    /// # Errors
    /// Returns an error if the source cannot be read.
    fn blob(&self, hash: &Hash) -> Result<Option<Vec<u8>>, Error>;

    /// A reader over `hash` and its size, or `None` if the source does not
    /// hold it.
    ///
    /// Payload files are read this way, so a multi-GB file is never held
    /// whole. The default reads the blob into memory, which suits a source
    /// that holds its blobs in memory already.
    ///
    /// # Errors
    /// Returns an error if the source cannot be read.
    fn open(&self, hash: &Hash) -> Result<Option<Opened<'_>>, Error> {
        Ok(self.blob(hash)?.map(|bytes| {
            let len = bytes.len() as u64;
            (Box::new(Cursor::new(bytes)) as Box<dyn BlobRead>, len)
        }))
    }

    /// Every hash the source holds, sorted.
    ///
    /// Reading the whole list lets a caller check a plan before a volume is
    /// written; [`crate::write_volume`] asks only for the blobs it writes.
    ///
    /// # Errors
    /// Returns an error if the source cannot be read.
    fn blobs(&self) -> Result<Vec<Hash>, Error>;
}

/// An opened blob: a reader over its bytes and its size.
pub type Opened<'a> = (Box<dyn BlobRead + 'a>, u64);

/// A blob being read: the archive writer reads an entry twice when it has
/// to measure its compression (protocol §5.4), so it must seek.
pub trait BlobRead: Read + Seek {}

impl<T: Read + Seek> BlobRead for T {}

impl BlobSource for Store {
    fn blob(&self, hash: &Hash) -> Result<Option<Vec<u8>>, Error> {
        self.get(hash).map_err(Error::Store)
    }

    fn open(&self, hash: &Hash) -> Result<Option<Opened<'_>>, Error> {
        Ok(self.open_blob(hash).map_err(Error::Store)?.map(|reader| {
            let len = reader.len();
            (Box::new(reader) as Box<dyn BlobRead>, len)
        }))
    }

    fn blobs(&self) -> Result<Vec<Hash>, Error> {
        self.list().map_err(Error::Store)
    }
}

impl BlobSource for StoreReader<'_> {
    fn blob(&self, hash: &Hash) -> Result<Option<Vec<u8>>, Error> {
        self.get(hash).map_err(Error::Store)
    }

    fn open(&self, hash: &Hash) -> Result<Option<Opened<'_>>, Error> {
        Ok(self.open_blob(hash).map_err(Error::Store)?.map(|reader| {
            let len = reader.len();
            (Box::new(reader) as Box<dyn BlobRead>, len)
        }))
    }

    fn blobs(&self) -> Result<Vec<Hash>, Error> {
        self.list().map_err(Error::Store)
    }
}
