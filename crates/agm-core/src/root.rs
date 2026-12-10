//! Snapshot roots (protocol §3.1).
//!
//! A root is a CJSON blob that names one snapshot of one repository. Its
//! hash is the snapshot id, so the encoding is fixed: field set, key
//! order (CJSON sorts them), and value ranges.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

use crate::cjson;
use crate::store::Hash;

/// The format tag of a root document.
pub const FORMAT: &str = "snapshot/1";

/// The longest `upstream_point`, in characters.
pub const MAX_UPSTREAM_POINT: usize = 200;

/// The longest repository id, in characters.
pub const MAX_REPOSITORY: usize = 64;

/// The source type of a repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Debian or Ubuntu archive.
    Apt,
    /// `crates.io`.
    Cargo,
    /// `PyPI`.
    Pypi,
    /// rustup.
    Rustup,
    /// `uv` and python-build-standalone.
    Uv,
    /// A group of git repositories.
    Git,
    /// GitHub release assets.
    GithubRelease,
    /// A generic URL source.
    Http,
}

impl Kind {
    /// The name used in the document.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Apt => "apt",
            Kind::Cargo => "cargo",
            Kind::Pypi => "pypi",
            Kind::Rustup => "rustup",
            Kind::Uv => "uv",
            Kind::Git => "git",
            Kind::GithubRelease => "github-release",
            Kind::Http => "http",
        }
    }

    /// Parse a source type name.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "apt" => Kind::Apt,
            "cargo" => Kind::Cargo,
            "pypi" => Kind::Pypi,
            "rustup" => Kind::Rustup,
            "uv" => Kind::Uv,
            "git" => Kind::Git,
            "github-release" => Kind::GithubRelease,
            "http" => Kind::Http,
            _ => return None,
        })
    }
}

/// A snapshot root (protocol §3.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Root {
    /// The repository id.
    pub repository: String,
    /// The repository's source type.
    pub kind: Kind,
    /// The snapshot's sequence number in its repository's history.
    pub seq: u64,
    /// The planning run's reference time (informative).
    pub created: String,
    /// Free text identifying the upstream state.
    pub upstream_point: String,
    /// The root of snapshot `seq - 1`, or `None` for `seq = 1`.
    pub parent: Option<Hash>,
    /// The top tree node.
    pub tree: Hash,
    /// The number of file leaves.
    pub files: u64,
    /// The number of file bytes.
    pub bytes: u64,
}

