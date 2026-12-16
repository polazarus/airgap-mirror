//! apt source: the Debian and Ubuntu archives to a snapshot plan (DESIGN
//! §7.2-7.3, §9.1; protocol §3.3).
//!
//! An apt snapshot is built from two upstream files and the plan they
//! give:
//!
//! - the `Release` file of a suite, which names the suite, its
//!   architectures and the checksums of its indexes. [`parse_release`]
//!   reads it: the text of `InRelease` once its signature is checked
//!   (`agm_sign::upstream::verify_cleartext` returns it), never the signed
//!   file itself.
//! - the `Packages` index of one component and architecture, one stanza
//!   per package. [`parse_packages`] reads it.
//! - the snapshot plan: [`plan_snapshot`] makes the served paths of the
//!   suites a sync recorded ([`SyncedSuite`]): their metadata under every
//!   archive name, with `by-hash` names, and their `pool/` files.
//!
//! A snapshot path starts with the host the file is served from, because
//! the top level of a snapshot tree is the host name (protocol §3.3). A
//! snapshot therefore holds `dists/<suite>/...` and `pool/...` below every
//! archive host of its dist set. This crate does no network I/O: fetching
//! a file and checking the signature of `InRelease` are the caller's part.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use agm_core::store::Hash;

pub mod affected;
pub mod build_deps;
pub mod closure;
pub mod decompress;
pub mod newest;
pub mod select;
pub mod version;

pub use affected::{Affected, affected};
pub use build_deps::build_roots;
pub use closure::{Closure, closure, closure_from};
pub use decompress::{MAX_INDEX, decompress};
pub use newest::newest;
pub use select::{
    IndexChoice, Kind, Listed, OptionalKinds, VARIANT_SUFFIXES, listed_index, select_indexes,
};
pub use version::compare_versions;

/// The checksum section this crate reads. `Release` may carry others, for
/// older digests; they are ignored.
const SHA256_SECTION: &str = "SHA256";

// ---------------------------------------------------------------------------
// the Release file
// ---------------------------------------------------------------------------

/// The `Release` file of a suite (protocol §3.3).
///
/// The fields are the ones a snapshot needs: which suite and codename it
/// is, when it was made, which architectures and components it covers,
/// and the checksums of its indexes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseFile {
    /// The `Suite` field, e.g. `stable`. Third-party publishers may give
    /// only one of `Suite` and `Codename`, as apt needs only one
    /// (`docs/refs/apt.md` §6: Oracle's `VirtualBox` repository has no
    /// `Suite`, Docker's no `Codename`).
    pub suite: Option<String>,
    /// The `Codename` field, e.g. `trixie`.
    pub codename: Option<String>,
    /// The `Date` field as written, when the file has one.
    pub date: Option<String>,
    /// The `Architectures` field, split on whitespace.
    pub architectures: Vec<String>,
    /// The `Components` field, split on whitespace.
    pub components: Vec<String>,
    /// One entry per line of the `SHA256` section, in file order.
    pub indexes: Vec<ReleaseIndex>,
}

/// One line of a `Release` file's `SHA256` section: one index file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseIndex {
    /// The path below `dists/<suite>/`, e.g. `main/binary-amd64/Packages`.
    pub path: String,
    /// The SHA-256 of the file as 64 lowercase hex characters.
    pub sha256: String,
    /// The file's byte length.
    pub size: u64,
}

/// An error in a `Release`, `Packages` or `Sources` file.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// A field the format requires is absent.
    MissingField {
        /// The 1-based line of the stanza that lacks the field, or `None`
        /// for a `Release` header the file lacks entirely.
        line: Option<usize>,
        /// The field's name.
        field: &'static str,
    },
    /// A field's value is not one the format allows.
    Malformed {
        /// The 1-based line of the entry or stanza the field is in.
        line: usize,
        /// The field's name.
        field: &'static str,
        /// What is wrong with its value.
        what: &'static str,
    },
    /// The file is still signed: a line of `OpenPGP` armor. Its signature is
    /// checked first, and the text that check returns is what is parsed.
    Signed {
        /// The 1-based line of the armor.
        line: usize,
    },
    /// A relationship field of a `Packages` stanza is not well formed.
    Relation {
        /// The package whose stanza it is.
        package: String,
        /// The field, e.g. `Depends`.
        field: &'static str,
        /// The field's value.
        value: String,
    },
    /// A plan's archive is not an `https://` URL `agm_core::url` takes.
    Archive {
        /// The archive's URL.
        url: String,
    },
    /// A plan would serve two different files at one path.
    TwoFiles {
        /// The path.
        path: String,
    },
    /// Two lines of the `SHA256` section name the same path.
    DuplicatePath {
        /// The 1-based line of the second one.
        line: usize,
        /// The path they share.
        path: String,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::MissingField {
                line: Some(line),
                field,
            } => write!(f, "line {line}: missing {field:?}"),
            Error::MissingField { line: None, field } => write!(f, "missing {field:?}"),
            Error::Malformed { line, field, what } => write!(f, "line {line}: {field:?}: {what}"),
            Error::Signed { line } => write!(
                f,
                "line {line}: a signed file; parse the text its signature check returns"
            ),
            Error::Relation {
                package,
                field,
                value,
            } => write!(
                f,
                "package {package:?}: {field} {value:?} is not well formed"
            ),
            Error::Archive { url } => write!(f, "archive {url:?}: not a plain https:// URL"),
            Error::TwoFiles { path } => write!(f, "two different files at {path:?}"),
            Error::DuplicatePath { line, path } => {
                write!(f, "line {line}: duplicate path {path:?}")
            }
        }
    }
}

impl std::error::Error for Error {}

/// A `Release` header the file lacks entirely.
fn missing(field: &'static str) -> Error {
    Error::MissingField { line: None, field }
}

/// The value of a required header, or the error for a missing one.
fn required<T>(value: Option<T>, field: &'static str) -> Result<T, Error> {
    value.ok_or(Error::MissingField { line: None, field })
}

/// Split a `Field: value` line, if it is one.
///
/// A line that starts with whitespace continues the value of the field
/// above it, so it is not a header. The part before the colon must look
/// like a field name; a `SHA256` section line therefore never matches,
/// even when a path it names has a colon in it.
fn field_header(line: &str) -> Option<(&str, &str)> {
    if line.starts_with([' ', '\t']) {
        return None;
    }
    let (name, value) = line.split_once(':')?;
    let plausible = !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    if !plausible {
        return None;
    }
    Some((name, value.trim()))
}

/// The whitespace-separated words of a header value.
fn words(value: &str) -> Vec<String> {
    value.split_whitespace().map(ToString::to_string).collect()
}

