//! The tier-1 report document (protocol §4.3).
//!
//! A report leaves the air gap on outbound media, preferably write-once, as
//! the only file of the medium (`modes.md` mode 2). It is a CJSON document,
//! so it is parsed strictly: unknown fields, wrong types and out-of-range
//! values are errors, and every list is bounded the way protocol §4.3
//! bounds it.
//!
//! A report carries the formats the offline `agm` can read, so the export
//! uses only them; the repositories it is about as `#seq` and root id; the
//! volumes imported since the previous report with their outcome and error
//! codes; the verified volumes waiting in staging and the repositories whose
//! new root could not go live; the holes the offline side wants handled by
//! blob hash; the URLs users asked for; and what the offline scanner
//! collected.
//!
//! [`Report::to_cjson`] writes the fields in the order of protocol §4.3 and
//! [`Report::from_cjson`] accepts nothing else.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::cjson;
use crate::root::{is_repository_id, is_rfc3339_utc};
use crate::store::Hash;
use crate::volume::{Base, array, check_fields, integer, is_bundle_id, string};

/// The format tag of a report document (protocol §4.3).
pub const FORMAT: &str = "report/1";

/// The longest wishlist, in entries (protocol §4.3).
pub const MAX_WISHLIST: usize = 10_000;

/// The longest wishlist URL, in characters (protocol §4.3).
pub const MAX_WISH_URL: usize = 2_048;

/// The longest repair, in hashes in total (protocol §4.3).
pub const MAX_REPAIR_HASHES: usize = 10_000;

/// The longest import, in errors (protocol §4.3).
pub const MAX_IMPORT_ERRORS: usize = 32;

/// The error codes of protocol §6.5.
pub const ERROR_CODES: [&str; 21] = [
    "bad-signature",
    "untrusted-signer",
    "policy-not-met",
    "policy-loosening-unconfirmed",
    "signature-too-old",
    "trust-statement-invalid",
    "unsupported-format",
    "parse-error",
    "structural-missing",
    "file-hash-mismatch",
    "seq-mismatch",
    "payload-missing",
    "payload-modified",
    "missing-prerequisites",
    "git-error",
    "incomplete-snapshot",
    "totals-mismatch",
    "waiting-for-base",
    "repository-held",
    "not-subscribed",
    "view-overlap",
];

/// Whether `text` is one of the error codes of protocol §6.5.
#[must_use]
pub fn is_error_code(text: &str) -> bool {
    ERROR_CODES.contains(&text)
}

/// Whether `text` looks like a Cargo crate name: 1–64 characters of
/// ASCII alphanumerics, `-` and `_` (protocol §4.3).
#[must_use]
pub fn is_cargo_name(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Whether `text` looks like a `PyPI` project name: 1–128 characters of
/// ASCII alphanumerics, `.`, `-` and `_` (protocol §4.3).
#[must_use]
pub fn is_pypi_name(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 128
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

/// Whether `text` is a version as the scan records it: 1–64 printable
/// ASCII characters without spaces (protocol §4.3).
#[must_use]
pub fn is_version_text(text: &str) -> bool {
    !text.is_empty() && text.len() <= 64 && text.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

/// The longest scan, in entries in total (protocol §4.3).
pub const MAX_SCAN_ENTRIES: usize = 50_000;

const REPORT_FIELDS: [&str; 11] = [
    "agm",
    "created",
    "agm_version",
    "formats",
    "repositories",
    "imports",
    "pending",
    "held",
    "repair",
    "wishlist",
    "scan",
];
const FORMATS_FIELDS: [&str; 4] = ["volume", "archive", "tree", "snapshot"];
const IMPORT_FIELDS: [&str; 4] = ["bundle", "volume", "result", "errors"];
const PENDING_FIELDS: [&str; 3] = ["bundle", "volume", "reason"];
const HELD_FIELDS: [&str; 2] = ["repository", "reason"];
const REPAIR_FIELDS: [&str; 2] = ["alternatives", "retry"];
const WISH_FIELDS: [&str; 2] = ["url", "hits"];
const SCAN_FIELDS: [&str; 5] = ["cargo", "cargo-git", "pypi", "rust-toolchain", "python"];

/// A report error.
#[derive(Debug)]
pub enum Error {
    /// The document is not valid CJSON.
    Cjson(cjson::Error),
    /// The top level is not an object.
    NotAnObject,
    /// A part read through serde does not parse, with its message.
    Parse(String),
    /// A field is missing, unknown or of the wrong type.
    Field {
        /// The field's path, e.g. `wishlist[0].url`.
        path: String,
        /// What is wrong with it.
        what: &'static str,
    },
    /// A value is outside the range the protocol allows.
    Value {
        /// The field's path.
        path: String,
        /// The offending value.
        value: String,
    },
    /// A list is longer than the protocol allows.
    TooMany {
        /// The list's path.
        path: String,
        /// The protocol's maximum.
        limit: usize,
    },
}

/// The error type of [`Report`]; also called `ReportError`.
pub type ReportError = Error;

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Cjson(error) => write!(f, "invalid CJSON: {error}"),
            Error::NotAnObject => write!(f, "a report must be a JSON object"),
            Error::Parse(message) => write!(f, "{message}"),
            Error::Field { path, what } => write!(f, "field {path:?}: {what}"),
            Error::Value { path, value } => write!(f, "field {path:?} has invalid value {value:?}"),
            Error::TooMany { path, limit } => write!(
                f,
                "field {path:?} has more than the {limit} entries the protocol allows"
            ),
        }
    }
}

impl std::error::Error for Error {}

impl From<cjson::Error> for Error {
    fn from(error: cjson::Error) -> Self {
        Error::Cjson(error)
    }
}

impl From<crate::volume::Error> for Error {
    fn from(error: crate::volume::Error) -> Self {
        match error {
            crate::volume::Error::Cjson(error) => Error::Cjson(error),
            crate::volume::Error::NotAnObject => Error::NotAnObject,
            crate::volume::Error::Parse(message) => Error::Parse(message),
            crate::volume::Error::Field { path, what } => Error::Field { path, what },
            crate::volume::Error::Value { path, value } => Error::Value { path, value },
        }
    }
}

