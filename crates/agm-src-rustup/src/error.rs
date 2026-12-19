use std::fmt;

/// An error in rustup metadata, a selection input, or a snapshot path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The text is not the expected TOML document.
    Toml(String),
    /// A field has an invalid value or an inconsistent set of fields.
    Field {
        /// The field's path in the input.
        field: String,
        /// What is wrong with it.
        what: String,
    },
    /// A SHA-256 sidecar is not exactly one supported lowercase-hex line.
    InvalidSha256,
    /// A toolchain name is not an approved explicit, dated, or tracking form.
    InvalidToolchain(String),
    /// A channel is not `stable`, `beta`, or `nightly`.
    InvalidChannel(String),
    /// A target triple cannot safely be used in a snapshot path.
    InvalidTarget(String),
    /// A release version is invalid or does not belong to its channel.
    InvalidVersion(String),
    /// One line of `manifests.txt` is malformed.
    InvalidManifestList {
        /// The 1-based input line number.
        line: usize,
        /// What is wrong with the line.
        what: String,
    },
    /// Fewer exact dated channel entries exist than `latest-n` requested.
    NotEnoughManifests {
        /// The requested tracking channel.
        channel: String,
        /// The requested number of releases.
        requested: usize,
        /// The number of distinct matching entries available.
        available: usize,
    },
    /// A URL cannot be represented safely in a snapshot tree.
    NotAnHttpsUrl(String),
    /// A manifest's date differs from the dated path that supplied it.
    MismatchedManifestDate {
        /// The date in the selected path.
        expected: String,
        /// The date inside the manifest.
        actual: String,
    },
    /// Two different files or integrity values claim one snapshot path.
    ConflictingPlanFile(String),
    /// The verified alias set does not exactly match the required aliases.
    ManifestAliasSet {
        /// Required manifest paths without a verified alias entry.
        missing: Vec<String>,
        /// Supplied manifest paths not required by this selection.
        unexpected: Vec<String>,
    },
    /// Two aliases of one byte-identical release have different hashes.
    ManifestHashMismatch {
        /// The channel, date, and version identifying the release.
        release: String,
        /// The alias whose verified hash differs from its release's others.
        path: String,
    },
    /// A resolved release selection is empty where at least one is required.
    EmptySelection,
}

impl Error {
    pub(crate) fn field(field: impl Into<String>, what: impl Into<String>) -> Self {
        Self::Field {
            field: field.into(),
            what: what.into(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Toml(error) => f.write_str(error),
            Self::Field { field, what } => write!(f, "{field:?}: {what}"),
            Self::InvalidSha256 => f.write_str("invalid SHA-256 sidecar"),
            Self::InvalidToolchain(toolchain) => write!(f, "invalid toolchain {toolchain:?}"),
            Self::InvalidChannel(channel) => write!(f, "invalid channel {channel:?}"),
            Self::InvalidTarget(target) => write!(f, "invalid target {target:?}"),
            Self::InvalidVersion(version) => write!(f, "invalid release version {version:?}"),
            Self::InvalidManifestList { line, what } => {
                write!(f, "manifests.txt line {line}: {what}")
            }
            Self::NotEnoughManifests {
                channel,
                requested,
                available,
            } => write!(
                f,
                "latest-{requested} for {channel:?} has only {available} exact dated manifests"
            ),
            Self::NotAnHttpsUrl(url) => {
                write!(f, "URL has no safe snapshot path: {url:?}")
            }
            Self::MismatchedManifestDate { expected, actual } => write!(
                f,
                "manifest date {actual:?} does not match selected date {expected:?}"
            ),
            Self::ConflictingPlanFile(path) => {
                write!(f, "conflicting snapshot files for path {path:?}")
            }
            Self::ManifestAliasSet {
                missing,
                unexpected,
            } => write!(
                f,
                "manifest alias set mismatch; missing={missing:?}, unexpected={unexpected:?}"
            ),
            Self::ManifestHashMismatch { release, path } => write!(
                f,
                "manifest aliases for {release:?} have different verified hashes at {path:?}"
            ),
            Self::EmptySelection => f.write_str("the resolved release selection is empty"),
        }
    }
}

impl std::error::Error for Error {}

impl From<agm_core::url::UrlError> for Error {
    fn from(error: agm_core::url::UrlError) -> Self {
        Self::NotAnHttpsUrl(error.url)
    }
}
