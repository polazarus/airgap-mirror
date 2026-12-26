//! What an operator's exact inputs name (H4, DESIGN §7.3, decision 30):
//! `uv.lock`, `pylock.toml` (PEP 751) and requirement files whose every
//! line has its hashes, as pip's `--require-hashes` reads them
//! (`docs/refs/pypi.md` §5).
//!
//! Each gives the versions it wants of the projects on `PyPI`, for a
//! target matrix: a package only some environments need is wanted when
//! one target is such an environment. A marker is evaluated for each
//! target ([`Target::environment`]); one that names `extra` or
//! `dependency_groups`, which no target decides, holds. What an input
//! names that is not on `PyPI` (a git, path or other index source) is a
//! note, not an error.

use std::collections::{BTreeMap, BTreeSet};

use toml::{Table, Value};

use crate::marker::Marker;
use crate::name::normalize_name;
use crate::requirement::{Requirement, VersionOrUrl};
use crate::specifier::Operator;
use crate::tags::{Target, WheelName};
use crate::version::Version;
use crate::{Error, checked_sha256};

/// The index every input must name, when it names one.
const PYPI_SIMPLE: &str = "https://pypi.org/simple";

/// The extensions of an sdist, as pip knows them.
const SDIST_EXTENSIONS: [&str; 6] = [".tar.gz", ".zip", ".tar.bz2", ".tar.xz", ".tgz", ".tar"];

/// One file a lockfile names.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LockedFile {
    /// Its URL.
    pub url: String,
    /// Its file name: the last segment of the URL, or what the lockfile
    /// names it.
    pub filename: String,
    /// Its SHA-256, 64 lowercase hex characters.
    pub sha256: String,
    /// Its size, when the lockfile gives it.
    pub size: Option<u64>,
}

/// The files of a wanted version: those a lockfile names, or the hashes
/// a requirement file allows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WantedFiles {
    /// A lockfile's files that fit a target, sdists included.
    Locked(Vec<LockedFile>),
    /// The SHA-256s a hashed requirement allows; the files are the page's.
    Hashes(BTreeSet<String>),
    /// Every file of the version on its page that fits a target: a pin's
    /// closure. Yanked files only when `yanked`, for an exact pin.
    Fitting {
        /// Whether yanked files are taken.
        yanked: bool,
    },
}

/// One version an input wants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wanted {
    /// The project's normalized name.
    pub project: String,
    /// The version.
    pub version: Version,
    /// Its files.
    pub files: WantedFiles,
}

/// What an input wants, and what it names that is not taken.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inputs {
    /// The versions, in the input's order.
    pub wanted: Vec<Wanted>,
    /// The requirements of a requirement file without hashes: pins, to
    /// close over their dependencies.
    pub pins: Vec<Requirement>,
    /// What was left out, and why, one line each.
    pub notes: Vec<String>,
}

/// Whether a file of this name is an sdist.
#[must_use]
pub fn is_sdist(filename: &str) -> bool {
    let lower = filename.to_ascii_lowercase();
    SDIST_EXTENSIONS
        .iter()
        .any(|extension| lower.ends_with(extension))
}

/// Whether a file of this name is a wheel.
#[must_use]
pub fn is_wheel(filename: &str) -> bool {
    std::path::Path::new(filename)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("whl"))
}

/// The normalized project names a distribution file's name may be of: a
/// wheel's one name, or, for an sdist `<name>-<version>.<extension>`, the
/// part before each `-`, since a name may hold `-` too; empty for another
/// file or a name that is not a project's.
#[must_use]
pub fn file_projects(filename: &str) -> Vec<String> {
    if is_wheel(filename) {
        return filename
            .parse::<WheelName>()
            .ok()
            .and_then(|wheel| normalize_name(&wheel.name).ok())
            .into_iter()
            .collect();
    }
    let lower = filename.to_ascii_lowercase();
    let Some(extension) = SDIST_EXTENSIONS
        .iter()
        .find(|extension| lower.ends_with(*extension))
    else {
        return Vec::new();
    };
    let stem = &filename[..filename.len() - extension.len()];
    stem.match_indices('-')
        .filter_map(|(at, _)| normalize_name(&stem[..at]).ok())
        .collect()
}