/// A field error, as the report reports it.
fn field(path: &str, what: &'static str) -> Error {
    Error::Field {
        path: path.to_string(),
        what,
    }
}

/// A value error, as the report reports it.
fn invalid(path: &str, value: impl std::fmt::Display) -> Error {
    Error::Value {
        path: path.to_string(),
        value: value.to_string(),
    }
}

/// A list that is longer than the protocol allows.
fn too_many(path: &str, limit: usize) -> Error {
    Error::TooMany {
        path: path.to_string(),
        limit,
    }
}

/// The result of importing one volume (protocol §4.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportResult {
    /// The volume was applied.
    Applied,
    /// The volume is verified and waiting in staging.
    Pending,
    /// The volume was rejected.
    Rejected,
}

impl ImportResult {
    /// The name used in the document.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Pending => "pending",
            Self::Rejected => "rejected",
        }
    }

    /// Parse a result word.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "applied" => Some(Self::Applied),
            "pending" => Some(Self::Pending),
            "rejected" => Some(Self::Rejected),
            _ => None,
        }
    }
}

/// One archive format the offline `agm` can read (protocol §4.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveName {
    /// A ZIP transport archive.
    Zip,
    /// A TAR transport archive.
    Tar,
}

impl ArchiveName {
    /// The name used in the document.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::Tar => "tar",
        }
    }

    /// Parse an archive name.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "zip" => Some(Self::Zip),
            "tar" => Some(Self::Tar),
            _ => None,
        }
    }
}

/// The formats the offline `agm` can read (protocol §4.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Formats {
    /// The volume formats, e.g. `[1]`.
    pub volume: Vec<u16>,
    /// The archive formats, e.g. `["zip", "tar"]`.
    pub archive: Vec<ArchiveName>,
    /// The tree formats, e.g. `[1]`.
    pub tree: Vec<u16>,
    /// The snapshot formats, e.g. `[1]`.
    pub snapshot: Vec<u16>,
}

/// One imported volume (protocol §4.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Import {
    /// The bundle the volume belongs to.
    pub bundle: String,
    /// The volume's number, starting at 1.
    pub volume: u32,
    /// What happened to it.
    pub result: ImportResult,
    /// Error codes from protocol §6.5, at most [`MAX_IMPORT_ERRORS`].
    pub errors: Vec<String>,
}

/// A verified volume waiting in staging (protocol §4.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    /// The bundle the volume belongs to.
    pub bundle: String,
    /// The volume's number, starting at 1.
    pub volume: u32,
    /// Why it is waiting.
    pub reason: String,
}

/// A repository whose new root could not go live (protocol §4.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    /// The repository id.
    pub repository: String,
    /// Why it is held.
    pub reason: String,
}

/// The holes the offline side wants handled (protocol §4.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repair {
    /// Blobs to find alternatives for.
    pub alternatives: Vec<Hash>,
    /// Blobs to ship again.
    pub retry: Vec<Hash>,
}

/// A URL the offline side wants (protocol §4.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wish {
    /// The wished-for URL: `https`, on a mirrored host, printable ASCII,
    /// at most [`MAX_WISH_URL`] characters, with no `?` or `#`.
    pub url: String,
    /// How many times it was requested.
    pub hits: u64,
}

/// What `agm status --scan` collected (protocol §4.3).
///
/// The entries stay in the protocol's arrays: `[name, version]` pairs for
/// `cargo`, `cargo-git` and `pypi`, and plain version strings for
/// `rust-toolchain` and `python`. Only the total number of entries is
/// checked here; the name and version syntax is the scanner's business
/// (protocol §11.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scan {
    /// Cargo dependencies: `[name, version]` pairs.
    pub cargo: Vec<[String; 2]>,
    /// Git dependencies: `[url, commit]` pairs.
    pub cargo_git: Vec<[String; 2]>,
    /// `PyPI` projects: `[name, version]` pairs.
    pub pypi: Vec<[String; 2]>,
    /// rust-toolchain versions.
    pub rust_toolchain: Vec<String>,
    /// Python versions.
    pub python: Vec<String>,
}

/// A report document (protocol §4.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    /// When the offline run happened, RFC 3339 UTC (informative).
    pub created: String,
    /// The offline `agm` version.
    pub agm_version: String,
    /// The formats the offline `agm` can read.
    pub formats: Formats,
    /// The repositories this report is about, by repository id.
    pub repositories: BTreeMap<String, Base>,
    /// The volumes imported since the previous report.
    pub imports: Vec<Import>,
    /// The verified volumes waiting in staging.
    pub pending: Vec<Pending>,
    /// The repositories whose new root could not go live.
    pub held: Vec<Held>,
    /// The holes the offline side wants handled.
    pub repair: Repair,
    /// The URLs the offline side wants.
    pub wishlist: Vec<Wish>,
    /// What the scanner collected.
    pub scan: Scan,
}

impl Formats {
    /// The formats as a JSON value.
    fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert(
            "volume".to_string(),
            Value::Array(
                self.volume
                    .iter()
                    .map(|version| Value::from(*version))
                    .collect(),
            ),
        );
        object.insert(
            "archive".to_string(),
            Value::Array(
                self.archive
                    .iter()
                    .map(|name| Value::String(name.as_str().to_string()))
                    .collect(),
            ),
        );
        object.insert(
            "tree".to_string(),
            Value::Array(
                self.tree
                    .iter()
                    .map(|version| Value::from(*version))
                    .collect(),
            ),
        );
        object.insert(
            "snapshot".to_string(),
            Value::Array(
                self.snapshot
                    .iter()
                    .map(|version| Value::from(*version))
                    .collect(),
            ),
        );
        Value::Object(object)
    }

    /// Parse the formats from a JSON value.
    ///
    /// # Errors
    /// Returns an error for a missing or unknown field, a wrong type, or an
    /// archive name other than `zip` or `tar`.
    fn from_value(object: &Map<String, Value>, path: &str) -> Result<Self, Error> {
        check_fields(object, &FORMATS_FIELDS, path)?;
        Ok(Self {
            volume: unsigned_list(object, "volume", path)?,
            archive: archive_list(object, path)?,
            tree: unsigned_list(object, "tree", path)?,
            snapshot: unsigned_list(object, "snapshot", path)?,
        })
    }
}

