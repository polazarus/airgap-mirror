//! crates.io source: sparse-index files to a snapshot plan (DESIGN §7.2,
//! §7.3; protocol §3.3).
//!
//! The crates.io sparse index holds one JSON object per line, one line per
//! published version; [`parse_index_file`] reads such a file into
//! [`CrateEntry`] values. [`plan_snapshot`] turns those entries into the
//! raw files a snapshot of a crates.io repository carries (protocol §3.3):
//! the `.agm-names` name list, `config.json`, the upstream index file of
//! every crate, and the `.crate` file of every version that is not yanked,
//! plus a yanked version a pin names.
//!
//! A snapshot path starts with the host the file is served from, because
//! the top level of a snapshot tree is the host name. There is no network
//! code here: fetching is the caller's part.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use agm_core::cjson;
use agm_core::store::Hash;

mod filter;
mod lockfile;
mod registry;

pub use filter::{IndexFile, closure_problems, filter_index};
pub use lockfile::{LockedPackage, Lockfile, OtherKind, OtherPackage, parse_lockfile};
pub use registry::{drop_versions, lockfile_deps, registry};

/// The host of the crates.io sparse index (protocol §3.3).
const INDEX_HOST: &str = "index.crates.io";

/// The sparse index's configuration file, which every snapshot carries.
const CONFIG_FILE: &str = "config.json";

/// The base URL of the `.crate` downloads, when the caller has no
/// override.
pub const DEFAULT_BASE_URL: &str = "https://static.crates.io";

/// The longest crate name, in bytes (crates.io).
const MAX_NAME_LEN: usize = 64;

/// The longest version string, in bytes.
const MAX_VERSION_LEN: usize = 64;

/// The public name list, a structural leaf (protocol §3.3).
const NAMES_FILE: &str = ".agm-names";

// ---------------------------------------------------------------------------
// index entries
// ---------------------------------------------------------------------------

/// One line of a crates.io sparse-index file: one published version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrateEntry {
    /// The crate name.
    pub name: String,
    /// The version, as the index spells it.
    pub version: String,
    /// The SHA-256 of the version's `.crate` file, as 64 lowercase hex
    /// characters.
    pub checksum: String,
    /// Whether the version is yanked.
    pub yanked: bool,
    /// The version's dependencies.
    pub deps: Vec<CrateDep>,
}

/// One dependency of an index entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrateDep {
    /// The required crate name.
    pub name: String,
    /// The version requirement, as the index spells it.
    pub req: String,
    /// Whether the dependency is optional.
    pub optional: bool,
    /// `normal`, `dev` or `build`; `None` when the index names no kind.
    pub kind: Option<String>,
    /// The crate the dependency is really on, when it is renamed
    /// (`foo = { package = "bar" }`): `name` is then the alias.
    pub package: Option<String>,
    /// The target the dependency applies to, as the index writes it (a
    /// `cfg(...)` expression or a triple); `None` for all targets.
    ///
    /// Phase 2a follows every target, so this is kept for the report and
    /// for the per-target selection of a later phase.
    pub target: Option<String>,
}

/// An error in a crates.io index file, in a crate name or in a URL that
/// should become a snapshot path.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// A line is not valid JSON.
    Json {
        /// The 1-based line number.
        line: usize,
        /// The CJSON error.
        error: cjson::Error,
    },
    /// A line is not a JSON object.
    NotAnObject {
        /// The 1-based line number.
        line: usize,
    },
    /// A field this format defines is absent.
    MissingField {
        /// The 1-based line number.
        line: usize,
        /// The field's path, e.g. `deps[0].req`.
        field: String,
    },
    /// A field this format defines has the wrong type or value.
    Field {
        /// The 1-based line number.
        line: usize,
        /// The field's path, e.g. `deps[0].req`.
        field: String,
        /// What is wrong with it.
        what: &'static str,
    },
    /// A name the sparse-index layout cannot carry.
    InvalidCrateName(String),
    /// A version a `.crate` URL, and so a snapshot path, cannot carry.
    InvalidVersion(String),
    /// A URL that is not `https` with a plain host name, so it has no
    /// snapshot path.
    NotAnHttpsUrl(String),
    /// A `Cargo.lock` that is not valid TOML.
    Toml(String),
    /// A lockfile field that is unknown, missing or of the wrong type.
    Lockfile {
        /// The field's path.
        path: String,
        /// What is wrong with it.
        what: String,
    },
    /// A lockfile format this build does not read.
    LockfileFormat {
        /// The format the file declares.
        found: u64,
    },
    /// An index entry the registry cannot take.
    Entry {
        /// The crate name.
        name: String,
        /// The version.
        version: String,
        /// What is wrong with it.
        what: String,
    },
}

impl Error {
    /// A missing required field.
    fn missing(line: usize, field: impl Into<String>) -> Self {
        Error::MissingField {
            line,
            field: field.into(),
        }
    }

