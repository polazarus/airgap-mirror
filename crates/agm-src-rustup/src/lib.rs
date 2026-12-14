//! rustup source: channel manifests to a snapshot plan (DESIGN §7.2, §7.3;
//! protocol §3.3).
//!
//! A rustup channel is described by a channel manifest: a TOML file that
//! names the packages of a release, and for each one its archive URL and
//! SHA-256 ([`parse_manifest`]). The manifest is checked against its
//! `.sha256` sidecar ([`parse_sha256`]); its `.asc` signature ([`is_asc`])
//! is carried and served but not checked (DESIGN decision 37).
//!
//! [`plan_snapshot`] turns a manifest into the raw files a snapshot of a
//! rustup repository carries (protocol §3.3): the manifest and its
//! `.sha256` and `.asc` below `static.rust-lang.org`, every package URL
//! the manifest lists, and the `rustup-init` binaries below `sh.rustup.rs`
//! ([`add_rustup_init`]).
//!
//! A snapshot path starts with the host the file is served from, because
//! the top level of a snapshot tree is the host name. There is no network
//! code here: fetching is the caller's part.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use agm_core::store::Hash;

/// The host of the channel manifests and component archives (protocol
/// §3.3).
const DIST_HOST: &str = "static.rust-lang.org";

/// The host of the `rustup-init` binaries (protocol §3.3).
const RUSTUP_HOST: &str = "sh.rustup.rs";

/// The first line of an armored PGP signature.
const PGP_SIGNATURE: &str = "-----BEGIN PGP SIGNATURE-----";

/// The longest target triple, in bytes.
const MAX_TARGET_LEN: usize = 64;

/// The longest channel name, in bytes.
const MAX_CHANNEL_LEN: usize = 64;

// ---------------------------------------------------------------------------
// errors
// ---------------------------------------------------------------------------

/// An error in a rustup channel manifest, in a `.sha256` sidecar, in a
/// channel name or in a URL that should become a snapshot path.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// A manifest line is neither a section header nor `key = "value"`.
    Syntax {
        /// The 1-based line number.
        line: usize,
        /// What is wrong with it.
        what: &'static str,
    },
    /// A field this format defines is absent.
    MissingField {
        /// The table the field belongs to, e.g. `pkg.rustc` or `manifest`.
        section: String,
        /// The field's name, e.g. `url`.
        field: &'static str,
    },
    /// A field this format defines has a wrong value.
    Field {
        /// The table the field belongs to, e.g. `pkg.rustc` or `manifest`.
        section: String,
        /// The field's name, e.g. `hash`.
        field: &'static str,
        /// What is wrong with it.
        what: &'static str,
    },
    /// A `.sha256` sidecar is not 64 lowercase hex characters and an
    /// optional file name.
    InvalidSha256,
    /// A channel a snapshot path cannot carry.
    InvalidChannel(String),
    /// A URL that is not `https` with a plain host name, so it has no
    /// snapshot path.
    NotAnHttpsUrl(String),
}

impl Error {
    /// A missing required field.
    fn missing(section: impl Into<String>, field: &'static str) -> Self {
        Error::MissingField {
            section: section.into(),
            field,
        }
    }

    /// A field with a wrong value.
    fn field(section: impl Into<String>, field: &'static str, what: &'static str) -> Self {
        Error::Field {
            section: section.into(),
            field,
            what,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Syntax { line, what } => write!(f, "line {line}: {what}"),
            Error::MissingField { section, field } => {
                write!(f, "{section}: missing {field:?}")
            }
            Error::Field {
                section,
                field,
                what,
            } => write!(f, "{section}: {field:?}: {what}"),
            Error::InvalidSha256 => f.write_str("invalid SHA-256 sidecar"),
            Error::InvalidChannel(channel) => write!(f, "invalid channel {channel:?}"),
            Error::NotAnHttpsUrl(url) => write!(f, "not an https URL with a host: {url:?}"),
        }
    }
}

impl std::error::Error for Error {}

// ---------------------------------------------------------------------------
// manifests
// ---------------------------------------------------------------------------

/// A rustup channel manifest (DESIGN §9.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    /// The manifest's date, as `YYYY-MM-DD`.
    pub date: String,
    /// The manifest format version.
    pub version: String,
    /// Every package the manifest lists, in manifest order.
    pub packages: Vec<Package>,
}

