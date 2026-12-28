//! `PyPI` source: the pages of `pypi.org` and the core metadata of its
//! files, read; a snapshot plan from them (DESIGN §7.2, §7.3; protocol
//! §3.3; `docs/refs/pypi.md`).
//!
//! What `PyPI` publishes, and what this crate reads of it:
//!
//! - a project's **simple page**, as PEP 691 JSON ([`parse_simple_json`])
//!   or as PEP 503 HTML ([`parse_simple_html`]); both give a
//!   [`SimplePage`], with every file's hash, size, upload time, Python
//!   requirement, yank and metadata file;
//! - the **root** of the simple API, every project with its serial
//!   ([`parse_root_json`]), which tells a sync what changed;
//! - a version's **JSON API page**, `/pypi/<project>/<version>/json`
//!   ([`parse_release_json`]), which Poetry reads (decision 60);
//! - the operator's **exact inputs**: `uv.lock` ([`parse_uv_lock`]),
//!   `pylock.toml` ([`parse_pylock`]) and requirement files with hashes
//!   ([`parse_hashed_requirements`]), each read for a target matrix;
//! - a wheel's **core metadata**, `<file>.metadata` (PEP 658,
//!   [`parse_core_metadata`]).
//!
//! Python's rules are here too (decision 59): names ([`normalize_name`]),
//! versions ([`Version`]) and their specifiers ([`Specifiers`]),
//! requirements ([`Requirement`]) with their markers ([`Marker`]), and
//! wheel file names ([`WheelName`]) with the tags a [`Target`] installs.
//! They follow the specifications, and where those let tools choose,
//! `packaging` 26.4, which pip vendors (`docs/refs/pypi.md` §5).
//!
//! An upstream page may carry keys this crate does not read: they are
//! skipped, whatever they hold, as PEP 691 asks of clients. A key it does
//! read must be there when the specification requires it, once, and of
//! its type. [`names_bytes`] writes a snapshot's name list. There is no network code here: fetching, and
//! bounding what is read, are the caller's part.

mod closure;
mod derived;
mod html;
mod lock;
mod marker;
mod metadata;
mod name;
mod plan;
mod popular;
mod pyread;
mod release;
mod requirement;
mod sdist;
mod simple;
mod specifier;
mod tags;
mod version;

pub use closure::{Closed, Closure, ExtrasPolicy, NeededMetadata, NeededSdist, Outcome};
pub use derived::{
    drop_unmet, filter_page, filter_release_json, page_html, page_json, root_html, root_json,
};
pub use html::parse_simple_html;
pub use lock::{
    Inputs, LockedFile, Wanted, WantedFiles, file_projects, file_version, fits, is_sdist, is_wheel,
    parse_hashed_requirements, parse_pylock, parse_uv_lock,
};
pub use marker::{Environment, Marker};
pub use metadata::{CoreMetadata, parse_core_metadata};
pub use name::{is_valid_name, normalize_name};
pub use plan::{names_bytes, release_url, simple_url};
pub use popular::{
    Lacking, Popular, PopularRoot, Pypi, TopList, TopRow, fitting_files, parse_top_list,
    plan_popular, policy_versions, root_requirements,
};
pub use release::{ReleaseFile, ReleasePage, parse_release_json};
pub use requirement::{Requirement, VersionOrUrl};
pub use sdist::{
    DEFAULT_BUILD_REQUIRES, MAX_PASSES, SdistFiles, SdistRead, is_readable_sdist, read_sdist,
    read_sdist_passes, sdist_files,
};
pub use simple::{
    MetadataFile, ProjectStatus, RootPage, RootProject, SimpleFile, SimplePage, Yanked,
    parse_root_json, parse_simple_json,
};
pub use specifier::{Operator, Specifier, Specifiers};
pub use tags::{Arch, Libc, Platform, Tag, Target, WheelName};
pub use version::{LocalPart, PreRelease, Version};

use std::fmt;

use agm_core::store::Hash;

/// The base URL of the `PyPI` pages, when the caller has no override.
pub const DEFAULT_BASE_URL: &str = "https://pypi.org";

/// The major version of the simple API this crate reads (PEP 629): a page
/// of another major version is refused.
const API_MAJOR: u32 = 1;

// ---------------------------------------------------------------------------
// errors
// ---------------------------------------------------------------------------