    /// A field with the wrong type or value.
    fn wrong(line: usize, field: impl Into<String>, what: &'static str) -> Self {
        Error::Field {
            line,
            field: field.into(),
            what,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Json { line, error } => write!(f, "line {line}: invalid JSON: {error}"),
            Error::NotAnObject { line } => write!(f, "line {line}: expected a JSON object"),
            Error::MissingField { line, field } => write!(f, "line {line}: missing {field:?}"),
            Error::Field { line, field, what } => write!(f, "line {line}: {field:?}: {what}"),
            Error::InvalidCrateName(name) => write!(f, "invalid crate name {name:?}"),
            Error::InvalidVersion(version) => write!(f, "invalid version {version:?}"),
            Error::NotAnHttpsUrl(url) => write!(f, "not an https URL with a host: {url:?}"),
            Error::Toml(error) => write!(f, "not a Cargo.lock: {error}"),
            Error::Lockfile { path, what } => write!(f, "lockfile {path:?}: {what}"),
            Error::LockfileFormat { found } => write!(
                f,
                "lockfile format {found} is not one this agm reads (3 or 4)"
            ),
            Error::Entry {
                name,
                version,
                what,
            } => write!(f, "{name} {version}: {what}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Json { error, .. } => Some(error),
            Error::NotAnObject { .. }
            | Error::MissingField { .. }
            | Error::Field { .. }
            | Error::InvalidCrateName(_)
            | Error::InvalidVersion(_)
            | Error::NotAnHttpsUrl(_)
            | Error::Toml(_)
            | Error::Lockfile { .. }
            | Error::LockfileFormat { .. }
            | Error::Entry { .. } => None,
        }
    }
}

/// Parse a crates.io sparse-index file (DESIGN §7.2).
///
/// Every line is one [`CrateEntry`], and at least `name`, `vers`, `cksum`,
/// `yanked` and `deps` must be there. Blank lines are skipped. The many
/// other fields the upstream index writes are ignored; a field this
/// format defines is checked.
///
/// # Errors
/// Returns [`Error::Json`] for a line that is not JSON (a truncated line
/// included), [`Error::NotAnObject`] for a line that is not an object,
/// [`Error::MissingField`] for an absent required field and
/// [`Error::Field`] for a known field with a wrong type or value: a
/// `cksum` that is not 64 lowercase hex characters, a `yanked` that is not
/// a bool, or a dependency field of the wrong type.
pub fn parse_index_file(text: &str) -> Result<Vec<CrateEntry>, Error> {
    let mut entries = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        entries.push(parse_line(line, index + 1)?);
    }
    Ok(entries)
}

/// Parse one `deps` item of an index line; `position` is its index in the
/// array, for the error, and `line_number` is 1-based.
fn parse_dep(
    item: &serde_json::Value,
    position: usize,
    line_number: usize,
) -> Result<CrateDep, Error> {
    let parent = format!("deps[{position}]");
    let dep = item
        .as_object()
        .ok_or_else(|| Error::wrong(line_number, parent.as_str(), "expected an object"))?;
    let dep_string = |field: &str| -> Result<String, Error> {
        let path = format!("{parent}.{field}");
        let Some(value) = dep.get(field) else {
            return Err(Error::missing(line_number, path));
        };
        value
            .as_str()
            .map(ToString::to_string)
            .ok_or_else(|| Error::wrong(line_number, path, "expected a string"))
    };
    let optional_path = format!("{parent}.optional");
    let Some(value) = dep.get("optional") else {
        return Err(Error::missing(line_number, optional_path));
    };
    let optional = value
        .as_bool()
        .ok_or_else(|| Error::wrong(line_number, optional_path, "expected a bool"))?;
    // An absent or null kind is none; anything else must be a string.
    let kind: Option<String> = dep
        .get("kind")
        .filter(|value| !value.is_null())
        .map(|value| {
            let path = format!("{parent}.kind");
            value
                .as_str()
                .map(ToString::to_string)
                .ok_or_else(|| Error::wrong(line_number, path, "expected a string"))
        })
        .transpose()?;
    // An absent or null `package` or `target` is none.
    let optional_string = |field: &str| -> Result<Option<String>, Error> {
        match dep.get(field) {
            None => Ok(None),
            Some(value) if value.is_null() => Ok(None),
            Some(value) => {
                let path = format!("{parent}.{field}");
                value
                    .as_str()
                    .map(|text| Some(text.to_string()))
                    .ok_or_else(|| Error::wrong(line_number, path, "expected a string"))
            }
        }
    };
    Ok(CrateDep {
        name: dep_string("name")?,
        req: dep_string("req")?,
        optional,
        kind,
        package: optional_string("package")?,
        target: optional_string("target")?,
    })
}

/// Parse one index line; `line_number` is 1-based, for the error.
fn parse_line(line: &str, line_number: usize) -> Result<CrateEntry, Error> {
    let value = cjson::from_cjson(line).map_err(|error| Error::Json {
        line: line_number,
        error,
    })?;
    let object = value
        .as_object()
        .ok_or(Error::NotAnObject { line: line_number })?;
    let string = |field: &str| -> Result<String, Error> {
        let Some(value) = object.get(field) else {
            return Err(Error::missing(line_number, field));
        };
        value
            .as_str()
            .map(ToString::to_string)
            .ok_or_else(|| Error::wrong(line_number, field, "expected a string"))
    };
    let name = string("name")?;
    let version = string("vers")?;
    let checksum = string("cksum")?;
    if Hash::from_hex(&checksum).is_err() {
        return Err(Error::wrong(
            line_number,
            "cksum",
            "expected 64 lowercase hex characters",
        ));
    }
    let Some(value) = object.get("yanked") else {
        return Err(Error::missing(line_number, "yanked"));
    };
    let yanked = value
        .as_bool()
        .ok_or_else(|| Error::wrong(line_number, "yanked", "expected a bool"))?;
    let Some(value) = object.get("deps") else {
        return Err(Error::missing(line_number, "deps"));
    };
    let items = value
        .as_array()
        .ok_or_else(|| Error::wrong(line_number, "deps", "expected an array"))?;
    let deps = items
        .iter()
        .enumerate()
        .map(|(position, item)| parse_dep(item, position, line_number))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(CrateEntry {
        name,
        version,
        checksum,
        yanked,
        deps,
    })
}

// ---------------------------------------------------------------------------
// names, versions, index paths and crate URLs
// ---------------------------------------------------------------------------

/// Whether `name` is a crate name the sparse-index layout can carry.
///
/// 1 to 64 ASCII alphanumerics, `-` and `_`.
#[must_use]
pub fn is_valid_crate_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Whether `text` is a version string a `.crate` URL can carry.
///
/// 1 to 64 ASCII characters, none of them `/`, `\`, whitespace or a
/// control character, and not `.` or `..`: the version becomes the last
/// segment of a snapshot path, where a `/` would add a tree level and
/// `..` is forbidden (protocol §3.2).
#[must_use]
pub fn is_valid_version(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_VERSION_LEN
        && text.bytes().all(|byte| {
            byte.is_ascii()
                && !byte.is_ascii_whitespace()
                && !byte.is_ascii_control()
                && byte != b'/'
                && byte != b'\\'
        })
        && text != "."
        && text != ".."
}

