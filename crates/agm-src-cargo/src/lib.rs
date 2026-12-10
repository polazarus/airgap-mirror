//! crates.io source: sparse-index files to a snapshot plan (DESIGN §7.2,
//! §7.3; protocol §3.3).
//!
//! The crates.io sparse index holds one JSON object per line, one line per
//! published version; [`parse_index_file`] reads such a file into
//! [`CrateEntry`] values. [`plan_snapshot`] turns those entries into the
//! raw files a snapshot of a crates.io repository carries (protocol §3.3):
//! the upstream index file of every crate, `config.json`, and the `.crate`
//! file of every version that is not yanked.
//!
//! A snapshot path starts with the host the file is served from, because
//! the top level of a snapshot tree is the host name. There is no network
//! code here: fetching is the caller's part.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use agm_core::cjson;
use agm_core::store::Hash;

/// The host of the crates.io sparse index (protocol §3.3).
const INDEX_HOST: &str = "index.crates.io";

/// The sparse index's configuration file, which every snapshot carries.
const CONFIG_FILE: &str = "config.json";

/// The base URL of the `.crate` downloads, when the caller has no
/// override.
pub const DEFAULT_BASE_URL: &str = "https://static.crates.io";

/// The longest crate name, in bytes (crates.io).
const MAX_NAME_LEN: usize = 64;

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
    /// A URL that is not `https` with a host, so it has no snapshot path.
    NotAnHttpsUrl(String),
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
            Error::NotAnHttpsUrl(url) => write!(f, "not an https URL with a host: {url:?}"),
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
            | Error::NotAnHttpsUrl(_) => None,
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
    let mut deps = Vec::with_capacity(items.len());
    for (position, item) in items.iter().enumerate() {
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
        deps.push(CrateDep {
            name: dep_string("name")?,
            req: dep_string("req")?,
            optional,
            kind,
        });
    }
    Ok(CrateEntry {
        name,
        version,
        checksum,
        yanked,
        deps,
    })
}

// ---------------------------------------------------------------------------
// names, index paths and crate URLs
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