/// A root error.
#[derive(Debug)]
pub enum Error {
    /// The document is not valid CJSON.
    Cjson(cjson::Error),
    /// The top level is not an object.
    NotAnObject,
    /// A required field is missing.
    Missing(&'static str),
    /// A field that the protocol does not define.
    UnknownField(String),
    /// A field has the wrong type.
    WrongType(&'static str),
    /// `agm` is not `snapshot/1`.
    BadFormat(String),
    /// An unknown source type.
    UnknownKind(String),
    /// A repository id that does not match the pattern.
    BadRepository(String),
    /// A `created` value that is not RFC 3339 UTC with second precision.
    BadTimestamp(String),
    /// An `upstream_point` that is not printable ASCII or too long.
    BadUpstreamPoint(String),
    /// A hash field that is not 64 lowercase hex characters.
    BadHash(&'static str, String),
    /// `parent` is set for `seq = 1`, or missing for a later one.
    BadParent,
    /// The sequence number is zero.
    BadSeq,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Cjson(e) => write!(f, "invalid CJSON: {e}"),
            Error::NotAnObject => write!(f, "a root must be a JSON object"),
            Error::Missing(field) => write!(f, "missing field {field:?}"),
            Error::UnknownField(field) => write!(f, "unknown field {field:?}"),
            Error::WrongType(field) => write!(f, "field {field:?} has the wrong type"),
            Error::BadFormat(value) => write!(f, "unknown format tag {value:?}"),
            Error::UnknownKind(value) => write!(f, "unknown repository kind {value:?}"),
            Error::BadRepository(value) => write!(f, "invalid repository id {value:?}"),
            Error::BadTimestamp(value) => {
                write!(f, "invalid timestamp {value:?}, want RFC 3339 UTC")
            }
            Error::BadUpstreamPoint(value) => {
                write!(f, "invalid upstream_point {value:?}")
            }
            Error::BadHash(field, value) => write!(f, "invalid hash in {field:?}: {value:?}"),
            Error::BadParent => write!(f, "parent does not match the sequence number"),
            Error::BadSeq => write!(f, "seq must be at least 1"),
        }
    }
}

impl std::error::Error for Error {}

impl From<cjson::Error> for Error {
    fn from(e: cjson::Error) -> Self {
        Error::Cjson(e)
    }
}

const FIELDS: [&str; 10] = [
    "agm",
    "repository",
    "kind",
    "seq",
    "created",
    "upstream_point",
    "parent",
    "tree",
    "files",
    "bytes",
];

impl Root {
    /// Serialise the root as CJSON (protocol §3.1).
    ///
    /// # Errors
    /// Returns an error if a field is out of range or CJSON cannot encode
    /// the value.
    pub fn to_cjson(&self) -> Result<String, Error> {
        self.validate()?;
        let mut object = Map::new();
        object.insert("agm".to_string(), Value::String(FORMAT.to_string()));
        object.insert(
            "repository".to_string(),
            Value::String(self.repository.clone()),
        );
        object.insert(
            "kind".to_string(),
            Value::String(self.kind.as_str().to_string()),
        );
        object.insert("seq".to_string(), Value::from(self.seq));
        object.insert("created".to_string(), Value::String(self.created.clone()));
        object.insert(
            "upstream_point".to_string(),
            Value::String(self.upstream_point.clone()),
        );
        object.insert(
            "parent".to_string(),
            match &self.parent {
                Some(hash) => Value::String(hash.to_hex()),
                None => Value::Null,
            },
        );
        object.insert("tree".to_string(), Value::String(self.tree.to_hex()));
        object.insert("files".to_string(), Value::from(self.files));
        object.insert("bytes".to_string(), Value::from(self.bytes));
        Ok(cjson::to_cjson(&Value::Object(object))?)
    }

    /// The snapshot id: the hash of the canonical bytes.
    ///
    /// # Errors
    /// See [`Root::to_cjson`].
    pub fn id(&self) -> Result<Hash, Error> {
        let text = self.to_cjson()?;
        Ok(Hash::of(text.as_bytes()))
    }

    /// Parse a root strictly (protocol §1 and §3.1).
    ///
    /// # Errors
    /// Returns an error for unknown or missing fields, wrong types, an
    /// unknown format tag or kind, invalid ranges, and CJSON violations.
    pub fn from_cjson(text: &str) -> Result<Self, Error> {
        let value = cjson::from_cjson(text)?;
        let Value::Object(object) = value else {
            return Err(Error::NotAnObject);
        };
        let known: BTreeSet<&str> = FIELDS.into_iter().collect();
        if let Some(field) = object.keys().find(|key| !known.contains(key.as_str())) {
            return Err(Error::UnknownField(field.clone()));
        }
        let format = string(&object, "agm")?;
        if format != FORMAT {
            return Err(Error::BadFormat(format));
        }
        let repository = string(&object, "repository")?;
        if !is_repository_id(&repository) {
            return Err(Error::BadRepository(repository));
        }
        let kind_text = string(&object, "kind")?;
        let kind = Kind::parse(&kind_text).ok_or(Error::UnknownKind(kind_text))?;
        let seq = integer(&object, "seq")?;
        if seq == 0 {
            return Err(Error::BadSeq);
        }
        let created = string(&object, "created")?;
        if !is_rfc3339_utc(&created) {
            return Err(Error::BadTimestamp(created));
        }
        let upstream_point = string(&object, "upstream_point")?;
        if !is_upstream_point(&upstream_point) {
            return Err(Error::BadUpstreamPoint(upstream_point));
        }
        let parent = match object.get("parent") {
            Some(Value::Null) => None,
            Some(Value::String(text)) => {
                Some(Hash::from_hex(text).map_err(|_| Error::BadHash("parent", text.clone()))?)
            }
            Some(_) => return Err(Error::WrongType("parent")),
            None => return Err(Error::Missing("parent")),
        };
        if parent.is_some() != (seq > 1) {
            return Err(Error::BadParent);
        }
        let tree_text = string(&object, "tree")?;
        let tree = Hash::from_hex(&tree_text).map_err(|_| Error::BadHash("tree", tree_text))?;
        let root = Self {
            repository,
            kind,
            seq,
            created,
            upstream_point,
            parent,
            tree,
            files: integer(&object, "files")?,
            bytes: integer(&object, "bytes")?,
        };
        root.validate()?;
        Ok(root)
    }

