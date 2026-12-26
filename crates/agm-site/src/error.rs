//! The site library's errors (R67): the variant says what failed, the
//! message says how; only the binary prints them.

use std::fmt;

/// Why a site operation failed.
#[derive(Debug)]
pub enum Error {
    /// The site's store: opening it, a state, verify or GC.
    Store(agm_import::Error),
    /// A repository the store has no state for.
    NoState(String),
    /// A repository the store already has a state for.
    Subscribed(String),
    /// The trust store, the signer groups, the policy or the trust chain.
    Trust(String),
    /// A volume: reading it, its digest, signing it, copying, joining or
    /// imaging it.
    Volume(String),
    /// An import that could not run.
    Import(String),
    /// The static tree or its web server configuration.
    StaticTree(String),
    /// The bootstrap directory or a self-update.
    Bootstrap(String),
    /// The site's setup: `agm init`, its CA and certificates, `agm serve`.
    Setup(String),
    /// An access log read for the wishlist.
    Log(String),
    /// A landing directory.
    Landing(String),
    /// What leaves the site in feedback mode: a scan or a report.
    Report(String),
    /// A backup or a copy that failed, one line per problem.
    Problems(Vec<String>),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => error.fmt(f),
            Self::NoState(repository) => write!(f, "the store has no state for {repository:?}"),
            Self::Subscribed(repository) => {
                write!(f, "the store already has a state for {repository:?}")
            }
            Self::Trust(message)
            | Self::Volume(message)
            | Self::Import(message)
            | Self::StaticTree(message)
            | Self::Bootstrap(message)
            | Self::Setup(message)
            | Self::Log(message)
            | Self::Landing(message)
            | Self::Report(message) => f.write_str(message),
            Self::Problems(lines) => f.write_str(&lines.join("\n")),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            _ => None,
        }
    }
}

impl From<agm_import::Error> for Error {
    fn from(error: agm_import::Error) -> Self {
        Self::Store(error)
    }
}

/// The message of an error, where a module still builds its messages as
/// text and the boundary wraps them in their variant.
impl From<Error> for String {
    fn from(error: Error) -> Self {
        error.to_string()
    }
}