/// The URL a `.crate` file is fetched from.
///
/// `base_url` is used as given, apart from a trailing `/`, which is
/// dropped: [`DEFAULT_BASE_URL`] gives
/// `https://static.crates.io/crates/<name>/<name>-<version>.crate`.
#[must_use]
pub fn crate_url(name: &str, version: &str, base_url: &str) -> String {
    let base_url = base_url.trim_end_matches('/');
    format!("{base_url}/crates/{name}/{name}-{version}.crate")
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
    /// The byte length, when it is known before the fetch. The sparse
    /// index gives no sizes, so this is `None` here.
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

/// Plan the raw files of one crates.io snapshot (protocol §3.3).
///
/// One index file per crate, one `.crate` file per version that is not
/// yanked, and `config.json`: `config.json` first, then the index files,
/// then the `.crate` files, each group sorted by path. [`SnapshotPlan::names`]
/// holds the crate names for `.agm-names`.
///
/// A path is the file's URL without its scheme. The index files are below
/// `index.crates.io`, and the `.crate` files below the host of `base_url`:
/// with [`DEFAULT_BASE_URL`] that is `static.crates.io`, and a base URL of
/// one's own moves them to its host.
///
/// Only the `.crate` checksums are known before the fetch;
/// [`SnapshotFile::sha256`] is `None` for the index files and
/// `config.json`, and [`SnapshotFile::size`] is `None` throughout.
///
/// A crate whose name the sparse-index layout cannot carry (see
/// [`index_path`]) is left out entirely, and so is a `.crate` URL that
/// [`Error::NotAnHttpsUrl`] describes, because neither has a path in the
/// tree.
#[must_use]
pub fn plan_snapshot(crates: &[CrateEntry], base_url: &str) -> SnapshotPlan {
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
        if entry.yanked {
            continue;
        }
        let url = crate_url(&entry.name, &entry.version, base_url);
        let Ok(path) = url_without_scheme(&url) else {
            continue;
        };
        crate_files.entry(path).or_insert(entry.checksum.clone());
    }
    let mut files = Vec::with_capacity(1 + index_paths.len() + crate_files.len());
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
    SnapshotPlan {
        files,
        names: names.into_iter().collect(),
    }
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
    fn crate_url_uses_the_base_url() {
        assert_eq!(
            crate_url("serde", "1.0.0", DEFAULT_BASE_URL),
            "https://static.crates.io/crates/serde/serde-1.0.0.crate"
        );
        assert_eq!(
            crate_url("serde", "1.0.0", "https://mirror.example/crates/"),
            "https://mirror.example/crates/crates/serde/serde-1.0.0.crate"
        );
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
    fn plan_snapshot_lists_config_the_index_and_the_crate_files() {
        let serde_old = entry("serde", "0.9.0", true, vec![]);
        let serde = entry("serde", "1.0.0", false, vec![]);
        let short = entry("ab", "1.0.0", false, vec![]);
        let plan = plan_snapshot(&[serde_old, serde, short], DEFAULT_BASE_URL);
        let paths: Vec<&str> = plan.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "index.crates.io/config.json",
                "index.crates.io/2/ab",
                "index.crates.io/se/rd/serde",
                "static.crates.io/crates/ab/ab-1.0.0.crate",
                "static.crates.io/crates/serde/serde-1.0.0.crate",
            ]
        );
        // The yanked 0.9.0 is in no file, but its crate is in the index.
        assert!(!paths.iter().any(|path| path.ends_with("serde-0.9.0.crate")));
        assert_eq!(plan.names, vec!["ab".to_string(), "serde".to_string()]);
    }

    #[test]
    fn plan_snapshot_keeps_the_known_checksums_only() {
        let serde = entry("serde", "1.0.0", false, vec![]);
        let plan = plan_snapshot(std::slice::from_ref(&serde), DEFAULT_BASE_URL);
        let config = &plan.files[0];
        assert_eq!(config.sha256, None);
        assert_eq!(config.size, None);
        let crate_file = plan
            .files
            .iter()
            .find(|file| {
                std::path::Path::new(&file.path)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("crate"))
            })
            .expect("the plan has a crate file");
        assert_eq!(crate_file.sha256, Some(serde.checksum.clone()));
        assert_eq!(crate_file.size, None);
    }

    #[test]
    fn plan_snapshot_follows_the_host_of_a_custom_base_url() {
        let plan = plan_snapshot(
            &[entry("serde", "1.0.0", false, vec![])],
            "https://mirror.example/crates",
        );
        let crate_paths: Vec<&str> = plan
            .files
            .iter()
            .map(|file| file.path.as_str())
            .filter(|path| !path.starts_with("index.crates.io/"))
            .collect();
        assert_eq!(
            crate_paths,
            vec!["mirror.example/crates/crates/serde/serde-1.0.0.crate"]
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
            DEFAULT_BASE_URL,
        );
        assert_eq!(plan.names, vec!["ab".to_string(), "serde".to_string()]);
        let crate_files = plan
            .files
            .iter()
            .filter(|file| {
                std::path::Path::new(&file.path)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("crate"))
            })
            .count();
        assert_eq!(crate_files, 2);
        assert_eq!(plan.files.len(), 5);
    }

    #[test]
    fn url_without_scheme_keeps_the_host_and_path() {
        assert_eq!(
            url_without_scheme("https://static.crates.io/crates/serde/serde-1.0.0.crate"),
            Ok("static.crates.io/crates/serde/serde-1.0.0.crate".to_string())
        );
        assert_eq!(
            url_without_scheme("https://mirror.example/crates/crates/serde/serde-1.0.0.crate"),
            Ok("mirror.example/crates/crates/serde/serde-1.0.0.crate".to_string())
        );
    }

    #[test]
    fn url_without_scheme_rejects_a_url_without_https_and_a_host() {
        for url in [
            "http://static.crates.io/crates/a/a-1.0.0.crate",
            "static.crates.io/crates/a/a-1.0.0.crate",
            "https://",
            "https:///crates/a/a-1.0.0.crate",
        ] {
            assert!(
                matches!(url_without_scheme(url), Err(Error::NotAnHttpsUrl(_))),
                "accepted {url:?}"
            );
        }
    }
}