/// One package a channel manifest lists: a component archive for one
/// target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
    /// The package name, e.g. `rust-std`.
    pub name: String,
    /// The package version, as the manifest spells it.
    pub version: String,
    /// The target triple of a per-target archive; `None` when the package
    /// is not per-target.
    pub target: Option<String>,
    /// The archive's URL.
    pub url: String,
    /// The archive's SHA-256, as 64 lowercase hex characters, when the
    /// manifest states it.
    pub hash: Option<String>,
}

/// The section of a manifest the current line belongs to.
enum Section {
    /// The top-level keys, before the first table.
    Top,
    /// A `[pkg.<name>]` table whose fields are still being collected.
    Package(String, PackageFields),
    /// A table this format does not define, whose keys are ignored.
    Ignored,
}

/// The fields of one `[pkg.<name>]` table before they are checked.
#[derive(Default)]
struct PackageFields {
    /// The package's own version.
    version: Option<String>,
    /// The target triple, when the package is per-target.
    target: Option<String>,
    /// The archive's URL.
    url: Option<String>,
    /// The archive's SHA-256.
    hash: Option<String>,
}

/// Parse a rustup channel manifest (DESIGN §9.2).
///
/// The format is TOML-like: top-level `date` and `version` keys, then one
/// `[pkg.<name>]` table per package with `version`, an optional `target`,
/// `url` and an optional `hash` of 64 lowercase hex characters. A `#`
/// outside a double-quoted string starts a comment, and a table this
/// format does not define (such as `[renames]`) is ignored, keys
/// included, as are keys this format does not define.
///
/// # Errors
/// Returns [`Error::Syntax`] for a line that is neither a section header
/// nor `key = "value"` (or a value that is not a double-quoted string),
/// [`Error::MissingField`] for an absent `date`, `version`, package
/// `version` or package `url`, and [`Error::Field`] for a `hash` that is
/// not 64 lowercase hex characters.
pub fn parse_manifest(text: &str) -> Result<Manifest, Error> {
    let mut date: Option<String> = None;
    let mut version: Option<String> = None;
    let mut packages: Vec<Package> = Vec::new();
    let mut section = Section::Top;
    for (index, raw) in text.lines().enumerate() {
        let number = index + 1;
        let line = without_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(inner) = line.strip_prefix('[') {
            let header = inner
                .strip_suffix(']')
                .ok_or(Error::Syntax {
                    line: number,
                    what: "unclosed section header",
                })?
                .trim();
            if let Section::Package(name, fields) =
                std::mem::replace(&mut section, Section::Ignored)
            {
                packages.push(finish_package(name, fields)?);
            }
            section = match header.strip_prefix("pkg.") {
                Some("") => {
                    return Err(Error::Syntax {
                        line: number,
                        what: "empty package name",
                    });
                }
                Some(name) => Section::Package(name.to_string(), PackageFields::default()),
                None => Section::Ignored,
            };
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(Error::Syntax {
                line: number,
                what: "expected `key = value` or a section header",
            });
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(Error::Syntax {
                line: number,
                what: "empty key",
            });
        }
        let value = quoted(value.trim()).ok_or(Error::Syntax {
            line: number,
            what: "expected a double-quoted string",
        })?;
        match &mut section {
            Section::Top => match key {
                "date" => date = Some(value.to_string()),
                "version" => version = Some(value.to_string()),
                _ => {}
            },
            Section::Package(_, fields) => match key {
                "version" => fields.version = Some(value.to_string()),
                "target" => fields.target = Some(value.to_string()),
                "url" => fields.url = Some(value.to_string()),
                "hash" => fields.hash = Some(value.to_string()),
                _ => {}
            },
            Section::Ignored => {}
        }
    }
    if let Section::Package(name, fields) = section {
        packages.push(finish_package(name, fields)?);
    }
    let date = date.ok_or_else(|| Error::missing("manifest", "date"))?;
    let version = version.ok_or_else(|| Error::missing("manifest", "version"))?;
    Ok(Manifest {
        date,
        version,
        packages,
    })
}

/// Turn the fields of a `[pkg.<name>]` table into a [`Package`].
fn finish_package(name: String, fields: PackageFields) -> Result<Package, Error> {
    let section = format!("pkg.{name}");
    let version = fields
        .version
        .ok_or_else(|| Error::missing(section.clone(), "version"))?;
    let url = fields
        .url
        .ok_or_else(|| Error::missing(section.clone(), "url"))?;
    let hash = fields
        .hash
        .map(|hash| {
            Hash::from_hex(&hash)
                .map(|_| hash)
                .map_err(|_| Error::field(section, "hash", "expected 64 lowercase hex characters"))
        })
        .transpose()?;
    Ok(Package {
        name,
        version,
        target: fields.target,
        url,
        hash,
    })
}