/// A byte length written as decimal digits.
fn parse_size(token: &str, line: usize, field: &'static str) -> Result<u64, Error> {
    token.parse().map_err(|_| Error::Malformed {
        line,
        field,
        what: "expected a decimal byte count",
    })
}

/// The signed text of a cleartext-signed `InRelease` (RFC 9580 §7), as
/// read on a site, without checking the signature: the snapshot that
/// carries it is signed, and the sync checked it upstream (B28). The
/// armor headers are skipped, dash-escaped lines unescaped, and the line
/// ending before the signature belongs to the signature, so the text gets
/// back the final newline the `Release` file has. `None` when `text` is
/// not one cleartext-signed message.
#[must_use]
pub fn cleartext_body(text: &str) -> Option<String> {
    let rest = text.strip_prefix("-----BEGIN PGP SIGNED MESSAGE-----")?;
    let rest = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))?;
    let mut lines = rest.split('\n');
    // The armor headers (`Hash: SHA512`), up to the empty line.
    loop {
        let line = lines.next()?.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        line.split_once(": ")?;
    }
    let mut body = String::new();
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line == "-----BEGIN PGP SIGNATURE-----" {
            return Some(body);
        }
        if line.starts_with('-') {
            body.push_str(line.strip_prefix("- ")?);
        } else {
            body.push_str(line);
        }
        body.push('\n');
    }
    None
}

/// Parse a `Release` file, or the signed text of an `InRelease` (DESIGN
/// §7.2, protocol §3.3).
///
/// A signed `InRelease` is refused: its text is read only after its
/// signature is checked, and the check returns the text to parse.
///
/// The file is a `Field: value` text format. This reads `Suite`,
/// `Codename`, `Date`, `Architectures` and `Components`, and the
/// `SHA256` section, whose lines are `<hash> <size> <path>`. Every other
/// field, blank lines and `#` comment lines are ignored, as are the lines
/// of checksum sections for other digests. A line that starts with
/// whitespace continues the value of the field above it.
///
/// The checksums of the `SHA256` section are the ones the caller fetches
/// by, so a path listed twice is an error rather than a last-one-wins
/// choice.
///
/// # Errors
/// Returns [`Error::Signed`] for a line of `OpenPGP` armor,
/// [`Error::MissingField`] when both `Suite` and `Codename`, or
/// `Architectures`, `Components` or the `SHA256` section are absent,
/// [`Error::Malformed`] when a `SHA256` line is not `<hash> <size>
/// <path>`, its hash is not 64 lowercase hex characters or its size is
/// not a decimal number, and [`Error::DuplicatePath`] when two `SHA256`
/// lines name the same path.
pub fn parse_release(text: &str) -> Result<ReleaseFile, Error> {
    let mut suite: Option<String> = None;
    let mut codename: Option<String> = None;
    let mut date: Option<String> = None;
    let mut architectures: Option<Vec<String>> = None;
    let mut components: Option<Vec<String>> = None;
    let mut indexes: Vec<ReleaseIndex> = Vec::new();
    let mut paths: BTreeSet<String> = BTreeSet::new();
    let mut in_sha256 = false;
    let mut has_sha256_section = false;
    for (number, raw) in text.lines().enumerate() {
        let line = number + 1;
        if raw.starts_with("-----BEGIN PGP") {
            return Err(Error::Signed { line });
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((name, value)) = field_header(raw) {
            in_sha256 = name == SHA256_SECTION;
            has_sha256_section |= in_sha256;
            match name {
                "Suite" => suite = Some(value.to_string()),
                "Codename" => codename = Some(value.to_string()),
                "Date" => date = Some(value.to_string()),
                "Architectures" => architectures = Some(words(value)),
                "Components" => components = Some(words(value)),
                _ => {}
            }
            continue;
        }
        if in_sha256 {
            indexes.push(parse_sha256_line(trimmed, line, &mut paths)?);
        }
    }
    if !has_sha256_section {
        return Err(missing(SHA256_SECTION));
    }
    if suite.is_none() && codename.is_none() {
        return Err(missing("Suite or Codename"));
    }
    let architectures = required(architectures, "Architectures")?;
    let components = required(components, "Components")?;
    Ok(ReleaseFile {
        suite,
        codename,
        date,
        architectures,
        components,
        indexes,
    })
}

/// One line of the `SHA256` section: `<hash> <size> <path>`.
fn parse_sha256_line(
    entry: &str,
    line: usize,
    paths: &mut BTreeSet<String>,
) -> Result<ReleaseIndex, Error> {
    let fields: Vec<&str> = entry.split_whitespace().collect();
    let [sha256, size, path] = fields.as_slice() else {
        return Err(Error::Malformed {
            line,
            field: SHA256_SECTION,
            what: "expected `<hash> <size> <path>`",
        });
    };
    if Hash::from_hex(sha256).is_err() {
        return Err(Error::Malformed {
            line,
            field: SHA256_SECTION,
            what: "expected 64 lowercase hex characters",
        });
    }
    let size = parse_size(size, line, SHA256_SECTION)?;
    if !paths.insert((*path).to_string()) {
        return Err(Error::DuplicatePath {
            line,
            path: (*path).to_string(),
        });
    }
    Ok(ReleaseIndex {
        path: (*path).to_string(),
        sha256: (*sha256).to_string(),
        size,
    })
}

// ---------------------------------------------------------------------------
// the Packages index
// ---------------------------------------------------------------------------

/// One stanza of a `Packages` index: one package version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageEntry {
    /// The `Package` field: the package name.
    pub package: String,
    /// The `Version` field, as the index spells it.
    pub version: String,
    /// The `Architecture` field, e.g. `amd64` or `all`.
    pub architecture: String,
    /// The `Filename` field, the `.deb`'s path below the archive host.
    pub filename: String,
    /// The `SHA256` field, as 64 lowercase hex characters.
    pub sha256: String,
    /// The `Size` field: the `.deb`'s byte length.
    pub size: u64,
    /// What the subset closure reads (B5): relationships and flags.
    pub relations: Relations,
    /// The `Source` field as the index spells it: `name` or `name
    /// (version)`; empty when the source package has the binary's name and
    /// version (B22). See [`PackageEntry::source`].
    pub source: String,
    /// The `Built-Using` field as the index spells it: the source packages,
    /// each `name (= version)`, whose code the binary includes (B22).
    pub built_using: String,
}