/// The sparse-index path of a crate, below the index host.
///
/// One character: `1/<name>`. Two: `2/<name>`. Three: `3/<first>` and the
/// name. Four or more: the first two characters, the next two and the
/// name, e.g. `se/rd/serde`.
///
/// # Errors
/// Returns [`Error::InvalidCrateName`] when [`is_valid_crate_name`] says
/// no.
pub fn index_path(name: &str) -> Result<String, Error> {
    if !is_valid_crate_name(name) {
        return Err(Error::InvalidCrateName(name.to_string()));
    }
    // A valid name is ASCII, so these slices are character boundaries.
    let path = match name.len() {
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => format!("3/{}/{name}", &name[..1]),
        _ => format!("{}/{}/{name}", &name[..2], &name[2..4]),
    };
    Ok(path)
}

/// The URL a `.crate` file is fetched from, and below which it is served.
///
/// It is the URL Cargo asks for: the published `config.json` has
/// `"dl": "https://static.crates.io/crates"`, with no `{crate}` marker, so
/// Cargo appends `/<name>/<version>/download` (Cargo's registry
/// documentation, "Index format"). `base_url` is used as given, apart
/// from a trailing `/`, which is dropped: [`DEFAULT_BASE_URL`] gives
/// `https://static.crates.io/crates/<name>/<version>/download`.
///
/// # Errors
/// Returns [`Error::InvalidVersion`] when [`is_valid_version`] says no,
/// and [`Error::NotAnHttpsUrl`] when `base_url` is not `https` with a
/// plain host name: both the version and the host of `base_url` become
/// path segments of the file's snapshot path.
pub fn crate_url(name: &str, version: &str, base_url: &str) -> Result<String, Error> {
    if !is_valid_version(version) {
        return Err(Error::InvalidVersion(version.to_string()));
    }
    base_url_host(base_url)?;
    let base_url = base_url.trim_end_matches('/');
    Ok(format!("{base_url}/crates/{name}/{version}/download"))
}

/// Check a base URL for the `.crate` downloads, and return its host.
///
/// The host is the first segment of every `.crate` path in the snapshot,
/// so it has to be a plain lower-case DNS name, one of `[a-z0-9.-]`. A
/// colon, and so a port or a user name, marks the authority a snapshot
/// path has no place for: its first segment is a host name only (protocol
/// §3.2, §3.3).
///
/// The configuration checks the `base_url` of a `cargo` repository with
/// this, so a bad one is refused when the file is read, not when a snapshot
/// is planned.
///
/// # Errors
/// Returns [`Error::NotAnHttpsUrl`] unless `base_url` starts with
/// `https://` and names such a host.
pub fn base_url_host(base_url: &str) -> Result<&str, Error> {
    let rest = base_url
        .strip_prefix("https://")
        .ok_or_else(|| Error::NotAnHttpsUrl(base_url.to_string()))?;
    let host = rest.split_once('/').map_or(rest, |(host, _)| host);
    let plain = !host.is_empty()
        && host.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'.' || byte == b'-'
        });
    if !plain {
        return Err(Error::NotAnHttpsUrl(base_url.to_string()));
    }
    Ok(host)
}

/// A snapshot path from a URL: the URL without its scheme (protocol §3.3).
///
/// # Errors
/// Returns [`Error::NotAnHttpsUrl`] unless `url` starts with `https://`
/// and names a host. A snapshot path may not contain a colon, so a URL
/// with another scheme, or none, is rejected rather than mangled.
fn url_without_scheme(url: &str) -> Result<String, Error> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| Error::NotAnHttpsUrl(url.to_string()))?;
    let host = rest.split_once('/').map_or(rest, |(host, _)| host);
    if host.is_empty() {
        return Err(Error::NotAnHttpsUrl(url.to_string()));
    }
    Ok(rest.to_string())
}

// ---------------------------------------------------------------------------
// snapshot plan
// ---------------------------------------------------------------------------

/// One raw file a snapshot carries (protocol §3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotFile {
    /// The path in the snapshot tree, starting with the host name.
    pub path: String,
    /// The SHA-256 the content must have, when it is known before the
    /// fetch: a `.crate` file's is its index `cksum`.
    pub sha256: Option<String>,
    /// The byte length, when it is known before the fetch: the
    /// `.agm-names` leaf's. The sparse index gives no sizes, so this is
    /// `None` for the other files.
    pub size: Option<u64>,
}

/// The raw files of one crates.io snapshot and its `.agm-names` content
/// (protocol §3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotPlan {
    /// The files.
    pub files: Vec<SnapshotFile>,
    /// Every crate name in the plan, sorted and unique, one per line.
    pub names: Vec<String>,
}

/// The bytes of the `.agm-names` leaf (protocol §3.3).
///
/// Every name as UTF-8, one per line, sorted by bytes, with a final `\n`.
/// A duplicate name is dropped; an empty list gives no bytes.
/// [`SnapshotPlan::names`] is already such a list, so
/// `names_bytes(&plan.names)` is the content that
/// `index.crates.io/.agm-names` has.
#[must_use]
pub fn names_bytes(names: &[String]) -> Vec<u8> {
    let mut sorted: Vec<&str> = names.iter().map(String::as_str).collect();
    sorted.sort_unstable_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
    sorted.dedup();
    let mut bytes = Vec::with_capacity(sorted.iter().map(|name| name.len() + 1).sum());
    for name in sorted {
        bytes.extend_from_slice(name.as_bytes());
        bytes.push(b'\n');
    }
    bytes
}

