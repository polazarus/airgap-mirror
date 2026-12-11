//! Errors of the export core.
//!
//! The variants name what the caller has to act on: a blob the source does
//! not hold, a plan that cannot make a valid volume, and the failures of
//! the roots and trees the structural side is derived from.

use std::fmt;
use std::io;

use agm_core::store::Hash;
use agm_core::{root, store, tree, volume};

/// An error from the export core.
#[derive(Debug)]
pub enum Error {
    /// The blob source does not hold a blob the volume needs.
    MissingBlob(Hash),
    /// The volume would break a rule of its medium (protocol §5.8).
    Media {
        /// The medium.
        media: crate::media::Media,
        /// The rule and what breaks it.
        reason: String,
    },
    /// A payload file of the plan has no logical path (protocol §5.2).
    ///
    /// The name of a payload file comes from its served path, which only
    /// the caller knows, so the plan has to set the path.
    UnnamedFile(Hash),
    /// Two files of the plan want the same logical path but are not the
    /// same blob, so one of them would be silently lost (protocol §5.2).
    DuplicatePath(String),
    /// A payload file's logical path does not start with
    /// `files/<hh>/<h12>` for its own `sha256`, so the importer could not
    /// match it by the name the manifest gives (protocol §5.2).
    PathMismatch {
        /// The path the plan lists.
        path: String,
        /// The hash the plan lists for it.
        sha256: Hash,
    },
    /// The plan declares a blob structural that no kept root reaches, so
    /// nothing would authenticate it (protocol §2, §5.2).
    ExtraBlob(Hash),
    /// The bytes the source returned do not hash to the file's `sha256`,
    /// so writing them would make the manifest lie about the volume.
    HashMismatch {
        /// The hash the plan lists.
        expected: Hash,
        /// The hash of the bytes the source returned.
        actual: Hash,
    },
    /// The plan's numbering is impossible: `volumes` must be at least 1
    /// and `volume` between 1 and `volumes` (protocol §5.1).
    BadVolumeNumber {
        /// The volume number of the plan.
        volume: u32,
        /// How many volumes the plan says the bundle has.
        volumes: u32,
    },
    /// The volume would hold more than `max_volume_bytes` (protocol §5.3).
    ///
    /// Volumes are not split here: the plan decides what one volume
    /// carries, because a transition has to stay whole where it can.
    VolumeTooBig {
        /// The bytes the volume would hold.
        bytes: u64,
        /// The limit from the write options.
        limit: u64,
    },
    /// A root blob is not UTF-8 text, though a snapshot root is CJSON
    /// (protocol §3.1).
    RootNotUtf8(Hash),
    /// A root blob does not parse as a snapshot root (protocol §3.1).
    Root {
        /// The root that failed.
        hash: Hash,
        /// What is wrong with it.
        source: root::Error,
    },
    /// A tree node does not decode (protocol §3.2).
    Tree {
        /// The node that failed.
        hash: Hash,
        /// What is wrong with it.
        source: tree::Error,
    },
    /// The blob store failed.
    Store(store::Error),
    /// `volume.json` is invalid (protocol §5.3).
    Volume(volume::Error),
    /// The source holds a payload blob of another size than the plan
    /// lists, so the manifest would be wrong (protocol §5.3).
    SizeMismatch {
        /// The blob.
        hash: Hash,
        /// The size the plan lists.
        listed: u64,
        /// The size the source holds.
        actual: u64,
    },
    /// A transition's structural blobs alone are bigger than one volume,
    /// so no split can carry it (protocol §5.3).
    StructuralTooBig {
        /// The transition's repository.
        repository: String,
        /// The bytes of its structural blobs.
        bytes: u64,
        /// The volume size.
        limit: u64,
    },
    /// A transition cannot be split into carries (protocol §5.3).
    Carry(agm_core::carry::Error),
    /// A file or directory operation failed.
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::MissingBlob(hash) => write!(f, "the source does not hold blob {hash}"),
            Error::Media { media, reason } => write!(f, "not fit for {media}: {reason}"),
            Error::UnnamedFile(hash) => write!(f, "file {hash} has no logical path"),
            Error::DuplicatePath(path) => {
                write!(f, "two files want the logical path {path}")
            }
            Error::PathMismatch { path, sha256 } => {
                write!(f, "path {path} does not belong to {sha256}")
            }
            Error::ExtraBlob(hash) => {
                write!(
                    f,
                    "declared structural blob {hash} is not reachable from keep"
                )
            }
            Error::HashMismatch { expected, actual } => {
                write!(f, "the bytes of {expected} hash to {actual}")
            }
            Error::BadVolumeNumber { volume, volumes } => {
                write!(f, "volume {volume} of {volumes} is impossible")
            }
            Error::VolumeTooBig { bytes, limit } => {
                write!(
                    f,
                    "the volume would hold {bytes} bytes, over the limit of {limit}"
                )
            }
            Error::RootNotUtf8(hash) => write!(f, "root {hash} is not UTF-8 text"),
            Error::Root { hash, source } => write!(f, "invalid root {hash}: {source}"),
            Error::Tree { hash, source } => write!(f, "invalid tree node {hash}: {source}"),
            Error::Store(e) => write!(f, "store error: {e}"),
            Error::Volume(e) => write!(f, "invalid volume document: {e}"),
            Error::SizeMismatch {
                hash,
                listed,
                actual,
            } => write!(
                f,
                "blob {hash} is listed with {listed} bytes but holds {actual}"
            ),
            Error::StructuralTooBig {
                repository,
                bytes,
                limit,
            } => write!(
                f,
                "{repository}: its structural data alone is {bytes} bytes, over the volume size of {limit}"
            ),
            Error::Carry(e) => write!(f, "splitting into carry transitions: {e}"),
            Error::Io(e) => write!(f, "I/O error: {e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Root { source, .. } => Some(source),
            Error::Tree { source, .. } => Some(source),
            Error::Store(e) => Some(e),
            Error::Volume(e) => Some(e),
            Error::Carry(e) => Some(e),
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}