impl PackageEntry {
    /// The source package this binary is built from, as `(name, version)`
    /// (Debian Policy §5.6.1): the `Source` field, with the binary's own
    /// version when it gives none, and the binary's name and version when
    /// there is no field.
    ///
    /// # Errors
    /// Returns [`Error::Malformed`] when the field is not `name` or `name
    /// (version)`.
    pub fn source(&self) -> Result<(String, String), Error> {
        if self.source.is_empty() {
            return Ok((self.package.clone(), self.version.clone()));
        }
        let malformed = Error::Malformed {
            line: 0,
            field: "Source",
            what: "expected `name` or `name (version)`",
        };
        match self.source.split_once(' ') {
            None => Ok((self.source.clone(), self.version.clone())),
            Some((name, rest)) => {
                let version = rest
                    .strip_prefix('(')
                    .and_then(|rest| rest.strip_suffix(')'))
                    .filter(|version| !version.is_empty() && !version.contains([' ', '(', ')']))
                    .ok_or(malformed)?;
                Ok((name.to_string(), version.to_string()))
            }
        }
    }

    /// The source packages of `Built-Using`, as `(name, version)` (Debian
    /// Policy §7.8): each item is `name (= version)`.
    ///
    /// # Errors
    /// Returns [`Error::Malformed`] for an item of another form.
    pub fn built_using(&self) -> Result<Vec<(String, String)>, Error> {
        let mut sources = Vec::new();
        for item in self.built_using.split(',').map(str::trim) {
            if item.is_empty() {
                continue;
            }
            let parsed = item.split_once(" (= ").and_then(|(name, rest)| {
                let version = rest.strip_suffix(')')?.trim();
                (!name.is_empty()
                    && !version.is_empty()
                    && !name.contains(' ')
                    && !version.contains(' '))
                .then(|| (name.to_string(), version.to_string()))
            });
            sources.push(parsed.ok_or(Error::Malformed {
                line: 0,
                field: "Built-Using",
                what: "expected `name (= version)` items",
            })?);
        }
        Ok(sources)
    }
}

/// The fields of a `Packages` stanza the subset closure reads (B5), as the
/// index spells them; empty when the stanza has none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Relations {
    /// `Pre-Depends`.
    pub pre_depends: String,
    /// `Depends`.
    pub depends: String,
    /// `Recommends`: apt installs them by default.
    pub recommends: String,
    /// `Provides`: the virtual packages this one stands for.
    pub provides: String,
    /// `Essential: yes`.
    pub essential: bool,
    /// `Priority`, e.g. `required` or `optional`.
    pub priority: String,
}

/// The `Packages` fields this crate reads, by their name in the index.
fn package_field(name: &str) -> Option<&'static str> {
    match name {
        "Package" => Some("Package"),
        "Version" => Some("Version"),
        "Architecture" => Some("Architecture"),
        "Filename" => Some("Filename"),
        SHA256_SECTION => Some(SHA256_SECTION),
        "Size" => Some("Size"),
        "Pre-Depends" => Some("Pre-Depends"),
        "Depends" => Some("Depends"),
        "Recommends" => Some("Recommends"),
        "Provides" => Some("Provides"),
        "Essential" => Some("Essential"),
        "Priority" => Some("Priority"),
        "Source" => Some("Source"),
        "Built-Using" => Some("Built-Using"),
        _ => None,
    }
}

/// Parse a `Packages` index (DESIGN §7.2, protocol §3.3).
///
/// The file is a `Field: value` text format: each stanza describes one
/// package version and stanzas are separated by a blank line. This reads
/// `Package`, `Version`, `Architecture`, `Filename`, `SHA256` and `Size`,
/// and the [`Relations`] fields when present; every other field, blank lines and `#` comment lines are ignored. A
/// line that starts with whitespace continues the value of the field
/// above it, as a `Description` does.
///
/// # Errors
/// Returns [`Error::MissingField`] when a stanza lacks one of the six
/// fields this crate reads, and [`Error::Malformed`] when its `SHA256` is
/// not 64 lowercase hex characters or its `Size` is not a decimal number.
pub fn parse_packages(text: &str) -> Result<Vec<PackageEntry>, Error> {
    let mut packages = Vec::new();
    let mut fields: BTreeMap<&'static str, String> = BTreeMap::new();
    let mut stanza_start: Option<usize> = None;
    for (number, raw) in text.lines().enumerate() {
        let line = number + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            if let Some(start) = stanza_start.take() {
                packages.push(finish_stanza(&mut fields, start)?);
            }
            continue;
        }
        if trimmed.starts_with('#') {
            continue;
        }
        let Some((name, value)) = field_header(raw) else {
            continue;
        };
        stanza_start.get_or_insert(line);
        if let Some(field) = package_field(name) {
            fields.entry(field).or_insert_with(|| value.to_string());
        }
    }
    if let Some(start) = stanza_start {
        packages.push(finish_stanza(&mut fields, start)?);
    }
    Ok(packages)
}

/// The entry a stanza describes, emptying the stanza's fields.
fn finish_stanza(
    fields: &mut BTreeMap<&'static str, String>,
    start: usize,
) -> Result<PackageEntry, Error> {
    let package = take(fields, "Package", start)?;
    let version = take(fields, "Version", start)?;
    let architecture = take(fields, "Architecture", start)?;
    let filename = take(fields, "Filename", start)?;
    let sha256 = take(fields, SHA256_SECTION, start)?;
    let size = take(fields, "Size", start)?;
    if Hash::from_hex(&sha256).is_err() {
        return Err(Error::Malformed {
            line: start,
            field: SHA256_SECTION,
            what: "expected 64 lowercase hex characters",
        });
    }
    let size = parse_size(&size, start, "Size")?;
    let mut optional = |field| fields.remove(field).unwrap_or_default();
    let relations = Relations {
        pre_depends: optional("Pre-Depends"),
        depends: optional("Depends"),
        recommends: optional("Recommends"),
        provides: optional("Provides"),
        essential: optional("Essential") == "yes",
        priority: optional("Priority"),
    };
    let source = optional("Source");
    let built_using = optional("Built-Using");
    Ok(PackageEntry {
        package,
        version,
        architecture,
        filename,
        sha256,
        size,
        relations,
        source,
        built_using,
    })
}

/// One required stanza field; a missing one is an error.
fn take(
    fields: &mut BTreeMap<&'static str, String>,
    field: &'static str,
    start: usize,
) -> Result<String, Error> {
    fields.remove(field).ok_or(Error::MissingField {
        line: Some(start),
        field,
    })
}

// ---------------------------------------------------------------------------
// the Sources index
// ---------------------------------------------------------------------------

/// The field that lists a source package's files with their SHA-256.
const CHECKSUMS_SHA256: &str = "Checksums-Sha256";

/// One stanza of a `Sources` index: one source package version (B26).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceEntry {
    /// The `Package` field: the source package name.
    pub package: String,
    /// The `Version` field, as the index spells it.
    pub version: String,
    /// The `Directory` field: where its files are, below the archive's
    /// base URL, e.g. `pool/main/c/curl`.
    pub directory: String,
    /// The `Checksums-Sha256` field: its files (`.dsc`, `.orig.tar.*`,
    /// `.debian.tar.*`, …), in the index's order.
    pub files: Vec<SourceFile>,
    /// What building it needs (B29): `Build-Depends`, `Build-Depends-Arch`
    /// and `Build-Depends-Indep`, as the index spells them, continuation
    /// lines joined, the fields joined by `, `; empty when it has none.
    /// [`build_roots`] reads it.
    pub build_depends: String,
}