/// The line before a `#` that starts outside a double-quoted string.
fn without_comment(line: &str) -> &str {
    let mut in_string = false;
    for (index, character) in line.char_indices() {
        match character {
            '"' => in_string = !in_string,
            '#' if !in_string => return &line[..index],
            _ => {}
        }
    }
    line
}

/// The content of a double-quoted value; `None` when it is not one.
fn quoted(value: &str) -> Option<&str> {
    let inner = value.strip_prefix('"')?.strip_suffix('"')?;
    if inner.contains('"') {
        return None;
    }
    Some(inner)
}

// ---------------------------------------------------------------------------
// sidecars and signatures
// ---------------------------------------------------------------------------

/// Parse a `.sha256` sidecar file (DESIGN §9.2).
///
/// The form is 64 lowercase hex characters, optionally followed by two
/// spaces and the file name, and an optional trailing newline:
/// `<hash>[  <filename>]`.
///
/// # Errors
/// Returns [`Error::InvalidSha256`] unless the text has exactly this
/// form: a short, uppercase or non-hex hash, or a file name without the
/// two spaces before it, is rejected.
pub fn parse_sha256(text: &str) -> Result<String, Error> {
    let line = text.strip_suffix('\n').unwrap_or(text);
    let hash = match line.split_once("  ") {
        Some((hash, name)) if !name.is_empty() => hash,
        Some(_) => return Err(Error::InvalidSha256),
        None => line,
    };
    Hash::from_hex(hash).map_err(|_| Error::InvalidSha256)?;
    Ok(hash.to_string())
}

/// Whether `text` is an armored PGP signature (DESIGN §9.2).
///
/// A signature file starts with `-----BEGIN PGP SIGNATURE-----`; the
/// signature itself is checked by the sign host, not here.
#[must_use]
pub fn is_asc(text: &str) -> bool {
    text.starts_with(PGP_SIGNATURE)
}

// ---------------------------------------------------------------------------
// channels, targets and snapshot paths
// ---------------------------------------------------------------------------

/// Whether `channel` is a name a channel manifest URL can carry.
///
/// 1 to 64 ASCII characters of `[a-z0-9.-]`, and not `.` or `..`: the
/// channel becomes a file name, where a `/` would add a tree level and
/// `..` is forbidden (protocol §3.2).
#[must_use]
pub fn is_valid_channel(channel: &str) -> bool {
    !channel.is_empty()
        && channel.len() <= MAX_CHANNEL_LEN
        && channel != "."
        && channel != ".."
        && channel.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'.' || byte == b'-'
        })
}

/// Whether `target` is a target triple a `rustup-init` path can carry.
///
/// 1 to 64 ASCII characters of `[a-z0-9_-]`, e.g.
/// `x86_64-unknown-linux-gnu`.
#[must_use]
pub fn is_valid_target(target: &str) -> bool {
    !target.is_empty()
        && target.len() <= MAX_TARGET_LEN
        && target.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        })
}

/// A snapshot path from a URL: the URL without its scheme (protocol §3.3).
///
/// # Errors
/// Returns [`Error::NotAnHttpsUrl`] unless `url` starts with `https://`
/// and names a plain host of `[a-z0-9.-]`. A snapshot path may not
/// contain a colon, so another scheme, no scheme, a port or a user name
/// is rejected rather than mangled.
pub fn url_without_scheme(url: &str) -> Result<String, Error> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| Error::NotAnHttpsUrl(url.to_string()))?;
    let host = rest.split_once('/').map_or(rest, |(host, _)| host);
    if !is_valid_host(host) {
        return Err(Error::NotAnHttpsUrl(url.to_string()));
    }
    Ok(rest.to_string())
}

/// Whether `host` is a plain DNS name: not empty, only `[a-z0-9.-]`.
fn is_valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'.' || byte == b'-'
        })
}

// ---------------------------------------------------------------------------
// snapshot plan
// ---------------------------------------------------------------------------