impl Import {
    /// The import as a JSON value.
    fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("bundle".to_string(), Value::String(self.bundle.clone()));
        object.insert("volume".to_string(), Value::from(self.volume));
        object.insert(
            "result".to_string(),
            Value::String(self.result.as_str().to_string()),
        );
        object.insert(
            "errors".to_string(),
            Value::Array(self.errors.iter().cloned().map(Value::String).collect()),
        );
        Value::Object(object)
    }

    /// Parse an import from a JSON value.
    ///
    /// # Errors
    /// Returns an error for a missing or unknown field, a wrong type, an
    /// invalid bundle id, or an unknown result word.
    fn from_value(value: &Value, path: &str) -> Result<Self, Error> {
        let Value::Object(object) = value else {
            return Err(field(path, "expected an object"));
        };
        check_fields(object, &IMPORT_FIELDS, path)?;
        let bundle = string(object, "bundle", path)?;
        if !is_bundle_id(&bundle) {
            return Err(invalid(&format!("{path}.bundle"), bundle));
        }
        let volume_number = integer(object, "volume", path)?;
        let volume = u32::try_from(volume_number)
            .map_err(|_| invalid(&format!("{path}.volume"), volume_number))?;
        let result_text = string(object, "result", path)?;
        let result = ImportResult::parse(&result_text)
            .ok_or_else(|| invalid(&format!("{path}.result"), result_text))?;
        let errors = array(object, "errors", path)?
            .iter()
            .enumerate()
            .map(|(i, value)| {
                let code = string_at(value, &format!("{path}.errors[{i}]"))?;
                if !is_error_code(&code) {
                    return Err(invalid(&format!("{path}.errors[{i}]"), code));
                }
                Ok(code)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            bundle,
            volume,
            result,
            errors,
        })
    }
}

impl Pending {
    /// The pending volume as a JSON value.
    fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("bundle".to_string(), Value::String(self.bundle.clone()));
        object.insert("volume".to_string(), Value::from(self.volume));
        object.insert("reason".to_string(), Value::String(self.reason.clone()));
        Value::Object(object)
    }

    /// Parse a pending volume from a JSON value.
    ///
    /// # Errors
    /// Returns an error for a missing or unknown field, a wrong type, or an
    /// invalid bundle id.
    fn from_value(value: &Value, path: &str) -> Result<Self, Error> {
        let Value::Object(object) = value else {
            return Err(field(path, "expected an object"));
        };
        check_fields(object, &PENDING_FIELDS, path)?;
        let bundle = string(object, "bundle", path)?;
        if !is_bundle_id(&bundle) {
            return Err(invalid(&format!("{path}.bundle"), bundle));
        }
        let volume_number = integer(object, "volume", path)?;
        let volume = u32::try_from(volume_number)
            .map_err(|_| invalid(&format!("{path}.volume"), volume_number))?;
        let reason = string(object, "reason", path)?;
        Ok(Self {
            bundle,
            volume,
            reason,
        })
    }
}

impl Held {
    /// The held repository as a JSON value.
    fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert(
            "repository".to_string(),
            Value::String(self.repository.clone()),
        );
        object.insert("reason".to_string(), Value::String(self.reason.clone()));
        Value::Object(object)
    }

    /// Parse a held repository from a JSON value.
    ///
    /// # Errors
    /// Returns an error for a missing or unknown field, a wrong type, or an
    /// invalid repository id.
    fn from_value(value: &Value, path: &str) -> Result<Self, Error> {
        let Value::Object(object) = value else {
            return Err(field(path, "expected an object"));
        };
        check_fields(object, &HELD_FIELDS, path)?;
        let repository = string(object, "repository", path)?;
        if !is_repository_id(&repository) {
            return Err(invalid(&format!("{path}.repository"), repository));
        }
        let reason = string(object, "reason", path)?;
        Ok(Self { repository, reason })
    }
}

impl Repair {
    /// The repair as a JSON value.
    fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert(
            "alternatives".to_string(),
            Value::Array(
                self.alternatives
                    .iter()
                    .map(Hash::to_hex)
                    .map(Value::String)
                    .collect(),
            ),
        );
        object.insert(
            "retry".to_string(),
            Value::Array(
                self.retry
                    .iter()
                    .map(Hash::to_hex)
                    .map(Value::String)
                    .collect(),
            ),
        );
        Value::Object(object)
    }

    /// Parse the repair from a JSON value.
    ///
    /// # Errors
    /// Returns an error for a missing or unknown field, a wrong type, or a
    /// hash that is not 64 lowercase hex characters.
    fn from_value(object: &Map<String, Value>, path: &str) -> Result<Self, Error> {
        check_fields(object, &REPAIR_FIELDS, path)?;
        Ok(Self {
            alternatives: hashes(object, "alternatives", path)?,
            retry: hashes(object, "retry", path)?,
        })
    }
}

impl Wish {
    /// The wish as a JSON value.
    fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("url".to_string(), Value::String(self.url.clone()));
        object.insert("hits".to_string(), Value::from(self.hits));
        Value::Object(object)
    }

    /// Parse a wish from a JSON value.
    ///
    /// # Errors
    /// Returns an error for a missing or unknown field or a wrong type.
    /// The URL itself is checked by [`Report::validate`].
    fn from_value(value: &Value, path: &str) -> Result<Self, Error> {
        let Value::Object(object) = value else {
            return Err(field(path, "expected an object"));
        };
        check_fields(object, &WISH_FIELDS, path)?;
        let url = string(object, "url", path)?;
        let hits = integer(object, "hits", path)?;
        Ok(Self { url, hits })
    }
}

