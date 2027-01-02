//! Errors of the online side.
//!
//! The variants say what failed, with what a caller may act on beside the
//! message: the URL and HTTP status of a fetch, the path of a file, the
//! repository a plan refused, the bytes a sync lacks room for. The `agm`
//! binary prints them; nothing below it turns an error into text.

use std::fmt;
use std::io;
use std::sync::Arc;

/// An error from the online side.
///
/// It clones, so a sync can keep the outcome of a URL or a suite it asks
/// once and report it to every view that needs it: an I/O or store error
/// is shared, not copied.
#[derive(Debug, Clone)]
pub enum Error {
    /// The configuration is not valid: `agm.toml`, or a file it names (a
    /// lockfile, a keyring), or a command-line value read the same way.
    Config(String),
    /// A file or directory of the online directory cannot be read or
    /// written.
    Io {
        /// What was being done, with the path: `reading <path>`.
        what: String,
        /// The error.
        source: Arc<io::Error>,
    },
    /// The online store failed.
    Store(Arc<agm_core::store::Error>),
    /// A file of the online directory is not valid: a fetch index, a
    /// selection, a release list, the retired list, a history, the trust
    /// statements. Only a damaged or hand-edited directory gets this.
    State {
        /// The file, or what it holds.
        file: String,
        /// What is wrong with it.
        message: String,
    },
    /// Fetching a URL failed.
    Fetch(FetchFailure),
    /// What an upstream serves is not valid: a signature that does not
    /// verify, an index that does not parse, a file that is not what its
    /// index says.
    Upstream {
        /// The URL, or the upstream's id when no one URL is at fault.
        at: String,
        /// What is wrong with it.
        message: String,
    },
    /// A view's selection cannot be made from what its upstream serves: a
    /// pin nothing satisfies, a closure that is not complete. The view
    /// keeps its previous selection.
    Selection {
        /// The view.
        view: String,
        /// Why.
        message: String,
    },
    /// A repository cannot be planned from what the last sync left: it
    /// needs `agm sync` first, or its data does not make a snapshot.
    Plan {
        /// The repository.
        repository: String,
        /// Why.
        message: String,
    },
    /// The data a sync would fetch does not fit on the store's disk.
    NoSpace {
        /// The bytes the sync would fetch.
        needed: u64,
        /// The bytes free.
        free: u64,
    },
    /// An export cannot be made: nothing to carry, or a volume cannot be
    /// planned, written, read back or recorded.
    Export(String),
    /// A trust statement cannot be added or signed (protocol §9.3).
    Statement(String),
    /// A sign host refuses a candidate (protocol §9.5): what differs from
    /// its own rebuild, or breaks a rule.
    Refused(String),
}

/// Why fetching one URL failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchFailure {
    /// The URL.
    pub url: String,
    /// The HTTP status of a response that was not a success, if there was
    /// one: a `404` is a missing file, not a broken transfer.
    pub status: Option<u16>,
    /// What happened.
    pub message: String,
}

impl Error {
    /// An [`Error::Io`] for `what`, such as `reading <path>`.
    pub(crate) fn io(what: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            what: what.into(),
            source: Arc::new(source),
        }
    }

    /// An [`Error::State`] for `file`.
    pub(crate) fn state(file: impl Into<String>, message: impl fmt::Display) -> Self {
        Self::State {
            file: file.into(),
            message: message.to_string(),
        }
    }

    /// An [`Error::Upstream`] at `at`.
    pub(crate) fn upstream(at: impl Into<String>, message: impl fmt::Display) -> Self {
        Self::Upstream {
            at: at.into(),
            message: message.to_string(),
        }
    }

    /// An [`Error::Plan`] of `repository`.
    pub(crate) fn plan(repository: impl Into<String>, message: impl fmt::Display) -> Self {
        Self::Plan {
            repository: repository.into(),
            message: message.to_string(),
        }
    }

    /// An [`Error::Selection`] of `view`.
    pub(crate) fn selection(view: impl Into<String>, message: impl fmt::Display) -> Self {
        Self::Selection {
            view: view.into(),
            message: message.to_string(),
        }
    }

    /// Whether this is an upstream/view failure that a sync may report and
    /// contain, rather than a local configuration, store, or state failure
    /// that must reach the operator.
    pub(crate) fn is_view(&self) -> bool {
        matches!(
            self,
            Self::Fetch(_) | Self::Upstream { .. } | Self::Selection { .. }
        )
    }

    /// Whether this is a failure of this machine: a file, the store, or the
    /// state in them. No view is at fault, so a sync stops with it and
    /// never reports it as an upstream's (R82).
    pub(crate) fn is_local(&self) -> bool {
        matches!(self, Self::Io { .. } | Self::Store(_) | Self::State { .. })
    }

    /// The HTTP status of a fetch that got one; `None` for anything else.
    #[must_use]
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Fetch(failure) => failure.status,
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(message) | Self::Export(message) | Self::Statement(message) => {
                f.write_str(message)
            }
            Self::Refused(message) => write!(f, "candidate refused: {message}"),
            Self::Io { what, source } => write!(f, "{what}: {source}"),
            Self::Store(error) => write!(f, "{error}"),
            Self::State { file, message } => write!(f, "{file}: {message}"),
            Self::Fetch(failure) => write!(f, "{failure}"),
            Self::Upstream { at, message } => write!(f, "{at}: {message}"),
            Self::Plan {
                repository,
                message,
            } => write!(f, "{repository}: {message}"),
            Self::Selection { view, message } => write!(f, "{view}: {message}"),
            Self::NoSpace { needed, free } => write!(
                f,
                "the data phase needs {needed} bytes and the store has {free} free; nothing \
                 was downloaded past the metadata: free space or narrow the views"
            ),
        }
    }
}

impl fmt::Display for FetchFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source.as_ref()),
            Self::Store(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl std::error::Error for FetchFailure {}

impl From<agm_core::store::Error> for Error {
    fn from(error: agm_core::store::Error) -> Self {
        Self::Store(Arc::new(error))
    }
}

impl From<agm_src_http::FetchIndexError> for Error {
    fn from(error: agm_src_http::FetchIndexError) -> Self {
        Self::state("the fetch index", error)
    }
}

impl From<FetchFailure> for Error {
    fn from(failure: FetchFailure) -> Self {
        Self::Fetch(failure)
    }
}