    fn validate(&self) -> Result<(), Error> {
        if !is_repository_id(&self.repository) {
            return Err(Error::BadRepository(self.repository.clone()));
        }
        if self.seq == 0 {
            return Err(Error::BadSeq);
        }
        if !is_rfc3339_utc(&self.created) {
            return Err(Error::BadTimestamp(self.created.clone()));
        }
        if !is_upstream_point(&self.upstream_point) {
            return Err(Error::BadUpstreamPoint(self.upstream_point.clone()));
        }
        if self.parent.is_some() != (self.seq > 1) {
            return Err(Error::BadParent);
        }
        Ok(())
    }
}

fn string(object: &Map<String, Value>, field: &'static str) -> Result<String, Error> {
    match object.get(field) {
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(Error::WrongType(field)),
        None => Err(Error::Missing(field)),
    }
}

fn integer(object: &Map<String, Value>, field: &'static str) -> Result<u64, Error> {
    match object.get(field) {
        Some(Value::Number(number)) => number.as_u64().ok_or(Error::WrongType(field)),
        Some(_) => Err(Error::WrongType(field)),
        None => Err(Error::Missing(field)),
    }
}

/// Whether `text` is a valid repository id (protocol §1):
/// `[a-z0-9][a-z0-9.-]{0,63}`.
#[must_use]
pub fn is_repository_id(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() > MAX_REPOSITORY {
        return false;
    }
    let Some((first, rest)) = bytes.split_first() else {
        return false;
    };
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return false;
    }
    rest.iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
}

/// Whether `text` is `YYYY-MM-DDTHH:MM:SSZ` with a valid calendar date
/// (protocol §1: RFC 3339 UTC, second precision).
#[must_use]
pub fn is_rfc3339_utc(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[19] != b'Z'
    {
        return false;
    }
    let digits = |range: std::ops::Range<usize>| -> Option<u32> {
        let slice = &text[range];
        if !slice.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        slice.parse().ok()
    };
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second)) = (
        digits(0..4),
        digits(5..7),
        digits(8..10),
        digits(11..13),
        digits(14..16),
        digits(17..19),
    ) else {
        return false;
    };
    let date_ok = (1..=12).contains(&month) && (1..=days_in_month(year, month)).contains(&day);
    date_ok && hour <= 23 && minute <= 59 && second <= 59
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        _ => 0,
    }
}