/// One file of a source package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceFile {
    /// The file name, in the entry's directory.
    pub name: String,
    /// Its SHA-256, as 64 lowercase hex characters.
    pub sha256: String,
    /// Its byte length.
    pub size: u64,
}

impl SourceEntry {
    /// The path of `file` below the archive's base URL.
    #[must_use]
    pub fn path(&self, file: &SourceFile) -> String {
        format!("{}/{}", self.directory, file.name)
    }
}

/// Parse a `Sources` index (B26, `docs/refs/apt.md` §4.10).
///
/// Stanzas as in `Packages`, separated by blank lines, `#` lines ignored.
/// This reads `Package`, `Version`, `Directory` and `Checksums-Sha256`,
/// whose value is on the continuation lines below it, one
/// `<sha256> <size> <name>` each, and the three `Build-Depends` fields,
/// continuation lines included (B29); every other field is ignored,
/// `Files` (MD5) among them.
///
/// # Errors
/// Returns [`Error::MissingField`] when a stanza lacks one of those four
/// fields or lists no file, and [`Error::Malformed`] when a `Directory`
/// is not a relative path without `.` or `..` segments, or a checksum line
/// is not 64 lowercase hex characters, a decimal size and a file name
/// without `/`.
pub fn parse_sources(text: &str) -> Result<Vec<SourceEntry>, Error> {
    let mut entries = Vec::new();
    let mut stanza: Option<SourceStanza> = None;
    let mut in_checksums = false;
    // The `Build-Depends` field being read, by its index in the stanza's.
    let mut in_build: Option<usize> = None;
    for (number, raw) in text.lines().enumerate() {
        let line = number + 1;
        if raw.trim().is_empty() {
            if let Some(done) = stanza.take() {
                entries.push(done.finish()?);
            }
            in_checksums = false;
            in_build = None;
            continue;
        }
        if raw.starts_with('#') {
            continue;
        }
        if raw.starts_with([' ', '\t']) {
            if let Some(current) = stanza.as_mut() {
                if in_checksums {
                    current.files.push(source_file(raw.trim(), line)?);
                } else if let Some(at) = in_build {
                    let value = &mut current.build[at];
                    value.push(' ');
                    value.push_str(raw.trim());
                }
            }
            continue;
        }
        let Some((name, value)) = field_header(raw) else {
            in_checksums = false;
            in_build = None;
            continue;
        };
        let current = stanza.get_or_insert_with(|| SourceStanza::new(line));
        in_checksums = name == CHECKSUMS_SHA256;
        in_build = BUILD_FIELDS.iter().position(|field| *field == name);
        if let Some(at) = in_build {
            current.build[at] = value.trim().to_string();
            continue;
        }
        match name {
            "Package" => current.package.get_or_insert_with(|| value.to_string()),
            "Version" => current.version.get_or_insert_with(|| value.to_string()),
            "Directory" => current.directory.get_or_insert_with(|| value.to_string()),
            CHECKSUMS_SHA256 => {
                current.checksums = true;
                continue;
            }
            _ => continue,
        };
    }
    if let Some(done) = stanza {
        entries.push(done.finish()?);
    }
    Ok(entries)
}

/// The fields that say what building a source package needs, all of
/// which `apt-get build-dep` installs (B29).
pub const BUILD_FIELDS: [&str; 3] = ["Build-Depends", "Build-Depends-Arch", "Build-Depends-Indep"];

/// A `Sources` stanza being read.
struct SourceStanza {
    start: usize,
    package: Option<String>,
    version: Option<String>,
    directory: Option<String>,
    checksums: bool,
    files: Vec<SourceFile>,
    /// The [`BUILD_FIELDS`], in that order, empty when absent.
    build: [String; 3],
}

impl SourceStanza {
    fn new(start: usize) -> Self {
        Self {
            start,
            package: None,
            version: None,
            directory: None,
            checksums: false,
            files: Vec::new(),
            build: Default::default(),
        }
    }

    fn finish(self) -> Result<SourceEntry, Error> {
        let missing = |field| Error::MissingField {
            line: Some(self.start),
            field,
        };
        let directory = self.directory.clone().ok_or_else(|| missing("Directory"))?;
        let relative = !directory.is_empty()
            && !directory.starts_with('/')
            && directory
                .split('/')
                .all(|segment| !segment.is_empty() && segment != "." && segment != "..");
        if !relative {
            return Err(Error::Malformed {
                line: self.start,
                field: "Directory",
                what: "expected a relative path without empty, `.` or `..` segments",
            });
        }
        if !self.checksums || self.files.is_empty() {
            return Err(missing(CHECKSUMS_SHA256));
        }
        Ok(SourceEntry {
            package: self.package.clone().ok_or_else(|| missing("Package"))?,
            version: self.version.clone().ok_or_else(|| missing("Version"))?,
            directory,
            files: self.files,
            build_depends: self
                .build
                .iter()
                .map(|field| field.trim().trim_end_matches(','))
                .filter(|field| !field.is_empty())
                .collect::<Vec<_>>()
                .join(", "),
        })
    }
}

/// One `<sha256> <size> <name>` line of `Checksums-Sha256`.
fn source_file(text: &str, line: usize) -> Result<SourceFile, Error> {
    let malformed = |what| Error::Malformed {
        line,
        field: CHECKSUMS_SHA256,
        what,
    };
    let mut words = text.split_whitespace();
    let (Some(sha256), Some(size), Some(name), None) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return Err(malformed("expected `<sha256> <size> <name>`"));
    };
    if Hash::from_hex(sha256).is_err() {
        return Err(malformed("expected 64 lowercase hex characters"));
    }
    if name.contains('/') || name == "." || name == ".." {
        return Err(malformed("expected a file name without `/`"));
    }
    Ok(SourceFile {
        name: name.to_string(),
        sha256: sha256.to_string(),
        size: parse_size(size, line, CHECKSUMS_SHA256)?,
    })
}

/// The source packages of a set of binaries (B22).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceSelection {
    /// The source packages found, as `(suite, index)` into the `sources`
    /// given, sorted and unique.
    pub selected: Vec<(usize, usize)>,
    /// The `Source` of a binary that no `Sources` lists, as `name version
    /// (source of binary)`, sorted and unique.
    pub missing: Vec<String>,
    /// The `Built-Using` versions no `Sources` lists, as `name version
    /// (built into binary)`, sorted and unique: the suite has moved on
    /// from them, and `pool/` may not have them either.
    pub missing_built_using: Vec<String>,
}