/// An error in a `PyPI` page or in core metadata.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// The text is not JSON, or not the page: not an object, a field this
    /// crate reads missing, repeated or of the wrong type. What
    /// `serde_json` says, with the column.
    Json(String),
    /// A field this format defines is absent.
    MissingField {
        /// The field's path, e.g. `files[0].size`.
        field: String,
    },
    /// A field this format defines has the wrong type or value.
    Field {
        /// The field's path, e.g. `files[0].url`.
        field: String,
        /// What is wrong with it.
        what: &'static str,
    },
    /// An HTML tag or anchor is not well-formed.
    Html {
        /// The byte offset where the element starts.
        at: usize,
        /// What is wrong with it.
        what: &'static str,
    },
    /// A name, version, specifier, requirement, marker or wheel file name
    /// that does not follow its specification.
    Syntax {
        /// What it was read as, e.g. `version`.
        kind: &'static str,
        /// The text, as given.
        text: String,
        /// What is wrong with it.
        what: &'static str,
    },
    /// A lockfile or requirement file is not TOML.
    Toml(String),
    /// A lockfile or requirement file has a key or line this reader
    /// refuses.
    Lockfile {
        /// Where: a key's path, e.g. `package[3].source`, or `line 7`.
        path: String,
        /// What is wrong there.
        what: String,
    },
    /// An sdist that cannot be read.
    Archive(String),
    /// A line of core metadata is not a header.
    Metadata {
        /// The line, counted from 1.
        line: usize,
        /// What is wrong with it.
        what: &'static str,
    },
}

impl Error {
    /// A missing required field.
    fn missing(field: impl Into<String>) -> Self {
        Error::MissingField {
            field: field.into(),
        }
    }

    /// Text that does not follow its specification.
    fn syntax(kind: &'static str, text: &str, what: &'static str) -> Self {
        Error::Syntax {
            kind,
            text: text.to_string(),
            what,
        }
    }

    /// An sdist that cannot be read.
    fn archive(what: String) -> Self {
        Error::Archive(what)
    }

    /// A field with the wrong type or value.
    fn wrong(field: impl Into<String>, what: &'static str) -> Self {
        Error::Field {
            field: field.into(),
            what,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Json(error) => write!(f, "{error}"),
            Error::MissingField { field } => write!(f, "missing {field:?}"),
            Error::Field { field, what } => write!(f, "{field:?}: {what}"),
            Error::Html { at, what } => write!(f, "HTML at byte {at}: {what}"),
            Error::Toml(error) => write!(f, "TOML: {error}"),
            Error::Archive(error) => write!(f, "sdist: {error}"),
            Error::Lockfile { path, what } => write!(f, "{path}: {what}"),
            Error::Metadata { line, what } => write!(f, "metadata line {line}: {what}"),
            Error::Syntax { kind, text, what } => {
                // A requirement may be long: say where, not all of it.
                let shown: String = text.chars().take(200).collect();
                write!(f, "{kind} {shown:?}: {what}")
            }
        }
    }
}

impl std::error::Error for Error {}

// ---------------------------------------------------------------------------
// shared readers
// ---------------------------------------------------------------------------

/// Read a JSON page into `T`, the fields this crate does not read skipped
/// unread, whatever they hold (proposal-documents §7).
fn read_json<'a, T: serde::Deserialize<'a>>(text: &'a str) -> Result<T, Error> {
    // A derived struct also takes an array, its fields by position.
    if !text.trim_start().starts_with('{') {
        return Err(Error::Json("expected a JSON object".to_string()));
    }
    serde_json::from_str(text).map_err(|error| Error::Json(error.to_string()))
}

/// A required string that may not be empty.
fn non_empty(value: &str, field: &str) -> Result<String, Error> {
    if value.is_empty() {
        return Err(Error::wrong(field, "expected a non-empty string"));
    }
    Ok(value.to_string())
}

/// A hash that is present, checked: 64 lowercase hex characters.
fn checked_sha256(hash: &str, field: &str) -> Result<String, Error> {
    if Hash::from_hex(hash).is_err() {
        return Err(Error::wrong(field, "expected 64 lowercase hex characters"));
    }
    Ok(hash.to_string())
}

/// The minor version of a simple API version, `<major>.<minor>` (PEP 629),
/// when its major version is the one this crate reads.
fn api_minor(version: &str, field: &str) -> Result<u32, Error> {
    let parsed = version
        .split_once('.')
        .and_then(|(major, minor)| Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?)));
    match parsed {
        Some((API_MAJOR, minor)) => Ok(minor),
        Some(_) => Err(Error::wrong(
            field,
            "a major version this reader does not know",
        )),
        None => Err(Error::wrong(field, "expected <major>.<minor>")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_first_major_version_of_the_api_is_read() {
        assert_eq!(api_minor("1.4", "v"), Ok(4));
        assert_eq!(api_minor("1.0", "v"), Ok(0));
        assert_eq!(
            api_minor("2.0", "v"),
            Err(Error::wrong(
                "v",
                "a major version this reader does not know"
            ))
        );
        for bad in ["1", "1.", "a.b", "1.4.1", ""] {
            assert_eq!(
                api_minor(bad, "v"),
                Err(Error::wrong("v", "expected <major>.<minor>")),
                "{bad}"
            );
        }
    }
}