/// The version of a file of `project` by its name: a wheel's, or an
/// sdist's `<name>-<version>.<extension>` whose name normalizes to
/// `project`; `None` for another file.
#[must_use]
pub fn file_version(filename: &str, project: &str) -> Option<Version> {
    if is_wheel(filename) {
        let wheel: WheelName = filename.parse().ok()?;
        return (normalize_name(&wheel.name).ok()? == project).then_some(wheel.version);
    }
    let lower = filename.to_ascii_lowercase();
    let extension = SDIST_EXTENSIONS
        .iter()
        .find(|extension| lower.ends_with(*extension))?;
    let stem = &filename[..filename.len() - extension.len()];
    stem.match_indices('-').find_map(|(at, _)| {
        let name = normalize_name(&stem[..at]).ok()?;
        (name == project)
            .then(|| stem[at + 1..].parse().ok())
            .flatten()
    })
}

/// Whether a file a target matrix needs: an sdist always, a wheel when a
/// target installs it, nothing else (eggs, installers).
///
/// # Errors
/// Returns [`Error::Syntax`] for a `.whl` whose name is not a wheel's.
pub fn fits(filename: &str, targets: &[Target]) -> Result<bool, Error> {
    if is_sdist(filename) {
        return Ok(true);
    }
    if !is_wheel(filename) {
        return Ok(false);
    }
    let wheel: WheelName = filename.parse()?;
    Ok(targets.iter().any(|target| target.installs(&wheel)))
}

/// Whether a marker holds for some target, or names what no target
/// decides.
fn holds(marker: &Marker, targets: &[Target]) -> bool {
    let text = marker.to_string();
    text.contains("extra")
        || text.contains("dependency_groups")
        || targets
            .iter()
            .any(|target| marker.evaluate(&target.environment()))
}

/// A lockfile error at `path`.
fn error(path: &str, what: impl Into<String>) -> Error {
    Error::Lockfile {
        path: path.to_string(),
        what: what.into(),
    }
}

/// A key's path below `path`.
fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

/// Refuse a key not in `allowed`.
fn check_keys(table: &Table, path: &str, allowed: &[&str]) -> Result<(), Error> {
    match table.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(key) => Err(error(&join(path, key), "a key this reader does not know")),
        None => Ok(()),
    }
}

/// An optional string.
fn string<'a>(table: &'a Table, path: &str, key: &str) -> Result<Option<&'a str>, Error> {
    match table.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(error(&join(path, key), "expected a string")),
    }
}

/// A required string.
fn required<'a>(table: &'a Table, path: &str, key: &str) -> Result<&'a str, Error> {
    string(table, path, key)?.ok_or_else(|| error(&join(path, key), "missing"))
}

/// An optional table.
fn table<'a>(value: Option<&'a Value>, path: &str) -> Result<Option<&'a Table>, Error> {
    match value {
        None => Ok(None),
        Some(Value::Table(table)) => Ok(Some(table)),
        Some(_) => Err(error(path, "expected a table")),
    }
}

/// An optional array of tables.
fn tables<'a>(value: Option<&'a Value>, path: &str) -> Result<Vec<&'a Table>, Error> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Value::Array(items) = value else {
        return Err(error(path, "expected an array of tables"));
    };
    items
        .iter()
        .enumerate()
        .map(|(at, item)| match item {
            Value::Table(table) => Ok(table),
            _ => Err(error(&format!("{path}[{at}]"), "expected a table")),
        })
        .collect()
}

/// An optional size.
fn size(table: &Table, path: &str) -> Result<Option<u64>, Error> {
    match table.get("size") {
        None => Ok(None),
        Some(Value::Integer(size)) => u64::try_from(*size)
            .map(Some)
            .map_err(|_| error(&join(path, "size"), "expected a size")),
        Some(_) => Err(error(&join(path, "size"), "expected an integer")),
    }
}

