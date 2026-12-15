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
//! - the snapshot plan: [`plan_snapshot`] for the suite's metadata and
//!   [`add_packages`] for the `pool/` files the indexes name.
//!
//! A snapshot path starts with the host the file is served from, because
//! the top level of a snapshot tree is the host name (protocol §3.3). A
//! snapshot therefore holds `dists/<suite>/...` and `pool/...` below every
//! archive host of its dist set. This crate does no network I/O: fetching
//! a file and checking the signature of `InRelease` are the caller's part.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use agm_core::store::Hash;

pub mod closure;
pub mod decompress;
pub mod select;
pub mod version;

pub use closure::{Closure, closure};
pub use decompress::{MAX_INDEX, decompress};
pub use select::{IndexChoice, Kind, OptionalKinds, select_indexes};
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
    /// The `Suite` field, e.g. `stable`.
    pub suite: String,
    /// The `Codename` field, e.g. `trixie`.
    pub codename: String,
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
/// [`Error::MissingField`] when `Suite`, `Codename`,
/// `Architectures`, `Components` or the `SHA256` section is absent,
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
    let suite = required(suite, "Suite")?;
    let codename = required(codename, "Codename")?;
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
    Ok(PackageEntry {
        package,
        version,
        architecture,
        filename,
        sha256,
        size,
        relations,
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
/// `<sha256> <size> <name>` each; every other field is ignored, `Files`
/// (MD5) among them.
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
    for (number, raw) in text.lines().enumerate() {
        let line = number + 1;
        if raw.trim().is_empty() {
            if let Some(done) = stanza.take() {
                entries.push(done.finish()?);
            }
            in_checksums = false;
            continue;
        }
        if raw.starts_with('#') {
            continue;
        }
        if raw.starts_with([' ', '\t']) {
            if in_checksums && let Some(current) = stanza.as_mut() {
                current.files.push(source_file(raw.trim(), line)?);
            }
            continue;
        }
        let Some((name, value)) = field_header(raw) else {
            in_checksums = false;
            continue;
        };
        let current = stanza.get_or_insert_with(|| SourceStanza::new(line));
        in_checksums = name == CHECKSUMS_SHA256;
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

/// A `Sources` stanza being read.
struct SourceStanza {
    start: usize,
    package: Option<String>,
    version: Option<String>,
    directory: Option<String>,
    checksums: bool,
    files: Vec<SourceFile>,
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

// ---------------------------------------------------------------------------
// snapshot plan
// ---------------------------------------------------------------------------

/// One raw file a snapshot carries (protocol §3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanFile {
    /// The path in the snapshot tree, starting with the host name.
    pub path: String,
    /// The SHA-256 the content must have, when the `Release` file names it.
    pub sha256: Option<String>,
    /// The byte length, when the `Release` file names it.
    pub size: Option<u64>,
}

/// The raw files of one apt snapshot and its `.agm-names` content
/// (protocol §3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AptPlan {
    /// The files, sorted by path.
    pub files: Vec<PlanFile>,
    /// Every package name of the `Packages` indexes added, sorted and
    /// unique, for the `.agm-names` leaf.
    pub names: Vec<String>,
}

/// Plan the metadata of one suite on one archive host (protocol §3.3).
///
/// The plan holds `dists/<suite>/InRelease`, `dists/<suite>/Release` and
/// every index the `SHA256` section names as `dists/<suite>/<path>`, all
/// below `host` and sorted by path. An index's hash and size come from the
/// `Release` file; the two files themselves have neither, so their
/// [`PlanFile::sha256`] and [`PlanFile::size`] are `None`.
///
/// [`AptPlan::names`] is empty until [`add_packages`] reads an index. The
/// caller adds the `pool/` files of each component and architecture it
/// mirrors with [`add_packages`], once per archive host.
#[must_use]
pub fn plan_snapshot(host: &str, release: &ReleaseFile) -> AptPlan {
    let base = format!("{host}/dists/{}", release.suite);
    let mut files = Vec::with_capacity(2 + release.indexes.len());
    for name in ["InRelease", "Release"] {
        files.push(PlanFile {
            path: format!("{base}/{name}"),
            sha256: None,
            size: None,
        });
    }
    for index in &release.indexes {
        files.push(PlanFile {
            path: format!("{base}/{}", index.path),
            sha256: Some(index.sha256.clone()),
            size: Some(index.size),
        });
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    AptPlan {
        files,
        names: Vec::new(),
    }
}

/// Add the `pool/` files of a `Packages` index to a plan (protocol §3.3).
///
/// Each entry adds `<host>/<Filename>` below `host`, with the entry's hash
/// and size. A leading `/` in `Filename` is stripped; apt writes the path
/// relative to the archive root either way. A path the plan already has is
/// added once, because a package of architecture `all` appears in the
/// `Packages` index of every architecture. The `Package` names are
/// collected in [`AptPlan::names`], sorted and unique.
///
/// A dist set spans hosts: the caller adds the indexes of `bookworm` from
/// `deb.debian.org` with that host, and the indexes of
/// `bookworm-security` from `security.debian.org` with that one, so every
/// host serves its own `pool/`. The plan stays sorted by path.
pub fn add_packages(plan: &mut AptPlan, packages: &[PackageEntry], host: &str) {
    let mut present: BTreeSet<String> = plan.files.iter().map(|file| file.path.clone()).collect();
    let mut names: BTreeSet<String> = plan.names.iter().cloned().collect();
    for entry in packages {
        let filename = entry.filename.trim_start_matches('/');
        let path = format!("{host}/{filename}");
        if present.insert(path.clone()) {
            plan.files.push(PlanFile {
                path,
                sha256: Some(entry.sha256.clone()),
                size: Some(entry.size),
            });
        }
        names.insert(entry.package.clone());
    }
    plan.files.sort_by(|left, right| left.path.cmp(&right.path));
    plan.names = names.into_iter().collect();
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(release.suite, "stable");
        assert_eq!(release.codename, "trixie");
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
    fn plan_snapshot_lists_inrelease_release_and_the_indexes() {
        let plan = plan_snapshot("deb.debian.org", &release());
        let paths: Vec<&str> = plan.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "deb.debian.org/dists/stable/InRelease",
                "deb.debian.org/dists/stable/Release",
                "deb.debian.org/dists/stable/main/binary-amd64/Packages",
                "deb.debian.org/dists/stable/main/binary-arm64/Packages",
            ]
        );
        assert_eq!(plan.files[0].sha256, None);
        assert_eq!(plan.files[0].size, None);
        assert_eq!(plan.files[1].sha256, None);
        assert_eq!(plan.files[1].size, None);
        assert_eq!(plan.files[2].sha256, Some(digest("Packages-amd64")));
        assert_eq!(plan.files[2].size, Some(1024));
        assert_eq!(plan.files[3].sha256, Some(digest("Packages-arm64")));
        assert_eq!(plan.files[3].size, Some(2048));
        assert_eq!(plan.names, Vec::<String>::new());
    }

    #[test]
    fn every_plan_path_starts_with_the_host_and_has_no_colon() {
        let plan = plan_snapshot("security.debian.org", &release());
        assert!(!plan.files.is_empty(), "the plan has dists files");
        for file in &plan.files {
            assert!(
                file.path.starts_with("security.debian.org/"),
                "path {:?} lacks the host",
                file.path
            );
            assert!(!file.path.contains(':'), "path {:?} has a colon", file.path);
        }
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
        assert_eq!(release.suite, "stable");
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
        let text = "Codename: trixie\nArchitectures: amd64\nComponents: main\nSHA256:\n";
        assert!(matches!(
            parse_release(text),
            Err(Error::MissingField {
                line: None,
                field: "Suite"
            })
        ));
        let text = "Suite: stable\nArchitectures: amd64\nComponents: main\nSHA256:\n";
        assert!(matches!(
            parse_release(text),
            Err(Error::MissingField {
                line: None,
                field: "Codename"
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
            }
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
    fn add_packages_adds_the_pool_files_and_the_names() {
        let packages = parse_packages(&packages_text()).expect("the index parses");
        let mut plan = plan_snapshot("deb.debian.org", &release());
        add_packages(&mut plan, &packages, "deb.debian.org");
        let libc6 = plan
            .files
            .iter()
            .find(|file| file.path.ends_with("libc6_2.41-12_amd64.deb"))
            .expect("the plan has libc6");
        assert_eq!(
            libc6.path,
            "deb.debian.org/pool/main/g/glibc/libc6_2.41-12_amd64.deb"
        );
        assert_eq!(libc6.sha256, Some(digest("libc6.deb")));
        assert_eq!(libc6.size, Some(2_848_120));
        let bash = plan
            .files
            .iter()
            .find(|file| file.path.ends_with("bash_5.2.37-2_all.deb"))
            .expect("the plan has bash");
        assert_eq!(
            bash.path,
            "deb.debian.org/pool/main/b/bash/bash_5.2.37-2_all.deb"
        );
        assert_eq!(bash.sha256, Some(digest("bash.deb")));
        assert_eq!(bash.size, Some(1_500_000));
        assert_eq!(plan.names, vec!["bash".to_string(), "libc6".to_string()]);
        // A package of architecture `all` in every architecture's index
        // still adds one file.
        let files = plan.files.len();
        add_packages(&mut plan, &packages, "deb.debian.org");
        assert_eq!(plan.files.len(), files);
        assert!(
            plan.files
                .windows(2)
                .all(|pair| pair[0].path < pair[1].path)
        );
    }

    #[test]
    fn add_packages_keeps_a_host_per_archive() {
        let main = [PackageEntry {
            package: "libc6".to_string(),
            version: "2.41-12".to_string(),
            architecture: "amd64".to_string(),
            filename: "pool/main/g/glibc/libc6_2.41-12_amd64.deb".to_string(),
            sha256: digest("libc6.deb"),
            size: 2_848_120,
            relations: Relations::default(),
        }];
        let updates = [
            PackageEntry {
                package: "libc6".to_string(),
                version: "2.41-12+deb13u1".to_string(),
                architecture: "amd64".to_string(),
                filename: "/pool/updates/main/g/glibc/libc6_2.41-12+deb13u1_amd64.deb".to_string(),
                sha256: digest("libc6-updates.deb"),
                size: 2_849_000,
                relations: Relations::default(),
            },
            PackageEntry {
                package: "bash".to_string(),
                version: "5.2.37-2+b1".to_string(),
                architecture: "amd64".to_string(),
                filename: "/pool/updates/main/b/bash/bash_5.2.37-2+b1_amd64.deb".to_string(),
                sha256: digest("bash-updates.deb"),
                size: 1_500_100,
                relations: Relations::default(),
            },
        ];
        let mut plan = plan_snapshot("deb.debian.org", &release());
        add_packages(&mut plan, &main, "deb.debian.org");
        add_packages(&mut plan, &updates, "security.debian.org");
        let security_paths: Vec<&str> = plan
            .files
            .iter()
            .map(|file| file.path.as_str())
            .filter(|path| path.starts_with("security.debian.org/"))
            .collect();
        assert_eq!(
            security_paths,
            vec![
                "security.debian.org/pool/updates/main/b/bash/bash_5.2.37-2+b1_amd64.deb",
                "security.debian.org/pool/updates/main/g/glibc/libc6_2.41-12+deb13u1_amd64.deb",
            ]
        );
        assert!(
            plan.files
                .iter()
                .any(|file| file.path == "deb.debian.org/pool/main/g/glibc/libc6_2.41-12_amd64.deb")
        );
        // The two indexes share names: one entry each, sorted.
        assert_eq!(plan.names, vec!["bash".to_string(), "libc6".to_string()]);
        for file in &plan.files {
            assert!(
                file.path.starts_with("deb.debian.org/")
                    || file.path.starts_with("security.debian.org/"),
                "path {:?} lacks a host",
                file.path
            );
            assert!(!file.path.contains(':'), "path {:?} has a colon", file.path);
        }
        assert!(
            plan.files
                .windows(2)
                .all(|pair| pair[0].path < pair[1].path)
        );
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