impl Scan {
    /// The scan as a JSON value.
    fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("cargo".to_string(), pairs_value(&self.cargo));
        object.insert("cargo-git".to_string(), pairs_value(&self.cargo_git));
        object.insert("pypi".to_string(), pairs_value(&self.pypi));
        object.insert(
            "rust-toolchain".to_string(),
            strings_value(&self.rust_toolchain),
        );
        object.insert("python".to_string(), strings_value(&self.python));
        Value::Object(object)
    }

    /// Parse the scan from a JSON value.
    ///
    /// # Errors
    /// Returns an error for a missing or unknown field, or an entry that is
    /// not a string or a two-element string array.
    fn from_value(object: &Map<String, Value>, path: &str) -> Result<Self, Error> {
        check_fields(object, &SCAN_FIELDS, path)?;
        Ok(Self {
            cargo: pairs_list(object, "cargo", path)?,
            cargo_git: pairs_list(object, "cargo-git", path)?,
            pypi: pairs_list(object, "pypi", path)?,
            rust_toolchain: strings_list(object, "rust-toolchain", path)?,
            python: strings_list(object, "python", path)?,
        })
    }
}

impl Report {
    /// Serialise the report as CJSON (protocol §4.3).
    ///
    /// # Errors
    /// Returns an error if a list is longer than the protocol allows, a
    /// wish URL is not plain `https`, or CJSON cannot encode the value.
    pub fn to_cjson(&self) -> Result<String, Error> {
        self.validate()?;
        let mut object = Map::new();
        object.insert("agm".to_string(), Value::String(FORMAT.to_string()));
        object.insert("created".to_string(), Value::String(self.created.clone()));
        object.insert(
            "agm_version".to_string(),
            Value::String(self.agm_version.clone()),
        );
        object.insert("formats".to_string(), self.formats.to_value());
        object.insert(
            "repositories".to_string(),
            repositories_value(&self.repositories),
        );
        object.insert(
            "imports".to_string(),
            Value::Array(self.imports.iter().map(Import::to_value).collect()),
        );
        object.insert(
            "pending".to_string(),
            Value::Array(self.pending.iter().map(Pending::to_value).collect()),
        );
        object.insert(
            "held".to_string(),
            Value::Array(self.held.iter().map(Held::to_value).collect()),
        );
        object.insert("repair".to_string(), self.repair.to_value());
        object.insert(
            "wishlist".to_string(),
            Value::Array(self.wishlist.iter().map(Wish::to_value).collect()),
        );
        object.insert("scan".to_string(), self.scan.to_value());
        Ok(cjson::to_cjson(&Value::Object(object))?)
    }

    /// Parse a report strictly (protocol §1 and §4.3).
    ///
    /// # Errors
    /// Returns an error for unknown or missing fields, wrong types, an
    /// unknown format tag, an invalid `created`, a wish list or scan that
    /// is too long, a wish URL that is not plain `https`, a repair that is
    /// too long, an invalid bundle or repository id, and CJSON violations.
    pub fn from_cjson(text: &str) -> Result<Self, Error> {
        let value = cjson::from_cjson(text)?;
        let report = Self::from_value(&value)?;
        report.validate()?;
        Ok(report)
    }

    /// Parse the report from a JSON value.
    ///
    /// # Errors
    /// Returns an error for unknown or missing fields, wrong types, an
    /// unknown format tag, or an invalid `created`.
    fn from_value(value: &Value) -> Result<Self, Error> {
        let Value::Object(object) = value else {
            return Err(Error::NotAnObject);
        };
        check_fields(object, &REPORT_FIELDS, "")?;
        let format = string(object, "agm", "")?;
        if format != FORMAT {
            return Err(invalid("agm", format));
        }
        let created = string(object, "created", "")?;
        if !is_rfc3339_utc(&created) {
            return Err(invalid("created", created));
        }
        let agm_version = string(object, "agm_version", "")?;
        let formats = Formats::from_value(object_at(object, "formats", "")?, "formats")?;
        let repositories =
            repositories_from(object_at(object, "repositories", "")?, "repositories")?;
        let imports = array(object, "imports", "")?
            .iter()
            .enumerate()
            .map(|(i, value)| Import::from_value(value, &format!("imports[{i}]")))
            .collect::<Result<Vec<_>, _>>()?;
        let pending = array(object, "pending", "")?
            .iter()
            .enumerate()
            .map(|(i, value)| Pending::from_value(value, &format!("pending[{i}]")))
            .collect::<Result<Vec<_>, _>>()?;
        let held = array(object, "held", "")?
            .iter()
            .enumerate()
            .map(|(i, value)| Held::from_value(value, &format!("held[{i}]")))
            .collect::<Result<Vec<_>, _>>()?;
        let repair = Repair::from_value(object_at(object, "repair", "")?, "repair")?;
        let wishlist = array(object, "wishlist", "")?
            .iter()
            .enumerate()
            .map(|(i, value)| Wish::from_value(value, &format!("wishlist[{i}]")))
            .collect::<Result<Vec<_>, _>>()?;
        let scan = Scan::from_value(object_at(object, "scan", "")?, "scan")?;
        Ok(Self {
            created,
            agm_version,
            formats,
            repositories,
            imports,
            pending,
            held,
            repair,
            wishlist,
            scan,
        })
    }