/// A marker, parsed.
fn marker(table: &Table, path: &str) -> Result<Option<Marker>, Error> {
    string(table, path, "marker")?
        .map(|text| {
            text.parse::<Marker>()
                .map_err(|problem| error(&join(path, "marker"), problem.to_string()))
        })
        .transpose()
}

/// A project name, normalized.
fn project(table: &Table, path: &str) -> Result<String, Error> {
    let name = required(table, path, "name")?;
    normalize_name(name).map_err(|problem| error(&join(path, "name"), problem.to_string()))
}

/// A version, parsed.
fn version(text: &str, path: &str) -> Result<Version, Error> {
    text.parse()
        .map_err(|problem: Error| error(path, problem.to_string()))
}

/// The last segment of a URL, without query or fragment.
fn url_filename(url: &str) -> &str {
    let url = url.split(['?', '#']).next().unwrap_or(url);
    url.rsplit('/').next().unwrap_or(url)
}

/// Whether `index` is `PyPI`'s simple index.
fn is_pypi(index: &str) -> bool {
    index.trim_end_matches('/') == PYPI_SIMPLE
}

/// Keep the files a target matrix needs.
fn needed(files: Vec<LockedFile>, targets: &[Target]) -> Result<Vec<LockedFile>, Error> {
    let mut kept = Vec::new();
    for file in files {
        if fits(&file.filename, targets)? {
            kept.push(file);
        }
    }
    Ok(kept)
}

// ---------------------------------------------------------------------------
// uv.lock
// ---------------------------------------------------------------------------

const UV_TOP: [&str; 10] = [
    "version",
    "revision",
    "requires-python",
    "resolution-markers",
    "supported-markers",
    "required-markers",
    "conflicts",
    "options",
    "manifest",
    "package",
];
const UV_PACKAGE: [&str; 10] = [
    "name",
    "version",
    "source",
    "resolution-markers",
    "dependencies",
    "optional-dependencies",
    "dev-dependencies",
    "sdist",
    "wheels",
    "metadata",
];
const UV_DEPENDENCY: [&str; 5] = ["name", "version", "source", "marker", "extra"];
const UV_FILE: [&str; 6] = ["url", "path", "filename", "hash", "size", "upload-time"];
const UV_SOURCES: [&str; 7] = [
    "registry",
    "virtual",
    "editable",
    "directory",
    "path",
    "git",
    "url",
];

/// One `[[package]]` of a `uv.lock`.
struct UvPackage<'a> {
    table: &'a Table,
    path: String,
    project: String,
    version: Option<&'a str>,
    source: &'a Table,
    /// Every dependency entry: of the package, of its extras and groups.
    edges: Vec<(String, &'a Table)>,
}

/// Read a `uv.lock` (format `version = 1`) for `targets`: every package
/// from `PyPI` that the workspace's packages reach, through dependencies,
/// extras and groups whose markers hold for a target; its sdist and the
/// wheels a target installs.
///
/// # Errors
/// Returns [`Error::Toml`] for text that is not TOML and
/// [`Error::Lockfile`] for a key this reader does not know, a missing or
/// mistyped one, another format version, or a dependency no package
/// matches.
pub fn parse_uv_lock(text: &str, targets: &[Target]) -> Result<Inputs, Error> {
    let top: Table = toml::from_str(text).map_err(|problem| Error::Toml(problem.to_string()))?;
    check_keys(&top, "", &UV_TOP)?;
    match top.get("version") {
        Some(Value::Integer(1)) => {}
        Some(_) => return Err(error("version", "only format 1 is read")),
        None => return Err(error("version", "missing")),
    }
    let mut packages = Vec::new();
    for (at, package) in tables(top.get("package"), "package")?
        .into_iter()
        .enumerate()
    {
        packages.push(uv_package(package, &format!("package[{at}]"))?);
    }
    let mut by_name: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (at, package) in packages.iter().enumerate() {
        by_name.entry(&package.project).or_default().push(at);
    }
    // The workspace's own packages are the roots.
    let mut reached: BTreeSet<usize> = (0..packages.len())
        .filter(|&at| !packages[at].source.contains_key("registry"))
        .collect();
    let mut queue: Vec<usize> = reached.iter().copied().collect();
    while let Some(at) = queue.pop() {
        for (path, edge) in &packages[at].edges {
            if !marker(edge, path)?.is_none_or(|marker| holds(&marker, targets)) {
                continue;
            }
            for next in uv_matches(&packages, &by_name, edge, path)? {
                if reached.insert(next) {
                    queue.push(next);
                }
            }
        }
    }
    let mut inputs = Inputs::default();
    for at in reached {
        uv_wanted(&packages[at], targets, &mut inputs)?;
    }
    Ok(inputs)
}