/// Plan the raw files of one crates.io snapshot (protocol §3.3).
///
/// The name list `.agm-names`, `config.json`, one index file per crate,
/// then one `.crate` file per version that is not yanked, plus a yanked
/// version `pinned` names: each group sorted by path.
/// [`SnapshotPlan::names`] holds the crate names that [`names_bytes`] turns
/// into the `.agm-names` content.
///
/// A path is the file's URL without its scheme. `.agm-names`, `config.json`
/// and the index files are below `index.crates.io`, and the `.crate` files
/// below the host of `base_url`: with [`DEFAULT_BASE_URL`] that is
/// `static.crates.io`, and a base URL of one's own moves them to its host.
///
/// A version is mirrored when it is not yanked, or when `pinned` names it:
/// a `Cargo.lock` may pin a yanked version, and Cargo then installs it
/// (DESIGN §7.3). `pinned` holds `(name, version)` pairs, and a pair the
/// index does not list changes nothing here.
///
/// `.agm-names` is the only file whose hash and length are known before
/// the fetch. A `.crate` file's hash is its index `cksum`, and
/// [`SnapshotFile::size`] is `None` for it; the index files and
/// `config.json` have neither, because the sparse index gives no sizes.
///
/// A crate whose name the sparse-index layout cannot carry (see
/// [`index_path`]) is left out entirely, because it has no path in the
/// tree.
///
/// # Errors
/// Returns [`Error::InvalidVersion`] for a version [`is_valid_version`]
/// rejects, and [`Error::NotAnHttpsUrl`] when `base_url` is not `https`
/// with a plain host name: neither `.crate` URL gives a path a snapshot
/// tree can carry then.
pub fn plan_snapshot(
    crates: &[CrateEntry],
    pinned: &BTreeSet<(String, String)>,
    base_url: &str,
) -> Result<SnapshotPlan, Error> {
    base_url_host(base_url)?;
    let mut names: BTreeSet<String> = BTreeSet::new();
    let mut index_paths: BTreeSet<String> = BTreeSet::new();
    // Path to checksum: a version in the input twice keeps the first
    // checksum, as the index has one line per version.
    let mut crate_files: BTreeMap<String, String> = BTreeMap::new();
    for entry in crates {
        let Ok(layout) = index_path(&entry.name) else {
            continue;
        };
        names.insert(entry.name.clone());
        index_paths.insert(format!("{INDEX_HOST}/{layout}"));
        if entry.yanked && !pinned.contains(&(entry.name.clone(), entry.version.clone())) {
            continue;
        }
        let url = crate_url(&entry.name, &entry.version, base_url)?;
        let path = url_without_scheme(&url)?;
        crate_files.entry(path).or_insert(entry.checksum.clone());
    }
    let names: Vec<String> = names.into_iter().collect();
    let names_leaf = names_bytes(&names);
    let mut files = Vec::with_capacity(2 + index_paths.len() + crate_files.len());
    files.push(SnapshotFile {
        path: format!("{INDEX_HOST}/{NAMES_FILE}"),
        sha256: Some(Hash::of(&names_leaf).to_hex()),
        size: Some(names_leaf.len() as u64),
    });
    files.push(SnapshotFile {
        path: format!("{INDEX_HOST}/{CONFIG_FILE}"),
        sha256: None,
        size: None,
    });
    files.extend(index_paths.into_iter().map(|path| SnapshotFile {
        path,
        sha256: None,
        size: None,
    }));
    files.extend(
        crate_files
            .into_iter()
            .map(|(path, checksum)| SnapshotFile {
                path,
                sha256: Some(checksum),
                size: None,
            }),
    );
    Ok(SnapshotPlan { files, names })
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// A checksum of the given bytes' hash, as the index writes it.
    fn checksum(tag: &str) -> String {
        Hash::of(tag.as_bytes()).to_hex()
    }

    /// An index line with the fields the upstream index has, plus the
    /// ones this crate ignores.
    fn entry_line(name: &str, version: &str, checksum: &str, yanked: bool, deps: &str) -> String {
        format!(
            "{{\"name\":\"{name}\",\"vers\":\"{version}\",\"deps\":{deps},\"cksum\":\"{checksum}\",\"features\":{{\"std\":[]}},\"yanked\":{yanked},\"links\":null,\"v\":2,\"rust_version\":\"1.70\"}}"
        )
    }

    fn entry(name: &str, version: &str, yanked: bool, deps: Vec<CrateDep>) -> CrateEntry {
        CrateEntry {
            name: name.to_string(),
            version: version.to_string(),
            checksum: checksum(&format!("{name}-{version}")),
            yanked,
            deps,
        }
    }

    /// No pins: no `Cargo.lock` constraint on the plan.
    fn no_pins() -> BTreeSet<(String, String)> {
        BTreeSet::new()
    }

    /// One pin of `name` at `version`.
    fn pin(name: &str, version: &str) -> BTreeSet<(String, String)> {
        [(name.to_string(), version.to_string())]
            .into_iter()
            .collect()
    }

    // -----------------------------------------------------------------
    // the real upstream fixtures (A1, tests/fixtures/cargo)
    // -----------------------------------------------------------------

    /// The real fixture files fetched by hand, from `tests/fixtures/cargo`.
    fn fixture(name: &str) -> String {
        let path = format!(
            "{}/../../tests/fixtures/cargo/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"))
    }

    /// The index files of the fixtures, each with the crate it holds.
    const FIXTURES: [(&str, &str); 5] = [
        ("serde.json", "serde"),
        ("tokio.json", "tokio"),
        ("syn.json", "syn"),
        ("cc.json", "cc"),
        ("openssl.json", "openssl"),
    ];

    #[test]
    fn the_real_index_files_parse() {
        for (file, name) in FIXTURES {
            let text = fixture(file);
            let entries = parse_index_file(&text).unwrap_or_else(|e| panic!("{file}: {e}"));
            assert!(!entries.is_empty(), "{file}: no entries");
            for entry in &entries {
                assert_eq!(entry.name, name, "{file}: {:?}", entry.version);
                assert!(
                    is_valid_version(&entry.version),
                    "{file}: {:?}",
                    entry.version
                );
            }
            // Every fixture carries a yanked version, which the plan must
            // leave out without a pin.
            assert!(
                text.contains("\"yanked\":true"),
                "{file}: no yanked version"
            );
        }
    }

    #[test]
    fn a_features_v2_line_is_in_the_fixtures_that_have_one() {
        // cc, syn and tokio carry `features2` with `dep:` entries, which
        // the planner ignores here and A4 reads.
        for file in ["cc.json", "syn.json", "tokio.json"] {
            let text = fixture(file);
            assert!(text.contains("\"features2\""), "{file}: no features2");
            assert!(text.contains("\"dep:"), "{file}: no `dep:` feature");
        }
        // serde has none: it is the older shape A4 must keep working.
        assert!(!fixture("serde.json").contains("\"features2\""));
    }

    #[test]
    fn a_renamed_dependency_and_target_dependencies_are_in_the_fixture() {
        // A4 reads `package` and `target`; A1 keeps the file that has them.
        let text = fixture("openssl.json");
        assert!(
            text.contains("\"package\":\"openssl-sys\""),
            "no renamed dep"
        );
        assert!(text.contains("\"target\":"), "no target-specific dep");
        let entries = parse_index_file(&text).expect("openssl parses");
        assert!(
            entries
                .iter()
                .any(|entry| entry.deps.iter().any(|dep| dep.optional)),
            "no optional dependency"
        );
    }

    #[test]
    fn the_real_index_files_plan_a_snapshot() {
        for (file, name) in FIXTURES {
            let entries = parse_index_file(&fixture(file)).expect("parses");
            let layout = index_path(name).expect("a valid name");
            let plan = plan_snapshot(&entries, &no_pins(), DEFAULT_BASE_URL).expect("plans");
            assert_eq!(plan.names, vec![name.to_string()], "{file}");
            let paths: BTreeSet<&str> = plan.files.iter().map(|f| f.path.as_str()).collect();
            assert!(
                paths.contains(format!("index.crates.io/{NAMES_FILE}").as_str()),
                "{file}: no name list"
            );
            assert!(
                paths.contains(format!("index.crates.io/{CONFIG_FILE}").as_str()),
                "{file}: no config.json"
            );
            assert!(
                paths.contains(format!("index.crates.io/{layout}").as_str()),
                "{file}: no index file"
            );
            // Every unyanked version is a `.crate` file with its checksum.
            let crates = plan
                .files
                .iter()
                .filter(|f| f.path.starts_with("static.crates.io/"))
                .count();
            let wanted = entries.iter().filter(|entry| !entry.yanked).count();
            assert_eq!(crates, wanted, "{file}: wrong .crate count");
            assert!(
                plan.files
                    .iter()
                    .filter(|f| f.path.starts_with("static.crates.io/"))
                    .all(|f| f.sha256.is_some()),
                "{file}: a .crate without its checksum"
            );
            // No yanked version without a pin.
            for entry in entries.iter().filter(|entry| entry.yanked) {
                let path = format!(
                    "static.crates.io/crates/{}/{}/download",
                    entry.name, entry.version
                );
                assert!(!paths.contains(path.as_str()), "{file}: yanked {path}");
            }
        }
    }

    #[test]
    fn a_yanked_version_of_the_real_fixture_comes_back_when_pinned() {
        let entries = parse_index_file(&fixture("serde.json")).expect("parses");
        let yanked = entries
            .iter()
            .find(|entry| entry.yanked)
            .expect("serde has a yanked version");
        let path = format!(
            "static.crates.io/crates/{}/{}/download",
            yanked.name, yanked.version
        );
        let plain = plan_snapshot(&entries, &no_pins(), DEFAULT_BASE_URL).expect("plans");
        assert!(plain.files.iter().all(|file| file.path != path));
        let pinned = plan_snapshot(
            &entries,
            &pin(&yanked.name, &yanked.version),
            DEFAULT_BASE_URL,
        )
        .expect("plans");
        let file = pinned
            .files
            .iter()
            .find(|file| file.path == path)
            .unwrap_or_else(|| panic!("pinned yanked {path} is missing"));
        assert_eq!(file.sha256.as_deref(), Some(yanked.checksum.as_str()));
    }

    #[test]
    fn the_real_lockfiles_give_the_expected_entries() {
        // A3: formats 3 and 4, crates.io packages as exact entries, the
        // workspace's own crates reported and not followed.
        struct Case {
            file: &'static str,
            format: u64,
            crates: usize,
            expected: &'static [(&'static str, &'static str)],
        }
        let cases = [
            Case {
                file: "Cargo.lock.v3",
                format: 3,
                crates: 56,
                expected: &[
                    ("aho-corasick", "0.7.18"),
                    ("clap", "2.33.3"),
                    ("regex", "1.5.4"),
                    ("serde", "1.0.126"),
                ],
            },
            Case {
                file: "Cargo.lock.v4",
                format: 4,
                crates: 54,
                expected: &[
                    ("aho-corasick", "1.1.5"),
                    ("memchr", "2.8.3"),
                    ("regex", "1.13.2"),
                    ("serde", "1.0.229"),
                ],
            },
        ];
        for Case {
            file,
            format,
            crates,
            expected,
        } in cases
        {
            let parsed = parse_lockfile(&fixture(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
            assert_eq!(parsed.format, format, "{file}");
            assert_eq!(parsed.crates.len(), crates, "{file}");
            // ripgrep's lockfiles name ten path crates (its own workspace
            // members), and no git or other-registry package.
            assert_eq!(parsed.other.len(), 10, "{file}");
            assert!(
                parsed
                    .other
                    .iter()
                    .all(|package| package.kind == OtherKind::Local),
                "{file}: {:?}",
                parsed.other
            );
            assert!(
                parsed.other.iter().any(|package| package.name == "ripgrep"),
                "{file}: the workspace crate is reported"
            );
            assert!(
                !parsed
                    .crates
                    .iter()
                    .any(|package| package.name == "ripgrep"),
                "{file}: a path crate is not mirrored"
            );
            let pairs: BTreeSet<(&str, &str)> = parsed
                .crates
                .iter()
                .map(|package| (package.name.as_str(), package.version.as_str()))
                .collect();
            for pair in expected {
                assert!(pairs.contains(pair), "{file}: {pair:?}");
            }
            assert!(
                parsed
                    .crates
                    .iter()
                    .all(|package| Hash::from_hex(&package.checksum).is_ok()),
                "{file}: every crates.io entry carries its checksum"
            );
        }
    }

    #[test]
    fn the_config_file_is_a_structural_leaf() {
        let text = fixture("config.json");
        let value = cjson::from_cjson(&text).expect("config.json is CJSON");
        let object = value.as_object().expect("an object");
        assert!(object.contains_key("dl"), "no download base");
        assert!(object.contains_key("api"), "no API base");
    }

    #[test]
    fn the_real_lockfiles_are_kept_for_cargo_lock() {
        // A3 reads them; A1 keeps the formats they exercise.
        for (file, version) in [("Cargo.lock.v3", 3), ("Cargo.lock.v4", 4)] {
            let text = fixture(file);
            assert!(
                text.contains(&format!("version = {version}\n")),
                "{file}: not format {version}"
            );
            assert!(
                text.contains("source = \"registry+https://github.com/rust-lang/crates.io-index\""),
                "{file}: no crates.io source"
            );
        }
    }

    #[test]
    fn index_path_follows_the_sparse_index_layout() {
        assert_eq!(index_path("a"), Ok("1/a".to_string()));
        assert_eq!(index_path("ab"), Ok("2/ab".to_string()));
        assert_eq!(index_path("abc"), Ok("3/a/abc".to_string()));
        // Exactly four characters still take the two-and-two layout.
        assert_eq!(index_path("serd"), Ok("se/rd/serd".to_string()));
        assert_eq!(index_path("serde"), Ok("se/rd/serde".to_string()));
        assert_eq!(
            index_path("some-long-crate-name"),
            Ok("so/me/some-long-crate-name".to_string())
        );
    }

    #[test]
    fn index_path_rejects_a_name_the_layout_has_no_place_for() {
        assert!(matches!(index_path(""), Err(Error::InvalidCrateName(_))));
        assert!(matches!(
            index_path("with/slash"),
            Err(Error::InvalidCrateName(_))
        ));
        assert!(matches!(
            index_path("wíth-accent"),
            Err(Error::InvalidCrateName(_))
        ));
    }

    #[test]
    fn crate_names_are_one_to_sixty_four_ascii_characters() {
        assert!(is_valid_crate_name("a"));
        assert!(is_valid_crate_name("serde_json-2"));
        assert!(is_valid_crate_name("A-Z_09"));
        assert!(is_valid_crate_name(&"a".repeat(64)));
        assert!(!is_valid_crate_name(""));
        assert!(!is_valid_crate_name(&"a".repeat(65)));
        assert!(!is_valid_crate_name("with space"));
        assert!(!is_valid_crate_name("with.dot"));
        assert!(!is_valid_crate_name("wíth-accent"));
    }

    #[test]
    fn versions_are_one_to_sixty_four_ascii_characters_with_no_slash() {
        assert!(is_valid_version("1.0.0"));
        assert!(is_valid_version("1.0.0-alpha.1+build.5"));
        assert!(is_valid_version("v1_2"));
        assert!(is_valid_version(&"1".repeat(64)));
        assert!(!is_valid_version(""));
        assert!(!is_valid_version(&"1".repeat(65)));
        // A `/` adds a tree level, `..` is a forbidden segment.
        assert!(!is_valid_version("1.0.0/x"));
        assert!(!is_valid_version("1.0.0/../../x"));
        assert!(!is_valid_version(".."));
        assert!(!is_valid_version("."));
        assert!(!is_valid_version("1.0.0\\x"));
        assert!(!is_valid_version("1.0.0 x"));
        assert!(!is_valid_version("1.0.0\tx"));
        assert!(!is_valid_version("1.0.0\nx"));
        assert!(!is_valid_version("1.0.0\u{7f}"));
        assert!(!is_valid_version("1.0.0-é"));
    }

    #[test]
    fn crate_url_uses_the_base_url() {
        assert_eq!(
            crate_url("serde", "1.0.0", DEFAULT_BASE_URL),
            Ok("https://static.crates.io/crates/serde/1.0.0/download".to_string())
        );
        assert_eq!(
            crate_url("serde", "1.0.0", "https://mirror.example/crates/"),
            Ok("https://mirror.example/crates/crates/serde/1.0.0/download".to_string())
        );
    }

    #[test]
    fn crate_url_rejects_a_version_without_a_place_in_the_tree() {
        for version in ["1.0.0/x", "1.0.0/../../x", "..", "1.0.0 x"] {
            assert!(
                matches!(
                    crate_url("serde", version, DEFAULT_BASE_URL),
                    Err(Error::InvalidVersion(_))
                ),
                "accepted version {version:?}"
            );
        }
    }

    #[test]
    fn crate_url_rejects_a_base_url_with_a_port_or_another_scheme() {
        for base_url in [
            "https://static.crates.io:8443",
            "https://mirror.example:443/crates",
            "http://static.crates.io",
            "static.crates.io",
            "https://Mirror.Example",
            "https://mirror_example",
            "https://",
        ] {
            assert!(
                matches!(
                    crate_url("serde", "1.0.0", base_url),
                    Err(Error::NotAnHttpsUrl(_))
                ),
                "accepted base URL {base_url:?}"
            );
        }
    }

    #[test]
    fn parses_a_two_line_index_with_a_dependency_and_a_yanked_version() {
        let first = checksum("serde-1.0.0");
        let second = checksum("serde-0.9.0");
        let deps = "[{\"name\":\"serde_derive\",\"req\":\"^1.0\",\"optional\":true,\"kind\":\"build\",\"default_features\":true,\"target\":null}]";
        let text = format!(
            "{}\n{}\n",
            entry_line("serde", "1.0.0", &first, false, deps),
            entry_line("serde", "0.9.0", &second, true, "[]"),
        );
        let entries = parse_index_file(&text).expect("the index parses");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "serde");
        assert_eq!(entries[0].version, "1.0.0");
        assert_eq!(entries[0].checksum, first);
        assert!(!entries[0].yanked);
        assert_eq!(
            entries[0].deps,
            vec![CrateDep {
                name: "serde_derive".to_string(),
                req: "^1.0".to_string(),
                optional: true,
                kind: Some("build".to_string()),
                package: None,
                target: None,
            }]
        );
        assert_eq!(entries[1].version, "0.9.0");
        assert_eq!(entries[1].checksum, second);
        assert!(entries[1].yanked);
        assert_eq!(entries[1].deps, Vec::new());
    }

    #[test]
    fn a_dependency_without_a_kind_has_none() {
        let line = entry_line(
            "serde",
            "1.0.0",
            &checksum("serde-1.0.0"),
            false,
            "[{\"name\":\"serde_derive\",\"req\":\"^1.0\",\"optional\":false,\"kind\":null}]",
        );
        let entries = parse_index_file(&line).expect("the index parses");
        assert_eq!(entries[0].deps[0].kind, None);
        assert!(!entries[0].deps[0].optional);
    }

    #[test]
    fn parses_a_file_whose_lines_end_with_a_newline() {
        let line = entry_line("a", "1.0.0", &checksum("a-1.0.0"), false, "[]");
        let entries = parse_index_file(&format!("{line}\n")).expect("the index parses");
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn rejects_a_truncated_line() {
        let full = entry_line("a", "1.0.0", &checksum("a-1.0.0"), false, "[]");
        let truncated = &full[..full.len() / 2];
        assert!(matches!(
            parse_index_file(truncated),
            Err(Error::Json { line: 1, .. })
        ));
    }

    #[test]
    fn a_bad_line_reports_its_number() {
        let line = entry_line("a", "1.0.0", &checksum("a-1.0.0"), false, "[]");
        let text = format!("{line}\n{{\"name\":\"b\"\n");
        assert!(matches!(
            parse_index_file(&text),
            Err(Error::Json { line: 2, .. })
        ));
    }

    #[test]
    fn rejects_a_checksum_that_is_not_64_lowercase_hex() {
        let good = checksum("a-1.0.0");
        let upper = good.to_uppercase();
        let short = &good[..63];
        let non_hex = "z".repeat(64);
        for bad in [upper.as_str(), short, non_hex.as_str()] {
            let line = entry_line("a", "1.0.0", bad, false, "[]");
            assert!(
                matches!(
                    parse_index_file(&line),
                    Err(Error::Field { field, .. }) if field == "cksum"
                ),
                "accepted checksum {bad:?}"
            );
        }
    }

    #[test]
    fn rejects_a_line_that_is_not_an_object() {
        assert!(matches!(
            parse_index_file("[]"),
            Err(Error::NotAnObject { line: 1 })
        ));
        assert!(matches!(
            parse_index_file("\"an entry\""),
            Err(Error::NotAnObject { line: 1 })
        ));
    }

    #[test]
    fn rejects_a_missing_field() {
        let hash = checksum("a-1.0.0");
        let without_yanked = format!(
            "{{\"name\":\"a\",\"vers\":\"1.0.0\",\"deps\":[],\"cksum\":\"{hash}\",\"v\":2}}"
        );
        assert!(matches!(
            parse_index_file(&without_yanked),
            Err(Error::MissingField { field, .. }) if field == "yanked"
        ));
        let without_deps =
            format!("{{\"name\":\"a\",\"vers\":\"1.0.0\",\"cksum\":\"{hash}\",\"yanked\":false}}");
        assert!(matches!(
            parse_index_file(&without_deps),
            Err(Error::MissingField { field, .. }) if field == "deps"
        ));
    }

    #[test]
    fn rejects_a_yanked_that_is_not_a_bool() {
        let line = format!(
            "{{\"name\":\"a\",\"vers\":\"1.0.0\",\"deps\":[],\"cksum\":\"{}\",\"yanked\":\"no\"}}",
            checksum("a-1.0.0")
        );
        assert!(matches!(
            parse_index_file(&line),
            Err(Error::Field { field, what, .. })
                if field == "yanked" && what == "expected a bool"
        ));
    }

    #[test]
    fn rejects_a_malformed_dependency() {
        let line = entry_line(
            "a",
            "1.0.0",
            &checksum("a-1.0.0"),
            false,
            "[{\"name\":\"b\",\"req\":\"^1\",\"kind\":null}]",
        );
        assert!(matches!(
            parse_index_file(&line),
            Err(Error::MissingField { field, .. }) if field == "deps[0].optional"
        ));
        let line = entry_line(
            "a",
            "1.0.0",
            &checksum("a-1.0.0"),
            false,
            "[{\"name\":\"b\",\"req\":\"^1\",\"optional\":false,\"kind\":7}]",
        );
        assert!(matches!(
            parse_index_file(&line),
            Err(Error::Field { field, .. }) if field == "deps[0].kind"
        ));
    }

    #[test]
    fn plan_snapshot_lists_the_names_config_the_index_and_the_crate_files() {
        let serde_old = entry("serde", "0.9.0", true, vec![]);
        let serde = entry("serde", "1.0.0", false, vec![]);
        let short = entry("ab", "1.0.0", false, vec![]);
        let plan = plan_snapshot(&[serde_old, serde, short], &no_pins(), DEFAULT_BASE_URL)
            .expect("the plan builds");
        let paths: Vec<&str> = plan.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "index.crates.io/.agm-names",
                "index.crates.io/config.json",
                "index.crates.io/2/ab",
                "index.crates.io/se/rd/serde",
                "static.crates.io/crates/ab/1.0.0/download",
                "static.crates.io/crates/serde/1.0.0/download",
            ]
        );
        // The yanked 0.9.0 is in no file, but its crate is in the index.
        assert!(
            !paths
                .iter()
                .any(|path| path.ends_with("serde/0.9.0/download"))
        );
        assert_eq!(plan.names, vec!["ab".to_string(), "serde".to_string()]);
    }

    #[test]
    fn the_plan_carries_the_names_leaf_with_its_hash_and_size() {
        let plan = plan_snapshot(
            &[
                entry("serde", "1.0.0", false, vec![]),
                entry("ab", "1.0.0", false, vec![]),
            ],
            &no_pins(),
            DEFAULT_BASE_URL,
        )
        .expect("the plan builds");
        let names_file = plan
            .files
            .iter()
            .find(|file| file.path == "index.crates.io/.agm-names")
            .expect("the plan has the name list");
        assert_eq!(names_file.sha256, Some(checksum("ab\nserde\n")));
        assert_eq!(names_file.size, Some(9));
        assert_eq!(names_file.size, Some(names_bytes(&plan.names).len() as u64));
    }

    #[test]
    fn plan_snapshot_keeps_the_known_checksums_only() {
        let serde = entry("serde", "1.0.0", false, vec![]);
        let plan = plan_snapshot(std::slice::from_ref(&serde), &no_pins(), DEFAULT_BASE_URL)
            .expect("the plan builds");
        let config = plan
            .files
            .iter()
            .find(|file| file.path == "index.crates.io/config.json")
            .expect("the plan has config.json");
        assert_eq!(config.sha256, None);
        assert_eq!(config.size, None);
        let crate_file = plan
            .files
            .iter()
            .find(|file| {
                file.path.starts_with("static.crates.io/") && file.path.ends_with("/download")
            })
            .expect("the plan has a crate file");
        assert_eq!(crate_file.sha256, Some(serde.checksum.clone()));
        assert_eq!(crate_file.size, None);
    }

    #[test]
    fn plan_snapshot_follows_the_host_of_a_custom_base_url() {
        let plan = plan_snapshot(
            &[entry("serde", "1.0.0", false, vec![])],
            &no_pins(),
            "https://mirror.example/crates",
        )
        .expect("the plan builds");
        let crate_paths: Vec<&str> = plan
            .files
            .iter()
            .map(|file| file.path.as_str())
            .filter(|path| !path.starts_with("index.crates.io/"))
            .collect();
        assert_eq!(
            crate_paths,
            vec!["mirror.example/crates/crates/serde/1.0.0/download"]
        );
    }

    #[test]
    fn plan_snapshot_deduplicates_versions_and_sorts_names() {
        let plan = plan_snapshot(
            &[
                entry("serde", "1.0.0", false, vec![]),
                entry("serde", "1.0.0", false, vec![]),
                entry("ab", "1.0.0", false, vec![]),
            ],
            &no_pins(),
            DEFAULT_BASE_URL,
        )
        .expect("the plan builds");
        assert_eq!(plan.names, vec!["ab".to_string(), "serde".to_string()]);
        let crate_files = plan
            .files
            .iter()
            .filter(|file| {
                file.path.starts_with("static.crates.io/") && file.path.ends_with("/download")
            })
            .count();
        assert_eq!(crate_files, 2);
        assert_eq!(plan.files.len(), 6);
    }

    #[test]
    fn plan_snapshot_rejects_a_version_without_a_place_in_the_tree() {
        let bad = entry("serde", "1.0.0/../../x", false, vec![]);
        assert!(matches!(
            plan_snapshot(&[bad], &no_pins(), DEFAULT_BASE_URL),
            Err(Error::InvalidVersion(_))
        ));
    }

    #[test]
    fn plan_snapshot_rejects_a_base_url_with_a_port() {
        assert!(matches!(
            plan_snapshot(&[], &no_pins(), "https://static.crates.io:8443"),
            Err(Error::NotAnHttpsUrl(_))
        ));
    }

    #[test]
    fn plan_snapshot_mirrors_a_yanked_version_only_when_it_is_pinned() {
        let yanked = entry("serde", "0.9.0", true, vec![]);
        let pinned = plan_snapshot(
            std::slice::from_ref(&yanked),
            &pin("serde", "0.9.0"),
            DEFAULT_BASE_URL,
        )
        .expect("the plan builds");
        assert!(
            pinned
                .files
                .iter()
                .any(|file| file.path == "static.crates.io/crates/serde/0.9.0/download"),
            "a pinned yanked version has no `.crate` file"
        );
        let unpinned = plan_snapshot(std::slice::from_ref(&yanked), &no_pins(), DEFAULT_BASE_URL)
            .expect("the plan builds");
        assert!(
            !unpinned
                .files
                .iter()
                .any(|file| file.path == "static.crates.io/crates/serde/0.9.0/download"),
            "an unpinned yanked version has a `.crate` file"
        );
        // The pin of another version does not bring the yanked one back.
        let other = plan_snapshot(
            std::slice::from_ref(&yanked),
            &pin("serde", "1.0.0"),
            DEFAULT_BASE_URL,
        )
        .expect("the plan builds");
        assert!(
            !other
                .files
                .iter()
                .any(|file| file.path.ends_with("serde/0.9.0/download"))
        );
    }

    #[test]
    fn names_bytes_are_sorted_one_per_line_with_a_final_newline() {
        assert_eq!(
            names_bytes(&["ab".to_string(), "serde".to_string()]),
            b"ab\nserde\n"
        );
        // Unsorted input and a duplicate give the same bytes.
        assert_eq!(
            names_bytes(&["serde".to_string(), "ab".to_string(), "ab".to_string(),]),
            b"ab\nserde\n"
        );
        assert_eq!(names_bytes(&[]), b"");
        assert_eq!(names_bytes(&["ab".to_string()]), b"ab\n");
    }

    #[test]
    fn url_without_scheme_keeps_the_host_and_path() {
        assert_eq!(
            url_without_scheme("https://static.crates.io/crates/serde/1.0.0/download"),
            Ok("static.crates.io/crates/serde/1.0.0/download".to_string())
        );
        assert_eq!(
            url_without_scheme("https://mirror.example/crates/crates/serde/1.0.0/download"),
            Ok("mirror.example/crates/crates/serde/1.0.0/download".to_string())
        );
    }

    #[test]
    fn url_without_scheme_rejects_a_url_without_https_and_a_host() {
        for url in [
            "http://static.crates.io/crates/a/1.0.0/download",
            "static.crates.io/crates/a/1.0.0/download",
            "https://",
            "https:///crates/a/1.0.0/download",
        ] {
            assert!(
                matches!(url_without_scheme(url), Err(Error::NotAnHttpsUrl(_))),
                "accepted {url:?}"
            );
        }
    }
}
