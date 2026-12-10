//! Where the blobs of a volume come from.

use agm_core::store::{Hash, Store};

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

    /// Every hash the source holds, sorted.
    ///
    /// Reading the whole list lets a caller check a plan before a volume is
    /// written; [`crate::write_volume`] asks only for the blobs it writes.
    ///
    /// # Errors
    /// Returns an error if the source cannot be read.
    fn blobs(&self) -> Result<Vec<Hash>, Error>;
}

impl BlobSource for Store {
    fn blob(&self, hash: &Hash) -> Result<Option<Vec<u8>>, Error> {
        self.get(hash).map_err(Error::Store)
    }

    fn blobs(&self) -> Result<Vec<Hash>, Error> {
        self.list().map_err(Error::Store)
    }
}
