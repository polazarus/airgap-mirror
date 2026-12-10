//! Export: channel releases, seeds and volume files (DESIGN 11.3).
//!
//! One volume is one directory on a transfer medium: `volume.json`, the
//! `meta/` archives of structural blobs and the `payload/` archives of
//! payload files (protocol §5.2). This crate builds that directory from a
//! [`VolumePlan`] and a [`BlobSource`] with [`write_volume`], and re-reads
//! it afterwards with [`read_back`] (protocol §5.8).
//!
//! What one volume carries is decided by the caller: the plan names the
//! transitions, their payload files and their logical paths, and it carries
//! the reference time. Nothing here reads a clock, so the same plan and the
//! same blobs always give the same volume (DESIGN §3.3).

use std::path::PathBuf;

use agm_archive::options::ArchiveFormat;

mod error;
mod readback;
mod source;
mod write;

#[cfg(test)]
mod tests;

pub use error::Error;
pub use readback::{ReadBack, read_back};
pub use source::BlobSource;
pub use write::write_volume;

/// What goes into one volume, already decided by the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumePlan {
    /// The bundle id shared by all volumes of one export (protocol §5.1).
    pub bundle: String,
    /// This volume's number, starting at 1.
    pub volume: u32,
    /// How many volumes the bundle has.
    pub volumes: u32,
    /// The reference time of the run that built the plan (protocol §1).
    pub created: String,
    /// The transitions this volume carries, each with its payload files and
    /// their logical paths (protocol §5.3).
    pub transitions: Vec<agm_core::volume::Transition>,
}

/// A volume that was written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltVolume {
    /// The volume directory, `dir/agm-<bundle>-v<k>/` (protocol §5.2).
    pub path: PathBuf,
    /// Its manifest, as written to `volume.json`.
    pub manifest: agm_core::volume::Volume,
}

/// How a volume is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteOptions {
    /// The archive format of both the structural and the payload archives
    /// (protocol §5.5).
    pub archive: ArchiveFormat,
    /// The uncompressed bytes of one archive before the next one starts;
    /// 0 means no limit (protocol §5.5).
    pub max_archive_bytes: u64,
    /// The bytes one volume may hold, structural and payload together;
    /// 0 means no limit (protocol §5.3).
    pub max_volume_bytes: u64,
}

impl Default for WriteOptions {
    /// ZIP, about 1 GiB per archive, no volume limit (protocol §5.5).
    fn default() -> Self {
        Self {
            archive: ArchiveFormat::Zip,
            max_archive_bytes: 1_073_741_824,
            max_volume_bytes: 0,
        }
    }
}