/// The source packages `apt-get source` needs for `binaries`, and those
/// their `Built-Using` names, looked up by name and exact version in the
/// `Sources` indexes `sources` (one list per suite, the first suite that
/// lists a version wins); what none lists is reported, never guessed.
///
/// # Errors
/// Returns [`Error::Malformed`] for a `Source` or `Built-Using` field this
/// crate cannot read.
pub fn select_sources(
    binaries: &[&PackageEntry],
    sources: &[Vec<SourceEntry>],
) -> Result<SourceSelection, Error> {
    let mut by_version: BTreeMap<(&str, &str), (usize, usize)> = BTreeMap::new();
    for (suite, entries) in sources.iter().enumerate() {
        for (index, entry) in entries.iter().enumerate() {
            by_version
                .entry((entry.package.as_str(), entry.version.as_str()))
                .or_insert((suite, index));
        }
    }
    let mut selected = std::collections::BTreeSet::new();
    let mut missing = std::collections::BTreeSet::new();
    let mut missing_built_using = std::collections::BTreeSet::new();
    for binary in binaries {
        let (name, version) = binary.source()?;
        match by_version.get(&(name.as_str(), version.as_str())) {
            Some(&found) => {
                selected.insert(found);
            }
            None => {
                missing.insert(format!("{name} {version} (source of {})", binary.package));
            }
        }
        for (name, version) in binary.built_using()? {
            match by_version.get(&(name.as_str(), version.as_str())) {
                Some(&found) => {
                    selected.insert(found);
                }
                None => {
                    missing_built_using
                        .insert(format!("{name} {version} (built into {})", binary.package));
                }
            }
        }
    }
    Ok(SourceSelection {
        selected: selected.into_iter().collect(),
        missing: missing.into_iter().collect(),
        missing_built_using: missing_built_using.into_iter().collect(),
    })
}

// ---------------------------------------------------------------------------
// snapshot plan
// ---------------------------------------------------------------------------

/// The files of `dists/<suite>/` that are not indexes: no `by-hash` name.
const RELEASE_FILES: [&str; 3] = ["InRelease", "Release", "Release.gpg"];

/// One file a snapshot carries, as the sync recorded it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanFile {
    /// Its path: below `dists/<suite>/` or the archive's base in a
    /// [`SyncedSuite`], below the host in a plan.
    pub path: String,
    /// Its SHA-256, as 64 lowercase hex characters.
    pub sha256: String,
    /// Its byte length.
    pub size: u64,
}

/// One suite as the sync recorded it (B4, B6): what its snapshot carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncedSuite {
    /// The archive's base URLs, `https://` without a trailing `/`: the one
    /// it was fetched from, then every other name it is served under
    /// (`also`, `docs/refs/apt.md` §4.7).
    pub archives: Vec<String>,
    /// The suite, the directory below `dists/`, as configured (`trixie`).
    pub suite: String,
    /// The files below `dists/<suite>/`: `InRelease`, `Release` and
    /// `Release.gpg` when served, and every index carried, one variant each.
    pub files: Vec<PlanFile>,
    /// The `pool/` files, each at its `Filename` below the archive's base.
    pub pool: Vec<PlanFile>,
}

/// The leaf name of the keyring a view's suites were verified against, in
/// each archive's base beside `dists/` (B16, protocol §3.3): structural,
/// never served, for the setup page to hand to clients (R52).
pub const KEYRING_LEAF: &str = ".agm-keyring";

/// The files of an apt snapshot (B7, protocol §3.3): for every suite and
/// every name its archive is served under, `<host>/<base>/dists/<suite>/`
/// with its files as synced, each index also at
/// `<dir>/by-hash/SHA256/<hex>`, the `pool/` files below the base, and
/// `keyring`, when given, at `<host>/<base>/`[`KEYRING_LEAF`] (its `path`
/// is not read). Sorted by path, each path once.
///
/// apt asks `by-hash` for the strongest hash `Release` lists, which is
/// SHA256 on every archive of `docs/refs/apt.md` §1 (none lists SHA512),
/// so only SHA256 names are made; they are the same blobs, no extra space.
///
/// # Errors
/// Returns [`Error::Archive`] for an archive URL `agm_core::url` refuses,
/// and [`Error::TwoFiles`] when two files with different contents would be
/// served at one path.
pub fn plan_snapshot(
    suites: &[SyncedSuite],
    keyring: Option<&PlanFile>,
) -> Result<Vec<PlanFile>, Error> {
    let mut files: BTreeMap<String, PlanFile> = BTreeMap::new();
    let mut add = |path: String, file: &PlanFile| -> Result<(), Error> {
        if let Some(existing) = files.get(&path) {
            if existing.sha256 != file.sha256 {
                return Err(Error::TwoFiles { path });
            }
            return Ok(());
        }
        files.insert(
            path.clone(),
            PlanFile {
                path,
                sha256: file.sha256.clone(),
                size: file.size,
            },
        );
        Ok(())
    };
    for suite in suites {
        for archive in &suite.archives {
            let base = agm_core::url::served_path(archive).map_err(|_| Error::Archive {
                url: archive.clone(),
            })?;
            if let Some(keyring) = keyring {
                add(format!("{base}/{KEYRING_LEAF}"), keyring)?;
            }
            let dists = format!("{base}/dists/{}", suite.suite);
            for file in &suite.files {
                add(format!("{dists}/{}", file.path), file)?;
                if RELEASE_FILES.contains(&file.path.as_str()) {
                    continue;
                }
                let by_hash = match file.path.rsplit_once('/') {
                    Some((dir, _)) => format!("{dists}/{dir}/by-hash/SHA256/{}", file.sha256),
                    None => format!("{dists}/by-hash/SHA256/{}", file.sha256),
                };
                add(by_hash, file)?;
            }
            for file in &suite.pool {
                add(
                    format!("{base}/{}", file.path.trim_start_matches('/')),
                    file,
                )?;
            }
        }
    }
    Ok(files.into_values().collect())
}