    /// Validate the report against protocol §4.3.
    ///
    /// # Errors
    /// Returns an error for an invalid `created`, a wish list or repair or
    /// scan that is too long, a wish URL that is not plain `https` (the
    /// offline side is the only producer and records only mirrored hosts),
    /// an import with too many errors or an invalid bundle id, a pending
    /// volume with an invalid bundle id, or a held repository with an
    /// invalid id.
    pub fn validate(&self) -> Result<(), Error> {
        if !is_rfc3339_utc(&self.created) {
            return Err(invalid("created", &self.created));
        }
        if self.wishlist.len() > MAX_WISHLIST {
            return Err(too_many("wishlist", MAX_WISHLIST));
        }
        for (i, wish) in self.wishlist.iter().enumerate() {
            if !is_wish_url(&wish.url) {
                return Err(invalid(&format!("wishlist[{i}].url"), &wish.url));
            }
        }
        let hashes = self.repair.alternatives.len() + self.repair.retry.len();
        if hashes > MAX_REPAIR_HASHES {
            return Err(too_many("repair", MAX_REPAIR_HASHES));
        }
        let entries = self.scan.cargo.len()
            + self.scan.cargo_git.len()
            + self.scan.pypi.len()
            + self.scan.rust_toolchain.len()
            + self.scan.python.len();
        if entries > MAX_SCAN_ENTRIES {
            return Err(too_many("scan", MAX_SCAN_ENTRIES));
        }
        self.scan.validate()?;
        for (i, import) in self.imports.iter().enumerate() {
            let path = format!("imports[{i}]");
            if import.errors.len() > MAX_IMPORT_ERRORS {
                return Err(too_many(&format!("{path}.errors"), MAX_IMPORT_ERRORS));
            }
            for (j, code) in import.errors.iter().enumerate() {
                if !is_error_code(code) {
                    return Err(invalid(&format!("{path}.errors[{j}]"), code));
                }
            }
            if !is_bundle_id(&import.bundle) {
                return Err(invalid(&format!("{path}.bundle"), &import.bundle));
            }
            if import.volume == 0 {
                return Err(invalid(&format!("{path}.volume"), 0));
            }
        }
        for (i, pending) in self.pending.iter().enumerate() {
            let path = format!("pending[{i}]");
            if !is_bundle_id(&pending.bundle) {
                return Err(invalid(&format!("{path}.bundle"), &pending.bundle));
            }
            if pending.volume == 0 {
                return Err(invalid(&format!("{path}.volume"), 0));
            }
        }
        for (i, held) in self.held.iter().enumerate() {
            if !is_repository_id(&held.repository) {
                return Err(invalid(&format!("held[{i}].repository"), &held.repository));
            }
        }
        Ok(())
    }
}

/// The repositories as a JSON object, sorted by repository id.
fn repositories_value(repositories: &BTreeMap<String, Base>) -> Value {
    let mut object = Map::new();
    for (repository, base) in repositories {
        object.insert(repository.clone(), base.to_value());
    }
    Value::Object(object)
}

/// The repositories from a JSON object.
fn repositories_from(
    object: &Map<String, Value>,
    path: &str,
) -> Result<BTreeMap<String, Base>, Error> {
    let mut repositories = BTreeMap::new();
    for (repository, base) in object {
        if !is_repository_id(repository) {
            return Err(invalid(&format!("{path}.{repository}"), repository));
        }
        repositories.insert(
            repository.clone(),
            Base::from_value(base, &format!("{path}.{repository}"))?,
        );
    }
    Ok(repositories)
}

/// The object at `path.name`, or an error.
fn object_at<'a>(
    object: &'a Map<String, Value>,
    name: &str,
    path: &str,
) -> Result<&'a Map<String, Value>, Error> {
    let full = if path.is_empty() {
        name.to_string()
    } else {
        format!("{path}.{name}")
    };
    match object.get(name) {
        Some(Value::Object(object)) => Ok(object),
        Some(_) => Err(field(&full, "expected an object")),
        None => Err(field(&full, "missing")),
    }
}

/// The string at `item`, or an error.
fn string_at(item: &Value, path: &str) -> Result<String, Error> {
    match item {
        Value::String(text) => Ok(text.clone()),
        _ => Err(field(path, "expected a string")),
    }
}

/// The two strings of the array at `item`, or an error.
fn pair_at(item: &Value, path: &str) -> Result<[String; 2], Error> {
    let Value::Array(items) = item else {
        return Err(field(path, "expected a two-element array"));
    };
    let [first, second] = items.as_slice() else {
        return Err(field(path, "expected exactly two elements"));
    };
    Ok([
        string_at(first, &format!("{path}[0]"))?,
        string_at(second, &format!("{path}[1]"))?,
    ])
}

/// The hash list at `path.name`, or an error.
fn hashes(object: &Map<String, Value>, name: &str, path: &str) -> Result<Vec<Hash>, Error> {
    let items = array(object, name, path)?;
    let mut values = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let text = item
            .as_str()
            .ok_or_else(|| field(&format!("{path}.{name}[{i}]"), "expected a string"))?;
        let hash =
            Hash::from_hex(text).map_err(|_| invalid(&format!("{path}.{name}[{i}]"), text))?;
        values.push(hash);
    }
    Ok(values)
}

/// The string list at `path.name`, or an error.
fn strings_list(object: &Map<String, Value>, name: &str, path: &str) -> Result<Vec<String>, Error> {
    let items = array(object, name, path)?;
    items
        .iter()
        .enumerate()
        .map(|(i, item)| string_at(item, &format!("{path}.{name}[{i}]")))
        .collect()
}

impl Scan {
    /// Validate the entries' syntax (protocol §4.3) and the total count.
    ///
    /// # Errors
    /// Returns an error for an entry that does not match its ecosystem's
    /// syntax, or for more than [`MAX_SCAN_ENTRIES`] entries in total.
    pub fn validate(&self) -> Result<(), Error> {
        let total = self.cargo.len()
            + self.cargo_git.len()
            + self.pypi.len()
            + self.rust_toolchain.len()
            + self.python.len();
        if total > MAX_SCAN_ENTRIES {
            return Err(too_many("scan", MAX_SCAN_ENTRIES));
        }
        for (i, [name, version]) in self.cargo.iter().enumerate() {
            if !is_cargo_name(name) {
                return Err(invalid(&format!("scan.cargo[{i}][0]"), name));
            }
            if !is_version_text(version) {
                return Err(invalid(&format!("scan.cargo[{i}][1]"), version));
            }
        }
        for (i, [url, commit]) in self.cargo_git.iter().enumerate() {
            if !is_wish_url(url) {
                return Err(invalid(&format!("scan.cargo-git[{i}][0]"), url));
            }
            if !crate::volume::is_object_id(commit) {
                return Err(invalid(&format!("scan.cargo-git[{i}][1]"), commit));
            }
        }
        for (i, [name, version]) in self.pypi.iter().enumerate() {
            if !is_pypi_name(name) {
                return Err(invalid(&format!("scan.pypi[{i}][0]"), name));
            }
            if !is_version_text(version) {
                return Err(invalid(&format!("scan.pypi[{i}][1]"), version));
            }
        }
        for (i, version) in self.rust_toolchain.iter().enumerate() {
            if !is_version_text(version) {
                return Err(invalid(&format!("scan.rust-toolchain[{i}]"), version));
            }
        }
        for (i, version) in self.python.iter().enumerate() {
            if !is_version_text(version) {
                return Err(invalid(&format!("scan.python[{i}]"), version));
            }
        }
        Ok(())
    }
}