/// Read one `[[package]]`.
fn uv_package<'a>(package: &'a Table, path: &str) -> Result<UvPackage<'a>, Error> {
    check_keys(package, path, &UV_PACKAGE)?;
    let project = project(package, path)?;
    let version = string(package, path, "version")?;
    let source = table(package.get("source"), &join(path, "source"))?
        .ok_or_else(|| error(&join(path, "source"), "missing"))?;
    check_keys(source, &join(path, "source"), &UV_SOURCES)?;
    if source.len() != 1 {
        return Err(error(&join(path, "source"), "expected one kind of source"));
    }
    let mut edges = Vec::new();
    let key = join(path, "dependencies");
    for (at, edge) in tables(package.get("dependencies"), &key)?
        .into_iter()
        .enumerate()
    {
        edges.push((format!("{key}[{at}]"), edge));
    }
    for group in ["optional-dependencies", "dev-dependencies"] {
        let key = join(path, group);
        let Some(groups) = table(package.get(group), &key)? else {
            continue;
        };
        for (name, list) in groups {
            let key = join(&key, name);
            for (at, edge) in tables(Some(list), &key)?.into_iter().enumerate() {
                edges.push((format!("{key}[{at}]"), edge));
            }
        }
    }
    for (path, edge) in &edges {
        check_keys(edge, path, &UV_DEPENDENCY)?;
    }
    Ok(UvPackage {
        table: package,
        path: path.to_string(),
        project,
        version,
        source,
        edges,
    })
}