/// One raw file a rustup snapshot carries (protocol §3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanFile {
    /// The path in the snapshot tree, starting with the host name.
    pub path: String,
    /// The SHA-256 the content must have, when the manifest states it: a
    /// package archive's is its manifest `hash`.
    pub sha256: Option<String>,
    /// The byte length, when it is known before the fetch. The manifest
    /// states no lengths, so this is always `None` here.
    pub size: Option<u64>,
}

/// The raw files of one rustup snapshot (protocol §3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RustupPlan {
    /// The files, sorted by path.
    pub files: Vec<PlanFile>,
}

/// Plan the raw files of one rustup channel snapshot (protocol §3.3).
///
/// The plan carries, sorted by path:
///
/// - the manifest `manifest_url` names, scheme-stripped, with its
///   `.sha256` and `.asc` siblings;
/// - the same three files under their canonical channel path,
///   `static.rust-lang.org/dist/channel-rust-<channel>.toml` and its
///   siblings. A rustup client always asks for that path, so a snapshot
///   must serve it even when `manifest_url` is a dated copy below
///   `dist/<date>/`. When `manifest_url` already is the canonical URL the
///   two sets coincide and each file appears once;
/// - every package `url` the manifest lists, scheme-stripped, with the
///   package's `hash` as its SHA-256 when the manifest states one.
///
/// A manifest's own hash is only known once it is fetched, so all three
/// manifest files carry `sha256: None`. A known hash wins when one path is
/// in the plan twice. No file's length is known before the fetch, so every
/// `size` is `None`.
///
/// # Errors
/// Returns [`Error::InvalidChannel`] when [`is_valid_channel`] rejects
/// `channel`, and [`Error::NotAnHttpsUrl`] when `manifest_url` or a
/// package URL is not `https` with a plain host name: neither gives a path
/// a snapshot tree can carry.
pub fn plan_snapshot(
    channel: &str,
    manifest_url: &str,
    manifest: &Manifest,
) -> Result<RustupPlan, Error> {
    if !is_valid_channel(channel) {
        return Err(Error::InvalidChannel(channel.to_string()));
    }
    let manifest_path = url_without_scheme(manifest_url)?;
    let channel_path = format!("{DIST_HOST}/dist/channel-rust-{channel}.toml");
    let mut files: BTreeMap<String, Option<String>> = BTreeMap::new();
    for suffix in ["", ".sha256", ".asc"] {
        add_file(&mut files, format!("{manifest_path}{suffix}"), None);
        add_file(&mut files, format!("{channel_path}{suffix}"), None);
    }
    for package in &manifest.packages {
        let path = url_without_scheme(&package.url)?;
        add_file(&mut files, path, package.hash.clone());
    }
    let files = files
        .into_iter()
        .map(|(path, sha256)| PlanFile {
            path,
            sha256,
            size: None,
        })
        .collect();
    Ok(RustupPlan { files })
}

/// Add one path to the plan's path-to-hash map, keeping a known hash over
/// `None` and the first hash when a path is in the input twice.
fn add_file(files: &mut BTreeMap<String, Option<String>>, path: String, sha256: Option<String>) {
    let hash = files.entry(path).or_insert(None);
    if hash.is_none() {
        *hash = sha256;
    }
}