/// The two-element string arrays at `path.name`, or an error.
fn pairs_list(
    object: &Map<String, Value>,
    name: &str,
    path: &str,
) -> Result<Vec<[String; 2]>, Error> {
    let items = array(object, name, path)?;
    items
        .iter()
        .enumerate()
        .map(|(i, item)| pair_at(item, &format!("{path}.{name}[{i}]")))
        .collect()
}

/// The unsigned integer list at `path.name`, or an error.
fn unsigned_list(object: &Map<String, Value>, name: &str, path: &str) -> Result<Vec<u16>, Error> {
    let items = array(object, name, path)?;
    let mut values = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let number = item
            .as_u64()
            .ok_or_else(|| field(&format!("{path}.{name}[{i}]"), "expected an integer"))?;
        values.push(
            u16::try_from(number)
                .map_err(|_| field(&format!("{path}.{name}[{i}]"), "too large"))?,
        );
    }
    Ok(values)
}

/// The archive names at `path.archive`, or an error.
fn archive_list(object: &Map<String, Value>, path: &str) -> Result<Vec<ArchiveName>, Error> {
    let items = array(object, "archive", path)?;
    let mut names = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let text = item
            .as_str()
            .ok_or_else(|| field(&format!("{path}.archive[{i}]"), "expected a string"))?;
        names.push(
            ArchiveName::parse(text)
                .ok_or_else(|| invalid(&format!("{path}.archive[{i}]"), text))?,
        );
    }
    Ok(names)
}

/// The string list as a JSON value.
fn strings_value(values: &[String]) -> Value {
    Value::Array(values.iter().cloned().map(Value::String).collect())
}

/// The two-element string arrays as a JSON value.
fn pairs_value(pairs: &[[String; 2]]) -> Value {
    Value::Array(
        pairs
            .iter()
            .map(|pair| Value::Array(pair.iter().cloned().map(Value::String).collect()))
            .collect(),
    )
}

/// Whether `url` is a wish URL the protocol allows (protocol §4.3).
///
/// It must be `https` on a mirrored host, printable ASCII, at most
/// [`MAX_WISH_URL`] characters, with no query string or fragment. The
/// offline side records wishes only for its own mirror, so the parser
/// checks every property a report shows: the scheme, the host, the length
/// and the character range, and rejects a query string or a fragment.
fn is_wish_url(url: &str) -> bool {
    url.chars().count() <= MAX_WISH_URL
        && url.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
        && !url.contains('?')
        && !url.contains('#')
        && url.strip_prefix("https://").is_some_and(|rest| {
            let (authority, _path) = rest.split_once('/').unwrap_or((rest, ""));
            is_host(authority)
        })
}

/// Whether `authority` (everything between `https://` and the first `/`)
/// is a host, optionally with a port.
fn is_host(authority: &str) -> bool {
    let Some((host, port)) = authority.rsplit_once(':') else {
        return is_hostname(authority);
    };
    // An IPv6 literal is not a mirror host name.
    if host.contains(':') {
        return false;
    }
    is_hostname(host) && is_port(port)
}