/// The packages a dependency entry names: by name, and by version and
/// source when it gives them.
fn uv_matches(
    packages: &[UvPackage<'_>],
    by_name: &BTreeMap<&str, Vec<usize>>,
    edge: &Table,
    path: &str,
) -> Result<Vec<usize>, Error> {
    let name = project(edge, path)?;
    let version = string(edge, path, "version")?;
    let source = table(edge.get("source"), &join(path, "source"))?;
    let found: Vec<usize> = by_name
        .get(name.as_str())
        .into_iter()
        .flatten()
        .copied()
        .filter(|&at| version.is_none_or(|version| packages[at].version == Some(version)))
        .filter(|&at| source.is_none_or(|source| packages[at].source == source))
        .collect();
    if found.is_empty() {
        return Err(error(path, format!("no package {name} in the lockfile")));
    }
    Ok(found)
}

/// What one reached package wants.
fn uv_wanted(
    package: &UvPackage<'_>,
    targets: &[Target],
    inputs: &mut Inputs,
) -> Result<(), Error> {
    let path = &package.path;
    let Some(index) = string(package.source, &join(path, "source"), "registry")? else {
        if !package.source.contains_key("virtual") && !package.source.contains_key("editable") {
            inputs.notes.push(format!(
                "{}: not from an index, not mirrored",
                package.project
            ));
        }
        return Ok(());
    };
    if !is_pypi(index) {
        inputs.notes.push(format!(
            "{}: from {index}, not PyPI, not mirrored",
            package.project
        ));
        return Ok(());
    }
    let text = package
        .version
        .ok_or_else(|| error(&join(path, "version"), "missing"))?;
    let version = version(text, &join(path, "version"))?;
    let mut files = Vec::new();
    if let Some(sdist) = table(package.table.get("sdist"), &join(path, "sdist"))? {
        files.push(uv_file(sdist, &join(path, "sdist"))?);
    }
    let key = join(path, "wheels");
    for (at, wheel) in tables(package.table.get("wheels"), &key)?
        .into_iter()
        .enumerate()
    {
        files.push(uv_file(wheel, &format!("{key}[{at}]"))?);
    }
    inputs.wanted.push(Wanted {
        project: package.project.clone(),
        version,
        files: WantedFiles::Locked(needed(files, targets)?),
    });
    Ok(())
}

/// One file of a `uv.lock`: a URL with its `sha256:` hash.
fn uv_file(file: &Table, path: &str) -> Result<LockedFile, Error> {
    check_keys(file, path, &UV_FILE)?;
    let url = string(file, path, "url")?
        .ok_or_else(|| error(&join(path, "url"), "a file without a URL is not mirrored"))?;
    let hash = required(file, path, "hash")?;
    let sha256 = hash
        .strip_prefix("sha256:")
        .ok_or_else(|| error(&join(path, "hash"), "expected sha256:<hex>"))?;
    let sha256 = checked_sha256(sha256, &join(path, "hash"))?;
    let filename = string(file, path, "filename")?.unwrap_or_else(|| url_filename(url));
    Ok(LockedFile {
        url: url.to_string(),
        filename: filename.to_string(),
        sha256,
        size: size(file, path)?,
    })
}

// ---------------------------------------------------------------------------
// pylock.toml
// ---------------------------------------------------------------------------

const PYLOCK_TOP: [&str; 9] = [
    "lock-version",
    "environments",
    "requires-python",
    "extras",
    "dependency-groups",
    "default-groups",
    "created-by",
    "packages",
    "tool",
];
const PYLOCK_PACKAGE: [&str; 13] = [
    "name",
    "version",
    "marker",
    "requires-python",
    "dependencies",
    "index",
    "vcs",
    "directory",
    "archive",
    "sdist",
    "wheels",
    "attestation-identities",
    "tool",
];
const PYLOCK_FILE: [&str; 6] = ["name", "upload-time", "url", "path", "size", "hashes"];

/// Read a `pylock.toml` (PEP 751, `lock-version` 1.x) for `targets`: each
/// package whose `marker` holds for a target, from `PyPI` (its `index`, or
/// none); its sdist and the wheels a target installs. Its `vcs`,
/// `directory` and `archive` packages, and files given by `path` only,
/// are notes.
///
/// # Errors
/// As [`parse_uv_lock`]; a file must have a `sha256` among its `hashes`.
pub fn parse_pylock(text: &str, targets: &[Target]) -> Result<Inputs, Error> {
    let top: Table = toml::from_str(text).map_err(|problem| Error::Toml(problem.to_string()))?;
    check_keys(&top, "", &PYLOCK_TOP)?;
    let lock_version = required(&top, "", "lock-version")?;
    if lock_version.split('.').next() != Some("1") {
        return Err(error("lock-version", "only major version 1 is read"));
    }
    required(&top, "", "created-by")?;
    let mut inputs = Inputs::default();
    let listed = top
        .get("packages")
        .ok_or_else(|| error("packages", "missing"))?;
    for (at, package) in tables(Some(listed), "packages")?.into_iter().enumerate() {
        pylock_package(package, &format!("packages[{at}]"), targets, &mut inputs)?;
    }
    Ok(inputs)
}

/// What one `[[packages]]` wants.
fn pylock_package(
    package: &Table,
    path: &str,
    targets: &[Target],
    inputs: &mut Inputs,
) -> Result<(), Error> {
    check_keys(package, path, &PYLOCK_PACKAGE)?;
    let project = project(package, path)?;
    if !marker(package, path)?.is_none_or(|marker| holds(&marker, targets)) {
        return Ok(());
    }
    if let Some(index) = string(package, path, "index")?
        && !is_pypi(index)
    {
        inputs
            .notes
            .push(format!("{project}: from {index}, not PyPI, not mirrored"));
        return Ok(());
    }
    if ["vcs", "directory", "archive"]
        .iter()
        .any(|key| package.contains_key(*key))
    {
        inputs
            .notes
            .push(format!("{project}: not from an index, not mirrored"));
        return Ok(());
    }
    let text = required(package, path, "version")?;
    let version = version(text, &join(path, "version"))?;
    let mut files = Vec::new();
    if let Some(sdist) = table(package.get("sdist"), &join(path, "sdist"))? {
        files.extend(pylock_file(sdist, &join(path, "sdist"), &project, inputs)?);
    }
    let key = join(path, "wheels");
    for (at, wheel) in tables(package.get("wheels"), &key)?.into_iter().enumerate() {
        files.extend(pylock_file(
            wheel,
            &format!("{key}[{at}]"),
            &project,
            inputs,
        )?);
    }
    inputs.wanted.push(Wanted {
        project,
        version,
        files: WantedFiles::Locked(needed(files, targets)?),
    });
    Ok(())
}

/// One file of a `pylock.toml`; `None` when it has a `path` and no URL.
fn pylock_file(
    file: &Table,
    path: &str,
    project: &str,
    inputs: &mut Inputs,
) -> Result<Option<LockedFile>, Error> {
    check_keys(file, path, &PYLOCK_FILE)?;
    let Some(url) = string(file, path, "url")? else {
        inputs
            .notes
            .push(format!("{project}: a file without a URL, not mirrored"));
        return Ok(None);
    };
    let key = join(path, "hashes");
    let hashes = table(file.get("hashes"), &key)?.ok_or_else(|| error(&key, "missing"))?;
    let sha256 = string(hashes, &key, "sha256")?
        .ok_or_else(|| error(&key, "agm checks files by their sha256, which is missing"))?;
    let sha256 = checked_sha256(sha256, &join(&key, "sha256"))?;
    let filename = string(file, path, "name")?.unwrap_or_else(|| url_filename(url));
    Ok(Some(LockedFile {
        url: url.to_string(),
        filename: filename.to_string(),
        sha256,
        size: size(file, path)?,
    }))
}

// ---------------------------------------------------------------------------
// requirement files with hashes
// ---------------------------------------------------------------------------

/// Read a requirement file. A requirement with `--hash=sha256:` options
/// is `name==version`, as pip's `--require-hashes` reads one (what `uv pip
/// compile --generate-hashes` and `uv export` write), and taken exactly;
/// one without is a pin ([`Inputs::pins`]). The file is read as pip does:
/// lines joined at a final `\`, comments from a `#` at the start or after
/// a space; of pip's options only `--require-hashes` and an index that is
/// `PyPI`'s (`-i`, `--index-url`). A requirement whose marker holds for no
/// target is left out.
///
/// # Errors
/// Returns [`Error::Lockfile`] naming the line of another option, of a
/// URL requirement, or of a requirement with hashes that is not one exact
/// version.
pub fn parse_hashed_requirements(text: &str, targets: &[Target]) -> Result<Inputs, Error> {
    let mut inputs = Inputs::default();
    let mut logical = String::new();
    let mut first = 0;
    for (at, line) in text.lines().enumerate() {
        if logical.is_empty() {
            first = at + 1;
        }
        if let Some(head) = line.strip_suffix('\\') {
            logical.push_str(head);
            logical.push(' ');
            continue;
        }
        logical.push_str(line);
        let line = std::mem::take(&mut logical);
        requirement_line(&line, &format!("line {first}"), targets, &mut inputs)?;
    }
    if !logical.is_empty() {
        requirement_line(&logical, &format!("line {first}"), targets, &mut inputs)?;
    }
    Ok(inputs)
}

/// Text without its comment: from a `#` at the start or after a space.
fn without_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let cut = (0..bytes.len())
        .find(|&at| bytes[at] == b'#' && (at == 0 || bytes[at - 1].is_ascii_whitespace()));
    cut.map_or(line, |at| &line[..at])
}