/// The suites a snapshot serves, as its root names them (protocol §3.1,
/// B20, B24): `<archive>/dists/<suite>` for every suite under every name
/// its archive is served under, sorted, each once.
#[must_use]
pub fn served_suites(suites: &[SyncedSuite]) -> Vec<String> {
    let served: BTreeSet<String> = suites
        .iter()
        .flat_map(|suite| {
            suite
                .archives
                .iter()
                .map(move |archive| format!("{archive}/dists/{}", suite.suite))
        })
        .collect();
    served.into_iter().collect()
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn plan_file(path: &str, tag: &str, size: u64) -> PlanFile {
        PlanFile {
            path: path.to_string(),
            sha256: digest(tag),
            size,
        }
    }

    /// `trixie` of `deb.debian.org/debian`, also served as `ftp.debian.org`.
    fn trixie() -> SyncedSuite {
        SyncedSuite {
            archives: vec![
                "https://deb.debian.org/debian".to_string(),
                "https://ftp.debian.org/debian".to_string(),
            ],
            suite: "trixie".to_string(),
            files: vec![
                plan_file("InRelease", "inrelease", 10),
                plan_file("Release", "release", 9),
                plan_file("Release.gpg", "gpg", 8),
                plan_file("main/binary-amd64/Packages.xz", "packages", 7),
                plan_file("Contents-amd64.gz", "contents", 6),
            ],
            pool: vec![plan_file("pool/main/c/curl/curl_1_amd64.deb", "curl", 5)],
        }
    }

    #[test]
    fn a_plan_serves_each_suite_under_every_name_with_by_hash_and_pool() {
        let keyring = plan_file("unread", "keyring", 4);
        let plan = plan_snapshot(&[trixie()], Some(&keyring)).unwrap();
        let mut expected = Vec::new();
        for host in ["deb.debian.org", "ftp.debian.org"] {
            let dists = format!("{host}/debian/dists/trixie");
            expected.extend([
                (format!("{host}/debian/.agm-keyring"), "keyring"),
                (format!("{dists}/Contents-amd64.gz"), "contents"),
                (format!("{dists}/InRelease"), "inrelease"),
                (format!("{dists}/Release"), "release"),
                (format!("{dists}/Release.gpg"), "gpg"),
                (
                    format!("{dists}/by-hash/SHA256/{}", digest("contents")),
                    "contents",
                ),
                (format!("{dists}/main/binary-amd64/Packages.xz"), "packages"),
                (
                    format!(
                        "{dists}/main/binary-amd64/by-hash/SHA256/{}",
                        digest("packages")
                    ),
                    "packages",
                ),
                (
                    format!("{host}/debian/pool/main/c/curl/curl_1_amd64.deb"),
                    "curl",
                ),
            ]);
        }
        expected.sort();
        let got: Vec<(String, String)> = plan
            .iter()
            .map(|file| (file.path.clone(), file.sha256.clone()))
            .collect();
        let expected: Vec<(String, String)> = expected
            .into_iter()
            .map(|(path, tag)| (path, digest(tag)))
            .collect();
        assert_eq!(got, expected);
        assert_eq!(
            plan.iter()
                .find(|file| file.path.contains("/pool/"))
                .unwrap()
                .size,
            5
        );
        assert_eq!(
            served_suites(&[trixie()]),
            [
                "https://deb.debian.org/debian/dists/trixie",
                "https://ftp.debian.org/debian/dists/trixie"
            ]
        );
    }

    #[test]
    fn two_suites_share_their_pool_and_conflicts_are_refused() {
        // `trixie-updates` on the same archive: a `.deb` both list is
        // planned once.
        let mut updates = trixie();
        updates.suite = "trixie-updates".to_string();
        let plan = plan_snapshot(&[trixie(), updates.clone()], None).unwrap();
        let debs = plan
            .iter()
            .filter(|file| file.path.contains("/pool/"))
            .count();
        assert_eq!(debs, 2, "once per name");
        // The same path with another content is an error, not a choice.
        updates.pool[0].sha256 = digest("other");
        assert_eq!(
            plan_snapshot(&[trixie(), updates], None),
            Err(Error::TwoFiles {
                path: "deb.debian.org/debian/pool/main/c/curl/curl_1_amd64.deb".to_string()
            })
        );
        let mut bad = trixie();
        bad.archives = vec!["http://deb.debian.org/debian".to_string()];
        assert_eq!(
            plan_snapshot(&[bad], None),
            Err(Error::Archive {
                url: "http://deb.debian.org/debian".to_string()
            })
        );
    }

    const SHA: &str = "0af449bf29675c37a4c6e8eea44e731563bfb3b2d9c1f521529a255a6b40529b";

    fn stanza(directory: &str, checksum: &str) -> String {
        format!(
            "Package: p\nVersion: 1\nFiles:\n 41e498d3f318e9cc41f94806624b83c5 1 p.dsc\n\
             Checksums-Sha256:\n{checksum}\nDirectory: {directory}\nPriority: source\n"
        )
    }

    #[test]
    fn a_sources_stanza_gives_its_files_below_its_directory() {
        let text = format!(
            "# comment\n{}\n{}",
            stanza(
                "pool/main/p/p",
                &format!(" {SHA} 2568 p_1.dsc\n {SHA} 10 p_1.tar.xz")
            ),
            stanza("pool/main/q/q", &format!(" {SHA} 3 q.dsc"))
        );
        let entries = parse_sources(&text).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].directory, "pool/main/p/p");
        assert_eq!(
            entries[0]
                .files
                .iter()
                .map(|file| entries[0].path(file))
                .collect::<Vec<_>>(),
            ["pool/main/p/p/p_1.dsc", "pool/main/p/p/p_1.tar.xz"]
        );
        assert_eq!(entries[0].files[0].size, 2568);
        // The MD5 `Files` are not read.
        assert!(
            entries
                .iter()
                .flat_map(|entry| &entry.files)
                .all(|file| file.sha256 == SHA)
        );
        assert_eq!(parse_sources(""), Ok(Vec::new()));
    }

    #[test]
    fn a_sources_stanza_that_is_not_well_formed_is_refused() {
        let good = format!(" {SHA} 1 p.dsc");
        for (text, field) in [
            (stanza("/pool/p", &good), "Directory"),
            (stanza("pool/../etc", &good), "Directory"),
            (stanza("pool//p", &good), "Directory"),
            (
                stanza("pool/p", &format!(" {SHA} 1 ../p.dsc")),
                CHECKSUMS_SHA256,
            ),
            (
                stanza("pool/p", &format!(" {SHA} 1 a/p.dsc")),
                CHECKSUMS_SHA256,
            ),
            (
                stanza("pool/p", &format!(" {} 1 p.dsc", &SHA[1..])),
                CHECKSUMS_SHA256,
            ),
            (
                stanza("pool/p", &format!(" {SHA} x p.dsc")),
                CHECKSUMS_SHA256,
            ),
            (stanza("pool/p", &format!(" {SHA} 1")), CHECKSUMS_SHA256),
            (
                stanza("pool/p", &format!(" {SHA} 1 p.dsc extra")),
                CHECKSUMS_SHA256,
            ),
        ] {
            let error = parse_sources(&text).expect_err(&text);
            assert!(
                matches!(error, Error::Malformed { field: f, .. } if f == field),
                "{text}: {error}"
            );
        }
        for (text, field) in [
            (
                "Package: p\nVersion: 1\nDirectory: pool/p\n".to_string(),
                CHECKSUMS_SHA256,
            ),
            (
                format!("Package: p\nVersion: 1\nChecksums-Sha256:\n{good}\n"),
                "Directory",
            ),
            (
                format!("Version: 1\nDirectory: pool/p\nChecksums-Sha256:\n{good}\n"),
                "Package",
            ),
        ] {
            assert_eq!(
                parse_sources(&text),
                Err(Error::MissingField {
                    line: Some(1),
                    field
                }),
                "{text}"
            );
        }
    }

    /// The SHA-256 of a tag, as the archive writes it.
    fn digest(tag: &str) -> String {
        Hash::of(tag.as_bytes()).to_hex()
    }

    /// A `Release` file with the fields upstream writes, two
    /// architectures and two `SHA256` entries.
    fn release_text() -> String {
        format!(
            "Origin: Debian
Label: Debian
Suite: stable
Codename: trixie
Date: Sat, 01 Nov 2025 10:00:00 UTC
Architectures: amd64 arm64
Components: main contrib
Description: Debian 13.0 (trixie)
 More packages than you can shake a stick at.
MD5Sum:
 {} 1024 main/binary-amd64/Packages
 {} 2048 main/binary-arm64/Packages
SHA256:
 {} 1024 main/binary-amd64/Packages
 {} 2048 main/binary-arm64/Packages
",
            digest("md5-amd64"),
            digest("md5-arm64"),
            digest("Packages-amd64"),
            digest("Packages-arm64"),
        )
    }

    fn release() -> ReleaseFile {
        parse_release(&release_text()).expect("the release parses")
    }

    #[test]
    fn parses_a_release_with_two_architectures_and_two_indexes() {
        let release = release();
        assert_eq!(release.suite.as_deref(), Some("stable"));
        assert_eq!(release.codename.as_deref(), Some("trixie"));
        assert_eq!(
            release.date,
            Some("Sat, 01 Nov 2025 10:00:00 UTC".to_string())
        );
        assert_eq!(release.architectures, vec!["amd64", "arm64"]);
        assert_eq!(release.components, vec!["main", "contrib"]);
        assert_eq!(
            release.indexes,
            vec![
                ReleaseIndex {
                    path: "main/binary-amd64/Packages".to_string(),
                    sha256: digest("Packages-amd64"),
                    size: 1024,
                },
                ReleaseIndex {
                    path: "main/binary-arm64/Packages".to_string(),
                    sha256: digest("Packages-arm64"),
                    size: 2048,
                },
            ]
        );
    }

    #[test]
    fn tolerates_comments_blank_lines_and_indented_entries() {
        let text = format!(
            "# The Debian archive
Suite: stable

Codename: trixie
# A comment where a field could be
Architectures: amd64
Components: main

SHA256:
  {} 1024 main/binary-amd64/Packages
  # A comment inside the section
  {} 2048 main/binary-amd64/Packages.gz

",
            digest("Packages-amd64"),
            digest("Packages-gz"),
        );
        let release = parse_release(&text).expect("the release parses");
        assert_eq!(release.suite.as_deref(), Some("stable"));
        assert_eq!(release.date, None);
        assert_eq!(release.architectures, vec!["amd64"]);
        // The blank line inside the section does not end it.
        assert_eq!(release.indexes.len(), 2);
        assert_eq!(release.indexes[1].path, "main/binary-amd64/Packages.gz");
    }

    #[test]
    fn rejects_a_release_sha256_that_is_not_64_lowercase_hex() {
        for bad in [
            "z".repeat(64),
            digest("x").to_uppercase(),
            digest("x")[..63].to_string(),
        ] {
            let text = format!(
                "Suite: stable\nCodename: trixie\nArchitectures: amd64\nComponents: main\nSHA256:\n {bad} 10 main/binary-amd64/Packages\n"
            );
            assert!(
                matches!(
                    parse_release(&text),
                    Err(Error::Malformed { line: 6, field, .. }) if field == "SHA256"
                ),
                "accepted hash {bad:?}"
            );
        }
    }

    #[test]
    fn rejects_a_release_size_that_is_not_a_number() {
        let text = format!(
            "Suite: stable\nCodename: trixie\nArchitectures: amd64\nComponents: main\nSHA256:\n {} many main/binary-amd64/Packages\n",
            digest("Packages-amd64")
        );
        assert!(matches!(
            parse_release(&text),
            Err(Error::Malformed { line: 6, field: "SHA256", what }) if what == "expected a decimal byte count"
        ));
    }

    #[test]
    fn rejects_a_sha256_line_with_the_wrong_shape() {
        let text = format!(
            "Suite: stable\nCodename: trixie\nArchitectures: amd64\nComponents: main\nSHA256:\n {}\n",
            digest("Packages-amd64")
        );
        assert!(matches!(
            parse_release(&text),
            Err(Error::Malformed { line: 6, what, .. }) if what == "expected `<hash> <size> <path>`"
        ));
    }

    #[test]
    fn rejects_a_duplicate_index_path() {
        let text = format!(
            "Suite: stable\nCodename: trixie\nArchitectures: amd64\nComponents: main\nSHA256:\n {} 10 main/binary-amd64/Packages\n {} 20 main/binary-amd64/Packages\n",
            digest("Packages-amd64"),
            digest("Packages-amd64-again")
        );
        assert!(matches!(
            parse_release(&text),
            Err(Error::DuplicatePath { line: 7, path }) if path == "main/binary-amd64/Packages"
        ));
    }

    #[test]
    fn rejects_a_release_without_its_required_fields() {
        // One of `Suite` and `Codename` is enough (B15), as for apt.
        let text = "Codename: trixie\nArchitectures: amd64\nComponents: main\nSHA256:\n";
        let release = parse_release(text).unwrap();
        assert_eq!(
            (release.suite, release.codename.as_deref()),
            (None, Some("trixie"))
        );
        let text = "Suite: stable\nArchitectures: amd64\nComponents: main\nSHA256:\n";
        let release = parse_release(text).unwrap();
        assert_eq!(
            (release.suite.as_deref(), release.codename),
            (Some("stable"), None)
        );
        let text = "Architectures: amd64\nComponents: main\nSHA256:\n";
        assert!(matches!(
            parse_release(text),
            Err(Error::MissingField {
                line: None,
                field: "Suite or Codename"
            })
        ));
        let text = "Suite: stable\nCodename: trixie\nArchitectures: amd64\nComponents: main\n";
        assert!(matches!(
            parse_release(text),
            Err(Error::MissingField {
                line: None,
                field: "SHA256"
            })
        ));
    }

    /// A `Packages` index with two stanzas, comments and a `Filename` that
    /// starts with `/`.
    fn packages_text() -> String {
        format!(
            "Package: libc6
Source: glibc
Version: 2.41-12
Architecture: amd64
Maintainer: GNU Libc Maintainers <debian-glibc@lists.debian.org>
Installed-Size: 12846
Depends: libcrypt1 (>= 1:4.4.10-10)
Filename: pool/main/g/glibc/libc6_2.41-12_amd64.deb
Size: 2848120
SHA256: {}
Description: GNU C Library: Shared libraries
 The GNU C Library.

# A comment between stanzas.

Package: bash
Version: 5.2.37-2
Architecture: all
Filename: /pool/main/b/bash/bash_5.2.37-2_all.deb
Size: 1500000
SHA256: {}
",
            digest("libc6.deb"),
            digest("bash.deb"),
        )
    }

    #[test]
    fn source_and_built_using_are_read_strictly() {
        let entry = |source: &str, built_using: &str| PackageEntry {
            package: "libfoo1".to_string(),
            version: "1:2.0-3+b1".to_string(),
            architecture: "amd64".to_string(),
            filename: "pool/main/f/foo/libfoo1.deb".to_string(),
            sha256: "0".repeat(64),
            size: 1,
            relations: Relations::default(),
            source: source.to_string(),
            built_using: built_using.to_string(),
        };
        let pair = |name: &str, version: &str| (name.to_string(), version.to_string());
        assert_eq!(entry("", "").source(), Ok(pair("libfoo1", "1:2.0-3+b1")));
        assert_eq!(entry("foo", "").source(), Ok(pair("foo", "1:2.0-3+b1")));
        assert_eq!(
            entry("foo (1:2.0-3)", "").source(),
            Ok(pair("foo", "1:2.0-3"))
        );
        for bad in ["foo ()", "foo 1:2.0-3", "foo (1 2)"] {
            assert!(entry(bad, "").source().is_err(), "{bad}");
        }
        assert_eq!(
            entry("", "gcc-14 (= 14.2.0-19), rustc-web (= 1.85.0+dfsg1-1)").built_using(),
            Ok(vec![
                pair("gcc-14", "14.2.0-19"),
                pair("rustc-web", "1.85.0+dfsg1-1")
            ])
        );
        assert_eq!(entry("", "").built_using(), Ok(vec![]));
        for bad in ["gcc-14 (>= 14)", "gcc-14", "gcc-14 (= )"] {
            assert!(entry("", bad).built_using().is_err(), "{bad}");
        }
        // A binNMU's source has its own version; missing ones are reported.
        let source = |package: &str, version: &str| SourceEntry {
            package: package.to_string(),
            version: version.to_string(),
            directory: format!("pool/main/{package}"),
            files: Vec::new(),
            build_depends: String::new(),
        };
        let sources = vec![
            vec![source("foo", "1:2.0-3"), source("gcc-14", "14.2.0-19")],
            vec![source("foo", "1:2.0-3")],
        ];
        let binary = entry("foo (1:2.0-3)", "gcc-14 (= 14.2.0-19), gcc-13 (= 13.3.0-1)");
        let other = entry("bar", "");
        let selection = select_sources(&[&binary, &other, &binary], &sources).unwrap();
        assert_eq!(selection.selected, [(0, 0), (0, 1)]);
        assert_eq!(selection.missing, ["bar 1:2.0-3+b1 (source of libfoo1)"]);
        assert_eq!(
            selection.missing_built_using,
            ["gcc-13 13.3.0-1 (built into libfoo1)"]
        );
    }

    #[test]
    fn parses_a_packages_index_with_two_stanzas() {
        let packages = parse_packages(&packages_text()).expect("the index parses");
        assert_eq!(packages.len(), 2);
        assert_eq!(
            packages[0],
            PackageEntry {
                package: "libc6".to_string(),
                version: "2.41-12".to_string(),
                architecture: "amd64".to_string(),
                filename: "pool/main/g/glibc/libc6_2.41-12_amd64.deb".to_string(),
                sha256: digest("libc6.deb"),
                size: 2_848_120,
                relations: Relations {
                    depends: "libcrypt1 (>= 1:4.4.10-10)".to_string(),
                    ..Relations::default()
                },
                source: "glibc".to_string(),
                built_using: String::new(),
            }
        );
        assert_eq!(
            packages[0].source(),
            Ok(("glibc".to_string(), "2.41-12".to_string()))
        );
        assert_eq!(
            packages[1].source(),
            Ok(("bash".to_string(), "5.2.37-2".to_string()))
        );
        assert_eq!(packages[1].package, "bash");
        assert_eq!(packages[1].architecture, "all");
        assert_eq!(
            packages[1].filename,
            "/pool/main/b/bash/bash_5.2.37-2_all.deb"
        );
        assert_eq!(packages[1].sha256, digest("bash.deb"));
        assert_eq!(packages[1].size, 1_500_000);
    }

    #[test]
    fn rejects_a_stanza_missing_a_required_field() {
        let text = "Package: bash
Version: 5.2.37-2
Architecture: all
Filename: pool/main/b/bash/bash_5.2.37-2_all.deb
Size: 1500000
";
        assert!(matches!(
            parse_packages(text),
            Err(Error::MissingField {
                line: Some(1),
                field: "SHA256"
            })
        ));
        let text = format!(
            "Package: bash
Version: 5.2.37-2
Architecture: all
Filename: pool/main/b/bash/bash_5.2.37-2_all.deb
SHA256: {}
",
            digest("bash.deb")
        );
        assert!(matches!(
            parse_packages(&text),
            Err(Error::MissingField {
                line: Some(1),
                field: "Size"
            })
        ));
    }

    #[test]
    fn rejects_a_package_field_that_is_malformed() {
        let text = format!(
            "Package: bash
Version: 5.2.37-2
Architecture: all
Filename: pool/main/b/bash/bash_5.2.37-2_all.deb
Size: 1500000
SHA256: {}
",
            "z".repeat(64)
        );
        assert!(matches!(
            parse_packages(&text),
            Err(Error::Malformed {
                line: 1,
                field: "SHA256",
                ..
            })
        ));
        let text = format!(
            "Package: bash
Version: 5.2.37-2
Architecture: all
Filename: pool/main/b/bash/bash_5.2.37-2_all.deb
Size: big
SHA256: {}
",
            digest("bash.deb")
        );
        assert!(matches!(
            parse_packages(&text),
            Err(Error::Malformed { line: 1, field: "Size", what }) if what == "expected a decimal byte count"
        ));
    }

    #[test]
    fn an_empty_packages_index_has_no_stanzas() {
        assert_eq!(parse_packages(""), Ok(Vec::new()));
        assert_eq!(parse_packages("# nothing here\n\n\n"), Ok(Vec::new()));
    }
}