/// Whether `label` is a non-empty run of unreserved characters, `_` or `%`.
fn is_label(label: &str) -> bool {
    // A DNS label: 1–63 characters, alphanumeric and '-', and it neither
    // starts nor ends with '-'.
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// Whether `host` is a non-empty host name: labels separated by dots. The
/// protocol bounds the URL's length, not the host's shape, so a long label
/// is fine.
fn is_hostname(host: &str) -> bool {
    !host.is_empty() && host.split('.').all(is_label)
}

/// Whether `port` is a non-empty decimal port number below 65536.
fn is_port(port: &str) -> bool {
    let Ok(port) = port.parse::<u16>() else {
        return false;
    };
    (1..=65535).contains(&port)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(byte: u8) -> Hash {
        Hash::from_bytes([byte; 32])
    }

    /// A report with every collection empty but the header and formats.
    fn empty() -> Report {
        Report {
            created: "2026-12-09T08:00:00Z".to_string(),
            agm_version: "0.1.0".to_string(),
            formats: Formats {
                volume: vec![1],
                archive: vec![ArchiveName::Zip, ArchiveName::Tar],
                tree: vec![1],
                snapshot: vec![1],
            },
            repositories: BTreeMap::new(),
            imports: Vec::new(),
            pending: Vec::new(),
            held: Vec::new(),
            repair: Repair {
                alternatives: Vec::new(),
                retry: Vec::new(),
            },
            wishlist: Vec::new(),
            scan: Scan {
                cargo: Vec::new(),
                cargo_git: Vec::new(),
                pypi: Vec::new(),
                rust_toolchain: Vec::new(),
                python: Vec::new(),
            },
        }
    }

    /// A report like the protocol's example, with one of everything.
    fn sample() -> Report {
        let mut report = empty();
        report.repositories.insert(
            "crates-top5000".to_string(),
            Base {
                seq: 41,
                root: hash(0xab),
            },
        );
        report.imports.push(Import {
            bundle: "20261205T1010Z-3f2a9c1e".to_string(),
            volume: 1,
            result: ImportResult::Applied,
            errors: Vec::new(),
        });
        report.pending.push(Pending {
            bundle: "20261205T1010Z-3f2a9c1e".to_string(),
            volume: 3,
            reason: "waiting-for-base".to_string(),
        });
        report.held.push(Held {
            repository: "git-rust".to_string(),
            reason: "payload-missing".to_string(),
        });
        report.repair.alternatives.push(hash(1));
        report.repair.retry.push(hash(2));
        report.wishlist.push(Wish {
            url: "https://mirror.example.com/crates/foo/foo-1.2.3.crate".to_string(),
            hits: 3,
        });
        report
            .scan
            .cargo
            .push(["serde".to_string(), "1.0.210".to_string()]);
        report
            .scan
            .cargo_git
            .push(["https://github.com/o/r".to_string(), "a".repeat(40)]);
        report
            .scan
            .pypi
            .push(["numpy".to_string(), "1.26.4".to_string()]);
        report.scan.rust_toolchain.push("1.83.0".to_string());
        report.scan.python.push("3.12".to_string());
        report
    }

    /// A report document with the given imports and wishlist, the rest empty.
    fn document(imports: &str, wishlist: &str) -> String {
        format!(
            r#"{{"agm":"report/1","created":"2026-12-09T08:00:00Z","agm_version":"0.1.0","formats":{{"volume":[1],"archive":["zip","tar"],"tree":[1],"snapshot":[1]}},"repositories":{{}},"imports":[{imports}],"pending":[],"held":[],"repair":{{"alternatives":[],"retry":[]}},"wishlist":[{wishlist}],"scan":{{"cargo":[],"cargo-git":[],"pypi":[],"rust-toolchain":[],"python":[]}}}}"#
        )
    }

    /// `count` wish entries as JSON.
    fn wishes_json(count: usize) -> String {
        (0..count)
            .map(|i| format!(r#"{{"url":"https://mirror.example.com/{i}","hits":{i}}}"#))
            .collect::<Vec<_>>()
            .join(",")
    }

    #[test]
    fn roundtrips() -> Result<(), Error> {
        let report = sample();
        let text = report.to_cjson()?;
        // The document is CJSON: canonical, keys sorted, no insignificant
        // whitespace.
        assert!(
            text.starts_with(
                r#"{"agm":"report/1","agm_version":"0.1.0","created":"2026-12-09T08:00:00Z","formats":{"archive":["zip","tar"],"snapshot":[1],"tree":[1],"volume":[1]},"#,
            ),
            "{text}"
        );
        assert!(!text.contains(", "));
        assert!(!text.contains('\n'));
        assert_eq!(Report::from_cjson(&text)?, report);
        assert_eq!(report.to_cjson()?, text);
        Ok(())
    }

    #[test]
    fn unknown_fields_are_rejected() -> Result<(), Error> {
        let text = sample().to_cjson()?;
        let top = text.replace(r#""agm":"report/1","#, r#""agm":"report/1","extra":1,"#);
        assert!(matches!(
            Report::from_cjson(&top),
            Err(Error::Field { path, .. }) if path == "extra"
        ));
        let nested = text.replace(
            r#""url":"https://mirror.example.com/crates/foo/foo-1.2.3.crate""#,
            r#""url":"https://mirror.example.com/crates/foo/foo-1.2.3.crate","note":"x""#,
        );
        assert!(matches!(
            Report::from_cjson(&nested),
            Err(Error::Field { path, .. }) if path == "wishlist[0].note"
        ));
        Ok(())
    }

    #[test]
    fn bad_result_words_are_rejected() {
        let text = document(
            r#"{"bundle":"20261205T1010Z-3f2a9c1e","volume":1,"result":"maybe","errors":[]}"#,
            "",
        );
        assert!(matches!(
            Report::from_cjson(&text),
            Err(Error::Value { path, .. }) if path == "imports[0].result"
        ));
    }

    #[test]
    fn too_many_import_errors_are_rejected() {
        let errors = (0..=MAX_IMPORT_ERRORS)
            .map(|_| "\"parse-error\"".to_string())
            .collect::<Vec<_>>()
            .join(",");
        let text = document(
            &format!(
                "{{\"bundle\":\"20261205T1010Z-3f2a9c1e\",\"volume\":1,\"result\":\"applied\",\"errors\":[{errors}]}}"
            ),
            "",
        );
        assert!(matches!(
            Report::from_cjson(&text),
            Err(Error::TooMany { path, .. }) if path == "imports[0].errors"
        ));
        let mut report = sample();
        report.imports[0].errors = (0..=MAX_IMPORT_ERRORS).map(|i| format!("e{i}")).collect();
        assert!(report.to_cjson().is_err());
    }

    #[test]
    fn too_many_wishes_are_rejected() {
        let text = document("", &wishes_json(MAX_WISHLIST + 1));
        assert!(matches!(
            Report::from_cjson(&text),
            Err(Error::TooMany { path, .. }) if path == "wishlist"
        ));
        // The limit itself is accepted.
        let text = document("", &wishes_json(MAX_WISHLIST));
        assert!(Report::from_cjson(&text).is_ok());
    }

    #[test]
    fn wish_urls_must_be_plain_https() {
        let prefix = "https://mirror.example.com/";
        let longest = format!("{prefix}{}", "a".repeat(MAX_WISH_URL - prefix.len()));
        assert_eq!(longest.chars().count(), MAX_WISH_URL);
        for url in [
            format!("{prefix}{}", "a".repeat(MAX_WISH_URL - prefix.len() + 1)),
            "http://mirror.example.com/crates/foo.crate".to_string(),
            format!("{prefix}crates/foo.crate?x=1"),
            format!("{prefix}crates/foo.crate#frag"),
            "ftp://mirror.example.com/crates/foo.crate".to_string(),
            format!("{prefix}crates/foö.crate"),
        ] {
            let text = document("", &format!(r#"{{"url":"{url}","hits":1}}"#));
            assert!(Report::from_cjson(&text).is_err(), "{url} was accepted");
        }
        let text = document(
            "",
            r#"{"url":"https://mirror.example.com/crates/foo/foo-1.2.3.crate","hits":1}"#,
        );
        assert!(Report::from_cjson(&text).is_ok());
        let text = document("", &format!(r#"{{"url":"{longest}","hits":1}}"#));
        assert!(Report::from_cjson(&text).is_ok());
    }

    #[test]
    fn bad_created_is_rejected() {
        for created in [
            "2026-12-09 08:00:00Z",
            "2026-12-09T08:00:00+00:00",
            "2026-13-09T08:00:00Z",
            "2026-12-09T08:00:00",
            "not a timestamp",
        ] {
            let text = document("", "").replace(
                r#""created":"2026-12-09T08:00:00Z""#,
                &format!(r#""created":"{created}""#),
            );
            assert!(Report::from_cjson(&text).is_err(), "{created} was accepted");
        }
    }

    #[test]
    fn an_empty_report_is_valid() -> Result<(), Error> {
        let text = empty().to_cjson()?;
        assert_eq!(Report::from_cjson(&text)?, empty());
        // A document with every collection empty is valid too.
        assert!(Report::from_cjson(&document("", "")).is_ok());
        Ok(())
    }

    #[test]
    fn scan_entries_must_match_their_ecosystem() {
        let mut report = sample();
        report.scan.cargo = vec![[String::new(), "1.0.0".to_string()]];
        assert!(report.to_cjson().is_err());
        let mut report = sample();
        report.scan.cargo = vec![["not a name".to_string(), "1.0.0".to_string()]];
        assert!(report.to_cjson().is_err());
        let mut report = sample();
        report.scan.cargo = vec![["serde".to_string(), String::new()]];
        assert!(report.to_cjson().is_err());
        let mut report = sample();
        report.scan.pypi = vec![["numpy".to_string(), "1.26.4".to_string()]];
        assert!(report.to_cjson().is_ok());
        let mut report = sample();
        report.scan.cargo_git = vec![["https://example.com/r".to_string(), "xyz".to_string()]];
        assert!(report.to_cjson().is_err());
        let mut report = sample();
        report.scan.rust_toolchain = vec!["1.83.0".to_string()];
        report.scan.python = vec!["3.12".to_string()];
        assert!(report.to_cjson().is_ok());
    }

    #[test]
    fn only_the_documented_error_codes_are_accepted() {
        let mut report = sample();
        report.imports[0].errors = vec!["parse-error".to_string()];
        let text = report.to_cjson().unwrap();
        assert_eq!(Report::from_cjson(&text).unwrap(), report);
        report.imports[0].errors = vec!["made-up".to_string()];
        assert!(report.to_cjson().is_err());
        assert!(is_error_code("payload-missing"));
        assert!(!is_error_code("Payload-Missing"));
        assert!(is_error_code("view-overlap"));
        assert_eq!(ERROR_CODES.len(), 21);
    }

    #[test]
    fn the_documented_limits_have_exact_boundaries() {
        // Imports: 32 errors are allowed, 33 are not.
        let mut report = sample();
        report.imports[0].errors = vec!["parse-error".to_string(); MAX_IMPORT_ERRORS];
        assert!(report.to_cjson().is_ok());
        report.imports[0].errors = vec!["parse-error".to_string(); MAX_IMPORT_ERRORS + 1];
        assert!(report.to_cjson().is_err());
        // Repair: 10 000 hashes in total, counting both lists.
        let mut report = sample();
        report.repair.retry.clear();
        report.repair.alternatives = vec![Hash::of(b"a"); MAX_REPAIR_HASHES];
        assert!(report.to_cjson().is_ok());
        report.repair.retry = vec![Hash::of(b"b")];
        assert!(report.to_cjson().is_err());
        // Wishlist: 10 000 entries.
        let mut report = sample();
        report.wishlist = vec![
            Wish {
                url: "https://mirror.example.com/x".to_string(),
                hits: 1,
            };
            MAX_WISHLIST
        ];
        assert!(report.to_cjson().is_ok());
        report.wishlist.push(Wish {
            url: "https://mirror.example.com/y".to_string(),
            hits: 0,
        });
        assert!(report.to_cjson().is_err());
        // Scan: 50 000 entries in total across the five lists.
        let mut report = sample();
        report.scan = Scan {
            cargo: vec![["serde".to_string(), "1.0.0".to_string()]; MAX_SCAN_ENTRIES],
            cargo_git: Vec::new(),
            pypi: Vec::new(),
            rust_toolchain: Vec::new(),
            python: Vec::new(),
        };
        assert!(report.to_cjson().is_ok());
        report.scan.python = vec!["3.12".to_string()];
        assert!(report.to_cjson().is_err());
    }

    #[test]
    fn wrong_types_and_nested_unknown_fields_are_rejected() {
        let text = sample().to_cjson().unwrap();
        // A string where a number belongs.
        let broken = text.replace(r#""hits":3"#, r#""hits":"3""#);
        assert!(Report::from_cjson(&broken).is_err());
        // An unknown field inside `formats`.
        let broken = text.replace(r#""volume":[1]"#, r#""volume":[1],"extra":1"#);
        assert!(Report::from_cjson(&broken).is_err());
        // An unknown field inside `repair`.
        let broken = text.replace(r#""retry":["#, r#""extra":1,"retry":["#);
        assert!(Report::from_cjson(&broken).is_err());
        // An unknown field inside `scan`.
        let broken = text.replace(r#""python":["#, r#""extra":1,"python":["#);
        assert!(Report::from_cjson(&broken).is_err());
        // An invalid repository id in `repositories`.
        let broken = text.replace(r#""crates-top5000""#, r#""Crates-Top""#);
        assert!(Report::from_cjson(&broken).is_err());
        // Volume zero is not a volume.
        let broken = text.replace(r#""volume":1"#, r#""volume":0"#);
        assert!(Report::from_cjson(&broken).is_err());
    }
}
