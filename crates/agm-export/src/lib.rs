//! Export: channel releases, seeds and volume files (DESIGN 11.3).
//!
//! One volume is one directory on a transfer medium: `volume.json`, the
//! `meta/` archives of structural blobs and the `payload/` archives of
//! payload files (protocol §5.2). This crate builds that directory from a
//! [`VolumePlan`] and a [`BlobSource`] with [`write_volume`], and re-reads
//! it afterwards with [`read_back`] (protocol §5.8).
//!
//! What a transition carries follows protocol §5.1: everything its `keep`
//! roots reach, minus what every allowed base root already reaches.
//! [`carried_files`] computes the payload files for a plan, and
//! [`write_volume`] applies the same subtraction to the structural blobs
//! it walks. The plan carries the transitions and the reference time. Nothing here reads a clock, so the same plan and the
//! same blobs always give the same volume (DESIGN §3.3).

use std::collections::BTreeSet;
use std::path::PathBuf;

use agm_archive::options::{ArchiveFormat, Layout};

mod carried;
mod error;
pub mod media;
pub mod parts;
mod readback;
mod source;
mod split;
mod write;

#[cfg(test)]
mod tests;

pub use carried::{
    account, carried_files, carried_files_beside, declared_structural, leaves, present_in_bases,
    reachable, structure,
};
pub use error::Error;
pub use readback::{ReadBack, read_back};
pub use source::{BlobRead, BlobSource, Opened};
pub use split::plan_volumes;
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
    /// The blobs the source declares structural (protocol §2).
    ///
    /// Roots and tree nodes are structural wherever they are reached; a
    /// leaf is structural only when it is listed here, because everything
    /// else reachable from `keep` is a payload file that at least one base
    /// may already supply (protocol §5.3). A listed blob that no kept root
    /// reaches is refused, since nothing would authenticate it.
    pub structural: BTreeSet<agm_core::store::Hash>,
    /// The trust statements every volume carries, as `volume.json`'s
    /// `trust` array (protocol §9.3).
    pub trust: Vec<agm_core::trust::StatementDoc>,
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
    /// Whether the files travel inside transport archives or as plain files
    /// at their logical paths (protocol §5.2).
    pub layout: Layout,
    /// With [`Layout::Archives`], a payload file of this many bytes or more
    /// travels beside the archives as a plain file at its logical path, so
    /// a scanner sees it whole under its own name (protocol §5.5); 0 keeps
    /// every file in the archives.
    pub loose_above: u64,
    /// A plain payload file of this many bytes or more is cut into parts
    /// of `part_size` bytes (protocol §5.8); 0 never cuts.
    pub part_from: u64,
    /// The size of every part but the last.
    pub part_size: u64,
    /// The medium the volume is checked for before it is written
    /// (protocol §5.8); see [`media::Media::apply`].
    pub media: Option<media::Media>,
}

impl Default for WriteOptions {
    /// ZIP archives, about 1 GiB each, no volume limit; a payload file of
    /// an archive's size or more travels beside them (protocol §5.2,
    /// §5.5).
    fn default() -> Self {
        Self {
            archive: ArchiveFormat::Zip,
            max_archive_bytes: 1_073_741_824,
            max_volume_bytes: 0,
            layout: Layout::Archives,
            loose_above: 1_073_741_824,
            part_from: 0,
            part_size: 0,
            media: None,
        }
    }
}
