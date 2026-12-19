//! Errors of the import core.
//!
//! The variants name the protocol outcomes the caller needs to distinguish:
//! a transition that waits for another base, a result the repository
//! history cannot record, and the failures of the main store and of the
//! CJSON documents.

use std::fmt;

use agm_core::cjson::Error as CjsonError;
use agm_core::store::Error as StoreError;
use agm_core::store::Hash;

/// An error from the import core.
#[derive(Debug)]
pub enum Error {
    /// The transition does not apply from the repository's current state,
    /// or the repository is not subscribed (protocol §6.3).
    ///
    /// The list holds the roots of the transition's allowed bases, with a
    /// `null` base (protocol §5.3) left out, sorted and unique. An empty
    /// list means the transition only allows a start from nothing, which
    /// does not match a repository that already has a state.
    WaitingForBase(Vec<Hash>),
    /// The repository history cannot record the transition's result: the
    /// sequence is already taken by a different root, or a snapshot would
    /// be skipped, which would corrupt the linear history (protocol
    /// §3.1, §4.0). A result that is merely not above the current
    /// sequence is ignored by `apply` instead.
    SeqMismatch {
        /// The sequence number of the transition's result.
        seq: u64,
        /// The root the transition produces.
        root: Hash,
    },
    /// The transition is not valid: `keep` does not hold the result root,
    /// or a file does not have the shape of its kind (protocol §5.3).
    InvalidTransition(String),
    /// The repository history cannot record the transition's result: for
    /// example its snapshot time is not RFC 3339 UTC.
    History(String),
    /// The transition's result is a view of the same upstream as a
    /// subscribed repository's, and they would serve the same suites, or
    /// the same upstream in full (decision 38, protocol §6.3): a site takes
    /// one view of a suite.
    ViewOverlap {
        /// The repository of the transition.
        repository: String,
        /// The subscribed repository it overlaps.
        other: String,
        /// Their kind, as the root names it.
        kind: String,
        /// The suites both would serve; empty for their whole index.
        suites: Vec<String>,
    },
    /// The blob is not in the staging area.
    NotStaged(Hash),
    /// A git bundle did not arrive intact, and the objects of `repo` are not
    /// complete without it: the transition stays staged, and the site at
    /// its state (protocol §6.3 step 1).
    BundleMissing {
        /// The git repo, `<host>/<path>`.
        repo: String,
        /// The bundles' logical paths in their volume.
        paths: Vec<String>,
    },
    /// The bare repository at this path lacks a commit that every allowed
    /// base of the transition has: it was damaged (protocol §6.3 step 1).
    MissingPrerequisites(String),
    /// `git` failed, or a git snapshot cannot be read.
    Git(String),
    /// The root is not one of the repository's kept roots, so it cannot be
    /// made live (protocol §7.2).
    NotKept {
        /// The root that was requested.
        root: Hash,
    },
    /// The repository has no state document and the operation needs one.
    UnknownRepository(String),
    /// The repository id is not a valid configuration key (protocol §1),
    /// so it cannot name a state document safely.
    InvalidRepository(String),
    /// A state document is corrupt or semantically invalid.
    State {
        /// The repository the document belongs to.
        repository: String,
        /// What is wrong with it.
        message: String,
    },
    /// A staged volume manifest no longer parses: staging was altered.
    StagedVolume {
        /// The file name below `staging/volumes/`.
        name: String,
        /// What is wrong with it.
        message: String,
    },
    /// The overlay of a root cannot be built (protocol §7.3): a blob of
    /// its tree is missing or does not parse.
    Overlay {
        /// The snapshot root the overlay is for.
        root: Hash,
        /// What went wrong.
        message: String,
    },
    /// A blob, history or store error from `agm-core`.
    Store(StoreError),
    /// A CJSON error while reading or writing a state document.
    Cjson(CjsonError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::WaitingForBase(bases) => write!(
                f,
                "the transition does not apply from the current state; bases: {}",
                list(bases)
            ),
            Error::SeqMismatch { seq, root } => {
                write!(f, "sequence {seq} already has a different root: {root}")
            }
            Error::InvalidTransition(what) => write!(f, "invalid transition: {what}"),
            Error::History(what) => write!(f, "history error: {what}"),
            Error::ViewOverlap {
                repository,
                other,
                kind,
                suites,
            } => {
                let what = if suites.is_empty() {
                    format!("the same {kind} index")
                } else {
                    suites.join(" ")
                };
                write!(
                    f,
                    "view-overlap: {repository} and {other} would both serve {what}; a site \
                     takes one view of those paths: unsubscribe one of them"
                )
            }
            Error::NotStaged(hash) => write!(f, "the blob {hash} is not staged"),
            Error::BundleMissing { repo, paths } => write!(
                f,
                "payload-missing: the git bundle of {repo} did not arrive intact ({}); import \
                 an intact copy of the volume, or a later release or a seed",
                paths.join(", ")
            ),
            Error::MissingPrerequisites(path) => write!(
                f,
                "missing-prerequisites: {path} lacks commits that the site's state says it \
                 has; run `agm verify`"
            ),
            Error::Git(message) => write!(f, "git-error: {message}"),
            Error::NotKept { root } => write!(f, "the root {root} is not kept"),
            Error::UnknownRepository(repository) => {
                write!(f, "the repository {repository:?} has no state")
            }
            Error::InvalidRepository(repository) => {
                write!(f, "invalid repository id {repository:?}")
            }
            Error::State {
                repository,
                message,
            } => {
                write!(f, "the state of {repository:?}: {message}")
            }
            Error::StagedVolume { name, message } => {
                write!(f, "the staged volume {name}: {message}")
            }
            Error::Overlay { root, message } => {
                write!(f, "the overlay of {root}: {message}")
            }
            Error::Store(error) => write!(f, "store error: {error}"),
            Error::Cjson(error) => write!(f, "CJSON error: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Store(error) => Some(error),
            Error::Cjson(error) => Some(error),
            Error::WaitingForBase(_)
            | Error::ViewOverlap { .. }
            | Error::SeqMismatch { .. }
            | Error::InvalidTransition(_)
            | Error::History(_)
            | Error::NotStaged(_)
            | Error::NotKept { .. }
            | Error::BundleMissing { .. }
            | Error::MissingPrerequisites(_)
            | Error::Git(_)
            | Error::UnknownRepository(_)
            | Error::InvalidRepository(_)
            | Error::State { .. }
            | Error::StagedVolume { .. }
            | Error::Overlay { .. } => None,
        }
    }
}

impl From<StoreError> for Error {
    fn from(error: StoreError) -> Self {
        Error::Store(error)
    }
}

impl From<CjsonError> for Error {
    fn from(error: CjsonError) -> Self {
        Error::Cjson(error)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Error::Store(StoreError::Io(error))
    }
}

/// The hashes as a lower-case, comma-separated list.
fn list(hashes: &[Hash]) -> String {
    hashes
        .iter()
        .map(agm_core::store::Hash::to_hex)
        .collect::<Vec<String>>()
        .join(", ")
}