/// Add the `rustup-init` binaries of `targets` to a plan (protocol §3.3).
///
/// Each target adds `sh.rustup.rs/<target>/rustup-init` and its `.sha256`
/// sibling. The binaries' hashes come from the fetch, so both entries
/// carry `sha256: None`; as with every file, `size` is `None`. A target
/// [`is_valid_target`] rejects adds no file, because it has no path in the
/// tree. A path the plan already has is added once, and the files stay
/// sorted by path.
pub fn add_rustup_init(plan: &mut RustupPlan, targets: &[String]) {
    let mut paths: BTreeSet<String> = plan.files.iter().map(|file| file.path.clone()).collect();
    let mut added: Vec<PlanFile> = Vec::new();
    for target in targets {
        if !is_valid_target(target) {
            continue;
        }
        for name in ["rustup-init", "rustup-init.sha256"] {
            let path = format!("{RUSTUP_HOST}/{target}/{name}");
            if paths.insert(path.clone()) {
                added.push(PlanFile {
                    path,
                    sha256: None,
                    size: None,
                });
            }
        }
    }
    if added.is_empty() {
        return;
    }
    plan.files.extend(added);
    plan.files.sort_by(|left, right| left.path.cmp(&right.path));
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// A hash of `tag`, as 64 lowercase hex characters.
    fn hash(tag: &str) -> String {
        Hash::of(tag.as_bytes()).to_hex()
    }

    /// The URL of the stable channel manifest.
    const MANIFEST_URL: &str = "https://static.rust-lang.org/dist/channel-rust-stable.toml";

    /// A two-package manifest, a comment and a section this format does
    /// not define.
    fn manifest_text() -> String {
        format!(
            "# The stable channel manifest.\n\
             version = \"2\"\n\
             date = \"2025-01-09\"\n\
             \n\
             [pkg.rust]\n\
             version = \"1.84.0 (abc 2025-01-09)\"\n\
             url = \"https://static.rust-lang.org/dist/2025-01-09/rust-1.84.0-x86_64-unknown-linux-gnu.tar.xz\"\n\
             hash = \"{rust_hash}\"  # the archive's hash\n\
             \n\
             [pkg.rust-std]\n\
             version = \"1.84.0 (abc 2025-01-09)\"\n\
             target = \"wasm32-unknown-unknown\"\n\
             url = \"https://static.rust-lang.org/dist/2025-01-09/rust-std-1.84.0-wasm32-unknown-unknown.tar.xz\"\n\
             \n\
             [renames]\n\
             old = \"new\"\n",
            rust_hash = hash("rust-1.84.0-x86_64-unknown-linux-gnu.tar.xz"),
        )
    }

    /// The manifest of [`manifest_text`].
    fn manifest() -> Manifest {
        parse_manifest(&manifest_text()).expect("the manifest parses")
    }

    #[test]
    fn parses_a_two_package_manifest() {
        let manifest = manifest();
        assert_eq!(manifest.date, "2025-01-09");
        assert_eq!(manifest.version, "2");
        assert_eq!(manifest.packages.len(), 2);
        assert_eq!(
            manifest.packages[0],
            Package {
                name: "rust".to_string(),
                version: "1.84.0 (abc 2025-01-09)".to_string(),
                target: None,
                url: "https://static.rust-lang.org/dist/2025-01-09/rust-1.84.0-x86_64-unknown-linux-gnu.tar.xz".to_string(),
                hash: Some(hash("rust-1.84.0-x86_64-unknown-linux-gnu.tar.xz")),
            }
        );
        assert_eq!(manifest.packages[1].name, "rust-std");
        assert_eq!(
            manifest.packages[1].target,
            Some("wasm32-unknown-unknown".to_string())
        );
        assert_eq!(manifest.packages[1].hash, None);
    }

    #[test]
    fn rejects_a_package_without_a_url() {
        let text = "version = \"2\"\n\
                    date = \"2025-01-09\"\n\
                    \n\
                    [pkg.rustc]\n\
                    version = \"1.84.0\"\n";
        assert!(matches!(
            parse_manifest(text),
            Err(Error::MissingField { section, field })
                if section == "pkg.rustc" && field == "url"
        ));
    }

    #[test]
    fn rejects_a_manifest_without_a_date() {
        let text = "version = \"2\"\n";
        assert!(matches!(
            parse_manifest(text),
            Err(Error::MissingField { section, field })
                if section == "manifest" && field == "date"
        ));
    }

    #[test]
    fn rejects_a_package_hash_that_is_not_64_lowercase_hex() {
        let short = &hash("x")[..63];
        let text = format!(
            "version = \"2\"\n\
             date = \"2025-01-09\"\n\
             \n\
             [pkg.rust]\n\
             version = \"1.84.0\"\n\
             url = \"https://static.rust-lang.org/dist/rust.tar.xz\"\n\
             hash = \"{short}\"\n"
        );
        assert!(matches!(
            parse_manifest(&text),
            Err(Error::Field { section, field, .. })
                if section == "pkg.rust" && field == "hash"
        ));
    }

    #[test]
    fn rejects_a_line_that_is_neither_a_section_nor_a_key() {
        let text = "version = \"2\"\ndate = \"2025-01-09\"\nnot a key\n";
        assert!(matches!(
            parse_manifest(text),
            Err(Error::Syntax { line: 3, .. })
        ));
        let unclosed = "version = \"2\"\ndate = \"2025-01-09\"\n[pkg.rust\n";
        assert!(matches!(
            parse_manifest(unclosed),
            Err(Error::Syntax { line: 3, .. })
        ));
    }

    #[test]
    fn parses_a_sha256_sidecar_with_and_without_a_file_name() {
        let hash = hash("rust-1.84.0-x86_64-unknown-linux-gnu.tar.xz");
        assert_eq!(parse_sha256(&hash), Ok(hash.clone()));
        assert_eq!(parse_sha256(&format!("{hash}\n")), Ok(hash.clone()));
        assert_eq!(
            parse_sha256(&format!(
                "{hash}  rust-1.84.0-x86_64-unknown-linux-gnu.tar.xz\n"
            )),
            Ok(hash.clone())
        );
    }

    #[test]
    fn rejects_a_sha256_that_is_not_64_lowercase_hex() {
        let hash = hash("content");
        assert_eq!(parse_sha256(&hash[..63]), Err(Error::InvalidSha256));
        assert_eq!(
            parse_sha256(&hash.to_uppercase()),
            Err(Error::InvalidSha256)
        );
        assert_eq!(parse_sha256(&"z".repeat(64)), Err(Error::InvalidSha256));
    }

    #[test]
    fn recognizes_an_armored_signature() {
        assert!(is_asc(
            "-----BEGIN PGP SIGNATURE-----\n\nabc\n-----END PGP SIGNATURE-----\n"
        ));
        assert!(!is_asc("-----BEGIN PGP PUBLIC KEY BLOCK-----\nabc\n"));
        assert!(!is_asc(""));
    }

    #[test]
    fn channel_names_are_one_to_sixty_four_ascii_characters() {
        assert!(is_valid_channel("stable"));
        assert!(is_valid_channel("beta"));
        assert!(is_valid_channel("nightly-2026-11-01"));
        assert!(is_valid_channel("1.83.0"));
        assert!(is_valid_channel(&"a".repeat(64)));
        assert!(!is_valid_channel(""));
        assert!(!is_valid_channel(&"a".repeat(65)));
        assert!(!is_valid_channel("."));
        assert!(!is_valid_channel(".."));
        assert!(!is_valid_channel("Stable"));
        assert!(!is_valid_channel("stable/nightly"));
    }

    #[test]
    fn target_names_are_one_to_sixty_four_ascii_characters() {
        assert!(is_valid_target("x86_64-unknown-linux-gnu"));
        assert!(is_valid_target("aarch64-unknown-linux-gnu"));
        assert!(is_valid_target("thumbv7em-none-eabihf"));
        assert!(is_valid_target(&"a".repeat(64)));
        assert!(!is_valid_target(""));
        assert!(!is_valid_target(&"a".repeat(65)));
        assert!(!is_valid_target("X86_64-unknown-linux-gnu"));
        assert!(!is_valid_target("x86_64.unknown"));
        assert!(!is_valid_target("with space"));
        assert!(!is_valid_target("with/slash"));
    }

    #[test]
    fn url_without_scheme_keeps_the_host_and_path() {
        assert_eq!(
            url_without_scheme(MANIFEST_URL),
            Ok("static.rust-lang.org/dist/channel-rust-stable.toml".to_string())
        );
        assert_eq!(
            url_without_scheme("https://sh.rustup.rs/x86_64-unknown-linux-gnu/rustup-init"),
            Ok("sh.rustup.rs/x86_64-unknown-linux-gnu/rustup-init".to_string())
        );
    }

    #[test]
    fn url_without_scheme_rejects_http_and_a_host_with_a_port() {
        for url in [
            "http://static.rust-lang.org/dist/channel-rust-stable.toml",
            "https://static.rust-lang.org:8443/dist/channel-rust-stable.toml",
            "static.rust-lang.org/dist/channel-rust-stable.toml",
            "https:///dist/channel-rust-stable.toml",
            "https://Static.Rust-Lang.org/dist/channel-rust-stable.toml",
        ] {
            assert!(
                matches!(url_without_scheme(url), Err(Error::NotAnHttpsUrl(_))),
                "accepted {url:?}"
            );
        }
    }

    #[test]
    fn plan_snapshot_lists_the_manifest_trio_and_the_package_urls() {
        let plan = plan_snapshot("stable", MANIFEST_URL, &manifest()).expect("the plan builds");
        let paths: Vec<&str> = plan.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "static.rust-lang.org/dist/2025-01-09/rust-1.84.0-x86_64-unknown-linux-gnu.tar.xz",
                "static.rust-lang.org/dist/2025-01-09/rust-std-1.84.0-wasm32-unknown-unknown.tar.xz",
                "static.rust-lang.org/dist/channel-rust-stable.toml",
                "static.rust-lang.org/dist/channel-rust-stable.toml.asc",
                "static.rust-lang.org/dist/channel-rust-stable.toml.sha256",
            ]
        );
        let rust = &plan.files[0];
        assert_eq!(
            rust.sha256,
            Some(hash("rust-1.84.0-x86_64-unknown-linux-gnu.tar.xz"))
        );
        assert_eq!(rust.size, None);
        // A package the manifest states no hash for has none in the plan.
        assert_eq!(plan.files[1].sha256, None);
        // The manifest's own hash is known only after the fetch.
        for file in &plan.files[2..] {
            assert_eq!(file.sha256, None);
        }
        assert!(
            plan.files.iter().all(|file| !file.path.contains(':')),
            "a snapshot path has no colon"
        );
    }

    #[test]
    fn plan_snapshot_serves_the_canonical_channel_path_for_a_dated_manifest() {
        let dated = "https://static.rust-lang.org/dist/2025-01-09/channel-rust-stable.toml";
        let plan = plan_snapshot("stable", dated, &manifest()).expect("the plan builds");
        let paths: Vec<&str> = plan
            .files
            .iter()
            .map(|file| file.path.as_str())
            .filter(|path| path.contains("/channel-rust-"))
            .collect();
        assert_eq!(
            paths,
            vec![
                "static.rust-lang.org/dist/2025-01-09/channel-rust-stable.toml",
                "static.rust-lang.org/dist/2025-01-09/channel-rust-stable.toml.asc",
                "static.rust-lang.org/dist/2025-01-09/channel-rust-stable.toml.sha256",
                "static.rust-lang.org/dist/channel-rust-stable.toml",
                "static.rust-lang.org/dist/channel-rust-stable.toml.asc",
                "static.rust-lang.org/dist/channel-rust-stable.toml.sha256",
            ]
        );
    }

    #[test]
    fn plan_snapshot_rejects_a_bad_channel_and_a_bad_url() {
        assert_eq!(
            plan_snapshot("", MANIFEST_URL, &manifest()),
            Err(Error::InvalidChannel(String::new()))
        );
        assert!(matches!(
            plan_snapshot(
                "stable",
                "https://static.rust-lang.org:8443/dist/x.toml",
                &manifest()
            ),
            Err(Error::NotAnHttpsUrl(_))
        ));
        let mut bad = manifest();
        bad.packages[0].url = "http://static.rust-lang.org/dist/rust.tar.xz".to_string();
        assert!(matches!(
            plan_snapshot("stable", MANIFEST_URL, &bad),
            Err(Error::NotAnHttpsUrl(_))
        ));
    }

    #[test]
    fn add_rustup_init_adds_the_per_target_binaries() {
        let mut plan = plan_snapshot("stable", MANIFEST_URL, &manifest()).expect("the plan builds");
        let before = plan.files.len();
        add_rustup_init(
            &mut plan,
            &[
                "x86_64-unknown-linux-gnu".to_string(),
                "aarch64-unknown-linux-gnu".to_string(),
                "not a target".to_string(),
            ],
        );
        let paths: Vec<&str> = plan.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths.len(), before + 4);
        for path in [
            "sh.rustup.rs/x86_64-unknown-linux-gnu/rustup-init",
            "sh.rustup.rs/x86_64-unknown-linux-gnu/rustup-init.sha256",
            "sh.rustup.rs/aarch64-unknown-linux-gnu/rustup-init",
            "sh.rustup.rs/aarch64-unknown-linux-gnu/rustup-init.sha256",
        ] {
            assert!(paths.contains(&path), "missing {path:?}");
            let file = plan
                .files
                .iter()
                .find(|file| file.path == path)
                .expect("the file is in the plan");
            assert_eq!(file.sha256, None);
            assert_eq!(file.size, None);
        }
        assert!(
            plan.files
                .windows(2)
                .all(|pair| pair[0].path < pair[1].path),
            "the plan stays sorted"
        );
        assert!(
            plan.files.iter().all(|file| !file.path.contains(':')),
            "a snapshot path has no colon"
        );
        // Adding the same targets again adds no file.
        add_rustup_init(
            &mut plan,
            &[
                "x86_64-unknown-linux-gnu".to_string(),
                "aarch64-unknown-linux-gnu".to_string(),
            ],
        );
        assert_eq!(plan.files.len(), before + 4);
    }
}