/// Whether `text` is at most [`MAX_UPSTREAM_POINT`] printable ASCII
/// characters.
#[must_use]
pub fn is_upstream_point(text: &str) -> bool {
    text.len() <= MAX_UPSTREAM_POINT && text.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(byte: u8) -> Hash {
        Hash::from_bytes([byte; 32])
    }

    fn sample() -> Root {
        Root {
            repository: "crates-top5000".to_string(),
            kind: Kind::Cargo,
            seq: 42,
            created: "2026-12-08T19:47:50Z".to_string(),
            upstream_point: "db-dump 2026-12-08".to_string(),
            parent: Some(hash(0xaa)),
            tree: hash(0xbb),
            files: 1_834_211,
            bytes: 212_345_678_901,
        }
    }

    #[test]
    fn roundtrips_and_has_a_stable_id() {
        let root = sample();
        let text = root.to_cjson().unwrap();
        assert_eq!(Root::from_cjson(&text).unwrap(), root);
        assert_eq!(root.id().unwrap(), Hash::of(text.as_bytes()));
        // The document is CJSON: keys sorted, no whitespace.
        assert!(text.starts_with(r#"{"agm":"snapshot/1","bytes":"#));
        assert!(!text.contains(", "));
        assert!(!text.contains('\n'));
    }

    #[test]
    fn first_snapshot_has_a_null_parent() {
        let mut root = sample();
        root.seq = 1;
        root.parent = None;
        let text = root.to_cjson().unwrap();
        assert!(text.contains(r#""parent":null"#));
        assert_eq!(Root::from_cjson(&text).unwrap(), root);
        // A mismatch in either direction is rejected.
        root.seq = 1;
        root.parent = Some(hash(1));
        assert!(matches!(root.to_cjson(), Err(Error::BadParent)));
        root.seq = 7;
        root.parent = None;
        assert!(matches!(root.to_cjson(), Err(Error::BadParent)));
    }

    #[test]
    fn unknown_or_missing_fields_are_rejected() {
        let text = sample().to_cjson().unwrap();
        let with_extra = text.replace(r#""seq":42,"#, r#""seq":42,"extra":1,"#);
        assert!(matches!(
            Root::from_cjson(&with_extra),
            Err(Error::UnknownField(field)) if field == "extra"
        ));
        let without_files = text.replace(r#","files":1834211"#, "");
        assert!(matches!(
            Root::from_cjson(&without_files),
            Err(Error::Missing("files"))
        ));
    }

    #[test]
    fn bad_values_are_rejected() {
        let text = sample().to_cjson().unwrap();
        for (from, to, what) in [
            (r#""kind":"cargo""#, r#""kind":"npm""#, "kind"),
            (
                r#""repository":"crates-top5000""#,
                r#""repository":"Crates""#,
                "repository",
            ),
            (r#""seq":42"#, r#""seq":0"#, "seq"),
            (
                r#""created":"2026-12-08T19:47:50Z""#,
                r#""created":"2026-12-08 19:47:50""#,
                "created",
            ),
            (r#""files":1834211"#, r#""files":"many""#, "files"),
        ] {
            let broken = text.replace(from, to);
            let err = Root::from_cjson(&broken);
            assert!(err.is_err(), "{what} was accepted");
        }
        // A tree hash that is not 64 lowercase hex characters.
        let broken = text.replace(&hash(0xbb).to_hex(), &"Z".repeat(64));
        assert!(matches!(
            Root::from_cjson(&broken),
            Err(Error::BadHash(_, _))
        ));
        // A float, which CJSON forbids.
        let broken = text.replace(r#""bytes":212345678901"#, r#""bytes":1.5"#);
        assert!(matches!(Root::from_cjson(&broken), Err(Error::Cjson(_))));
        // An unknown format tag.
        let broken = text.replace("snapshot/1", "snapshot/2");
        assert!(matches!(
            Root::from_cjson(&broken),
            Err(Error::BadFormat(_))
        ));
    }

    #[test]
    fn repository_ids_follow_the_pattern() {
        for ok in [
            "crates-top5000",
            "debian-bookworm",
            "a",
            "0",
            "git-rust",
            "a1.b-c",
        ] {
            assert!(is_repository_id(ok), "{ok} rejected");
        }
        for bad in [
            "",
            "-a",
            ".a",
            "UPPER",
            "with space",
            "with_underscore",
            &"a".repeat(65),
            "ü",
        ] {
            assert!(!is_repository_id(bad), "{bad} accepted");
        }
    }

    #[test]
    fn timestamps_are_rfc3339_utc() {
        for ok in [
            "2026-12-08T19:47:50Z",
            "2024-02-29T00:00:00Z",
            "1970-01-01T00:00:00Z",
        ] {
            assert!(is_rfc3339_utc(ok), "{ok} rejected");
        }
        for bad in [
            "2026-12-08T19:47:50+00:00",
            "2026-12-08 19:47:50Z",
            "2023-02-29T00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-12-08T24:00:00Z",
            "2026-12-08T19:47:60Z",
            "2026-12-08T19:47:50",
            "2026-1-08T19:47:50Z",
        ] {
            assert!(!is_rfc3339_utc(bad), "{bad} accepted");
        }
    }

    #[test]
    fn upstream_point_is_bounded_printable_ascii() {
        assert!(is_upstream_point("db-dump 2026-12-08"));
        assert!(is_upstream_point(""));
        assert!(!is_upstream_point(&"a".repeat(MAX_UPSTREAM_POINT + 1)));
        assert!(!is_upstream_point("tab\there"));
        assert!(!is_upstream_point("newline\n"));
        assert!(!is_upstream_point("ünïcode"));
        assert!(is_upstream_point(&"a".repeat(MAX_UPSTREAM_POINT)));
    }
}