/// Where a requirement's options start: the first ` -` outside quotes.
fn options_start(line: &str) -> usize {
    let mut quote = None;
    let bytes = line.as_bytes();
    for (at, &byte) in bytes.iter().enumerate() {
        match quote {
            Some(open) if byte == open => quote = None,
            None if byte == b'"' || byte == b'\'' => quote = Some(byte),
            None if byte == b'-' && at > 0 && bytes[at - 1].is_ascii_whitespace() => {
                return at;
            }
            Some(_) | None => {}
        }
    }
    line.len()
}

/// One logical line.
fn requirement_line(
    line: &str,
    path: &str,
    targets: &[Target],
    inputs: &mut Inputs,
) -> Result<(), Error> {
    let line = without_comment(line).trim();
    if line.is_empty() {
        return Ok(());
    }
    if line.starts_with('-') {
        return file_option(line, path);
    }
    let split = options_start(line);
    let requirement: Requirement = line[..split]
        .trim()
        .parse()
        .map_err(|problem: Error| error(path, problem.to_string()))?;
    let mut hashes = BTreeSet::new();
    let mut words = line[split..].split_whitespace();
    while let Some(word) = words.next() {
        let hash = match word.strip_prefix("--hash") {
            Some("") => words.next().unwrap_or_default(),
            Some(rest) => rest.strip_prefix('=').unwrap_or_default(),
            None => {
                return Err(error(
                    path,
                    format!("{word}: an option this reader does not take"),
                ));
            }
        };
        let hex = hash
            .strip_prefix("sha256:")
            .ok_or_else(|| error(path, "agm checks files by --hash=sha256:<hex>"))?;
        let hex = checked_sha256(hex, path).map_err(|_| {
            error(
                path,
                "--hash: expected sha256:<64 lowercase hex characters>",
            )
        })?;
        hashes.insert(hex);
    }
    let VersionOrUrl::Specifiers(specifiers) = &requirement.version_or_url else {
        return Err(error(path, "a URL requirement is not mirrored"));
    };
    if hashes.is_empty() {
        // A pin, closed over its dependencies for each target.
        inputs.pins.push(requirement);
        return Ok(());
    }
    if !requirement
        .marker
        .as_ref()
        .is_none_or(|marker| holds(marker, targets))
    {
        return Ok(());
    }
    let exact = match specifiers.clauses() {
        [clause] if matches!(clause.operator(), Operator::Equal) => clause
            .version()
            .filter(|_| !clause.to_string().ends_with(".*")),
        _ => None,
    };
    let Some(version) = exact else {
        return Err(error(
            path,
            "a requirement with hashes must be one exact version (==)",
        ));
    };
    inputs.wanted.push(Wanted {
        project: normalize_name(&requirement.name)
            .map_err(|problem| error(path, problem.to_string()))?,
        version: version.clone(),
        files: WantedFiles::Hashes(hashes),
    });
    Ok(())
}

/// A line of options: those that change nothing here.
fn file_option(line: &str, path: &str) -> Result<(), Error> {
    let mut words = line.split_whitespace();
    let option = words.next().unwrap_or_default();
    let (name, value) = match option.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (option, words.next()),
    };
    match name {
        "--require-hashes" if value.is_none() => Ok(()),
        "-i" | "--index-url" if value.is_some_and(is_pypi) => Ok(()),
        "-i" | "--index-url" => Err(error(path, "an index that is not PyPI's")),
        _ => Err(error(
            path,
            format!("{name}: an option this reader does not take"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::file_projects;

    #[test]
    fn a_files_project_is_its_wheels_or_each_sdist_prefix() {
        assert_eq!(
            file_projects("Typing_Extensions-4.12.2-py3-none-any.whl"),
            vec!["typing-extensions".to_string()]
        );
        assert_eq!(
            file_projects("my-pkg-1.0.tar.gz"),
            vec!["my".to_string(), "my-pkg".to_string()]
        );
        assert_eq!(file_projects("setup.exe"), Vec::<String>::new());
        assert_eq!(file_projects("bad-1.0-x.whl"), Vec::<String>::new());
    }
}
