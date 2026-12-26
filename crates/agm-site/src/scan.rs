//! `agm status --scan DIR...` (protocol §4.3 `scan`, §11.2, I7): what the
//! projects below some directories pin, filtered so that only public names
//! leave the air gap.
//!
//! Below each directory, without following a symbolic link and skipping
//! `.git`, `target`, `node_modules` and virtual environments, it reads:
//!
//! - `Cargo.lock`: each crates.io package's name and version (`cargo`), and
//!   each git package's repository URL and commit (`cargo-git`);
//! - `uv.lock`: each package from `PyPI`'s index (`pypi`);
//! - `requirements*.txt`: each exact `name==version` requirement (`pypi`);
//! - `rust-toolchain.toml`, or a legacy `rust-toolchain`: its channel
//!   (`rust-toolchain`);
//! - `.python-version`: each version it names (`python`).
//!
//! A crate or a project is kept only when it is a public name the site's
//! mirror lists (`.agm-names`, [`crate::wish::WishFilter::is_public`]); a
//! git repository only on a host the site serves, matching a pattern of
//! `<store>/scan-allow.txt` (none by default) and no redact pattern; a
//! toolchain or a Python version unless a redact pattern matches it. No
//! file path is kept. A file that cannot be read is a note, for the
//! operator only.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use agm_core::report::Scan;
use agm_core::root::Kind;

use crate::wish::WishFilter;

/// The allow-list of git repositories below the store.
pub const ALLOW_FILE: &str = "scan-allow.txt";

/// The largest file read.
pub const MAX_FILE: u64 = 16 << 20;

/// The most directory entries visited over a scan.
pub const MAX_VISITED: usize = 1_000_000;

/// The deepest directory visited, below a scanned one.
pub const MAX_DEPTH: usize = 32;

/// Directories never entered: version control, build output, installed
/// packages.
const SKIPPED: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".venv",
    "venv",
    "node_modules",
    "target",
    "__pycache__",
];

/// What a scan found: the entries that may leave, and notes for the
/// operator.
#[derive(Debug, Default)]
pub struct Scanned {
    /// The entries, sorted and each once.
    pub scan: Scan,
    /// How many entries were left out as not public, not allowed or
    /// redacted.
    pub left_out: usize,
    /// The files that could not be read, and why.
    pub notes: Vec<String>,
}

/// What every file found names, before filtering.
#[derive(Default)]
struct Found {
    cargo: BTreeSet<(String, String)>,
    cargo_git: BTreeSet<(String, String)>,
    pypi: BTreeSet<(String, String)>,
    rust_toolchain: BTreeSet<String>,
    python: BTreeSet<String>,
}

/// `agm status --scan`: scan `dirs` for the site at `store_dir`, with the
/// filter of its live snapshots.
///
/// # Errors
/// Returns [`Error::Setup`](crate::Error::Setup) when the site cannot be
/// opened, and [`Error::Report`](crate::Error::Report) as [`scan`].
pub fn run(store_dir: &Path, dirs: &[PathBuf]) -> Result<Scanned, crate::Error> {
    let filter = {
        let (site, _, _) = crate::site::open_site(store_dir)?;
        WishFilter::load(store_dir, &site).map_err(crate::Error::Report)?
    };
    scan(store_dir, &filter, dirs).map_err(crate::Error::Report)
}

/// The lines `agm status --scan` prints: `cargo <name> <version>`,
/// `cargo-git <url> <commit>`, `pypi <name> <version>`, `rust-toolchain
/// <version>`, `python <version>`.
#[must_use]
pub fn lines(scan: &Scan) -> Vec<String> {
    let mut lines = Vec::new();
    let pairs = [
        ("cargo", &scan.cargo),
        ("cargo-git", &scan.cargo_git),
        ("pypi", &scan.pypi),
    ];
    for (what, entries) in pairs {
        lines.extend(entries.iter().map(|[a, b]| format!("{what} {a} {b}")));
    }
    lines.extend(
        scan.rust_toolchain
            .iter()
            .map(|v| format!("rust-toolchain {v}")),
    );
    lines.extend(scan.python.iter().map(|v| format!("python {v}")));
    lines
}

/// Scan `dirs` for the site at `store_dir`, filtered by `filter`.
///
/// # Errors
/// Returns the message for stderr when a directory cannot be listed, the
/// allow-list cannot be read, or the scan has more entries than a report
/// carries.
pub fn scan(store_dir: &Path, filter: &WishFilter, dirs: &[PathBuf]) -> Result<Scanned, String> {
    let allow = crate::wish::read_patterns(&store_dir.join(ALLOW_FILE))?;
    let mut found = Found::default();
    let mut notes = Vec::new();
    let mut visited = 0;
    for dir in dirs {
        if !dir.is_dir() {
            return Err(format!("{}: not a directory", dir.display()));
        }
        walk(dir, 0, &mut visited, &mut found, &mut notes)?;
    }
    let mut scanned = Scanned {
        notes,
        ..Scanned::default()
    };
    let mut keep = |kept: bool| {
        if !kept {
            scanned.left_out += 1;
        }
        kept
    };
    let mut scan = Scan::default();
    for (name, version) in found.cargo {
        if keep(filter.is_public(Kind::Cargo, &name) && is_entry(&name, &version)) {
            scan.cargo.push([name, version]);
        }
    }
    for (url, commit) in found.cargo_git {
        let host = url
            .strip_prefix("https://")
            .and_then(|rest| rest.split('/').next())
            .unwrap_or_default();
        let bare = url.trim_start_matches("https://");
        let allowed = allow
            .iter()
            .any(|pattern| agm_core::glob::matches(pattern, bare));
        if keep(
            filter.serves(host)
                && allowed
                && !filter.redacted(bare)
                && agm_core::volume::is_object_id(&commit),
        ) {
            scan.cargo_git.push([url, commit]);
        }
    }
    for (name, version) in found.pypi {
        if keep(filter.is_public(Kind::Pypi, &name) && is_entry(&name, &version)) {
            scan.pypi.push([name, version]);
        }
    }
    for version in found.rust_toolchain {
        if keep(agm_core::report::is_version_text(&version) && !filter.redacted(&version)) {
            scan.rust_toolchain.push(version);
        }
    }
    for version in found.python {
        if keep(agm_core::report::is_version_text(&version) && !filter.redacted(&version)) {
            scan.python.push(version);
        }
    }
    scan.validate()
        .map_err(|error| format!("the scan: {error}"))?;
    scanned.scan = scan;
    Ok(scanned)
}

/// Whether `name` and `version` fit a report's entry.
fn is_entry(name: &str, version: &str) -> bool {
    !name.is_empty() && name.len() <= 128 && agm_core::report::is_version_text(version)
}

/// Visit `dir`, reading the files a scan knows; a directory or a file
/// that cannot be read is a note.
///
/// # Errors
/// Returns the message for stderr past [`MAX_VISITED`] entries.
fn walk(
    dir: &Path,
    depth: usize,
    visited: &mut usize,
    found: &mut Found,
    notes: &mut Vec<String>,
) -> Result<(), String> {
    let listed = fs::read_dir(dir).and_then(Iterator::collect::<Result<Vec<_>, _>>);
    let mut entries: Vec<fs::DirEntry> = match listed {
        Ok(entries) => entries,
        Err(error) => {
            notes.push(format!("{}: not read: {error}", dir.display()));
            return Ok(());
        }
    };
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        *visited += 1;
        if *visited > MAX_VISITED {
            return Err(format!(
                "more than {MAX_VISITED} entries: scan smaller directories"
            ));
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        // A link is not followed: it could lead out of the directory.
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if depth < MAX_DEPTH && !SKIPPED.contains(&name.as_str()) {
                walk(&path, depth + 1, visited, found, notes)?;
            }
            continue;
        }
        if !kind.is_file() || reader(&name).is_none() {
            continue;
        }
        if let Err(note) = read_file(&path, &name, found) {
            notes.push(format!("{}: not read: {note}", path.display()));
        }
    }
    Ok(())
}

/// The reader of a file named `name`, if a scan reads it.
type Reader = fn(&str, &mut Found) -> Result<(), String>;

fn reader(name: &str) -> Option<Reader> {
    Some(match name {
        "Cargo.lock" => cargo_lock,
        "uv.lock" => uv_lock,
        "rust-toolchain.toml" => rust_toolchain_toml,
        "rust-toolchain" => rust_toolchain_legacy,
        ".python-version" => python_version,
        _ if name.starts_with("requirements")
            && Path::new(name)
                .extension()
                .is_some_and(|extension| extension == "txt") =>
        {
            requirements
        }
        _ => return None,
    })
}

/// Read the file at `path` with the reader for `name`.
fn read_file(path: &Path, name: &str, found: &mut Found) -> Result<(), String> {
    let read = reader(name).ok_or("not a file a scan reads")?;
    let bytes = agm_core::fsio::read_bounded(path, MAX_FILE).map_err(|error| error.to_string())?;
    let text = String::from_utf8(bytes).map_err(|_| "not UTF-8".to_string())?;
    read(&text, found)
}

/// The `[[package]]` tables of a TOML lockfile.
fn packages(text: &str) -> Result<Vec<toml::Table>, String> {
    let top: toml::Table = toml::from_str(text).map_err(|error| error.to_string())?;
    let Some(list) = top.get("package") else {
        return Ok(Vec::new());
    };
    let list = list.as_array().ok_or("`package` is not an array")?;
    Ok(list
        .iter()
        .filter_map(|item| item.as_table().cloned())
        .collect())
}

/// A string field of `table`.
fn text<'a>(table: &'a toml::Table, key: &str) -> Option<&'a str> {
    table.get(key).and_then(toml::Value::as_str)
}

/// `Cargo.lock`: crates.io packages and git packages.
fn cargo_lock(text_: &str, found: &mut Found) -> Result<(), String> {
    for package in packages(text_)? {
        let (Some(name), Some(version)) = (text(&package, "name"), text(&package, "version"))
        else {
            continue;
        };
        match text(&package, "source") {
            Some(
                "registry+https://github.com/rust-lang/crates.io-index"
                | "sparse+https://index.crates.io/",
            ) => {
                found.cargo.insert((name.to_string(), version.to_string()));
            }
            Some(source) if source.starts_with("git+https://") => {
                let Some((url, commit)) = source["git+".len()..].rsplit_once('#') else {
                    continue;
                };
                let url = url.split('?').next().unwrap_or(url);
                found
                    .cargo_git
                    .insert((url.to_string(), commit.to_string()));
            }
            _ => {}
        }
    }
    Ok(())
}

/// `uv.lock`: packages from `PyPI`'s index.
fn uv_lock(text_: &str, found: &mut Found) -> Result<(), String> {
    for package in packages(text_)? {
        let from_pypi = package
            .get("source")
            .and_then(toml::Value::as_table)
            .and_then(|source| text(source, "registry"))
            .is_some_and(|registry| registry.trim_end_matches('/') == "https://pypi.org/simple");
        if let (true, Some(name), Some(version)) =
            (from_pypi, text(&package, "name"), text(&package, "version"))
        {
            pypi(found, name, version);
        }
    }
    Ok(())
}

/// A `PyPI` project and version, its name normalized.
fn pypi(found: &mut Found, name: &str, version: &str) {
    if let Ok(name) = agm_src_pypi::normalize_name(name) {
        found.pypi.insert((name, version.to_string()));
    }
}

/// `requirements*.txt`: each exact `name==version`, extras, markers,
/// hashes and comments aside; options and other requirements skipped.
#[allow(
    clippy::unnecessary_wraps,
    reason = "every reader has the `Reader` signature, and this one never fails"
)]
fn requirements(text_: &str, found: &mut Found) -> Result<(), String> {
    for line in text_.replace("\\\n", " ").lines() {
        let line = line.split(" #").next().unwrap_or_default().trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('-') {
            continue;
        }
        let requirement = line.split(';').next().unwrap_or_default();
        let requirement = requirement.split_whitespace().next().unwrap_or_default();
        let Some((name, version)) = requirement.split_once("==") else {
            continue;
        };
        if version.starts_with('=') || version.contains(['*', ',']) {
            continue;
        }
        let name = name.split('[').next().unwrap_or_default().trim();
        pypi(found, name, version.trim());
    }
    Ok(())
}

/// `rust-toolchain.toml`: `[toolchain] channel`.
fn rust_toolchain_toml(text_: &str, found: &mut Found) -> Result<(), String> {
    let top: toml::Table = toml::from_str(text_).map_err(|error| error.to_string())?;
    if let Some(channel) = top
        .get("toolchain")
        .and_then(toml::Value::as_table)
        .and_then(|toolchain| text(toolchain, "channel"))
    {
        found.rust_toolchain.insert(channel.to_string());
    }
    Ok(())
}

/// A legacy `rust-toolchain`: its first line, or TOML like the new file.
fn rust_toolchain_legacy(text_: &str, found: &mut Found) -> Result<(), String> {
    if text_.contains('[') {
        return rust_toolchain_toml(text_, found);
    }
    if let Some(line) = text_.lines().map(str::trim).find(|line| !line.is_empty()) {
        found.rust_toolchain.insert(line.to_string());
    }
    Ok(())
}

/// `.python-version`: each version, comments aside.
#[allow(
    clippy::unnecessary_wraps,
    reason = "every reader has the `Reader` signature, and this one never fails"
)]
fn python_version(text_: &str, found: &mut Found) -> Result<(), String> {
    for line in text_.lines().map(str::trim) {
        if !line.is_empty() && !line.starts_with('#') {
            found.python.insert(line.to_string());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tree with public and private names, an unmirrored git host, a
    /// redacted name and files a scan skips gives exactly the public
    /// entries, and no path.
    #[test]
    fn only_public_entries_are_kept() {
        let dir = agm_testutil::TestDir::new("site-scan");
        let store = dir.path().join("store");
        let project = dir.path().join("project");
        fs::create_dir_all(store.join("x")).unwrap();
        fs::create_dir_all(project.join("app/target/debug")).unwrap();
        fs::create_dir_all(project.join("py/.venv")).unwrap();
        fs::write(store.join(ALLOW_FILE), "github.com/rust-lang/**\n").unwrap();
        let commit = "a".repeat(40);
        fs::write(
            project.join("app/Cargo.lock"),
            format!(
                "version = 4\n\n\
                 [[package]]\nname = \"serde\"\nversion = \"1.0.210\"\n\
                 source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n\
                 [[package]]\nname = \"our-secret\"\nversion = \"0.1.0\"\n\
                 source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n\
                 [[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\n\
                 [[package]]\nname = \"regex\"\nversion = \"1.11.0\"\n\
                 source = \"git+https://github.com/rust-lang/regex?branch=main#{commit}\"\n\n\
                 [[package]]\nname = \"inner\"\nversion = \"1.0.0\"\n\
                 source = \"git+https://git.internal/team/inner#{commit}\"\n"
            ),
        )
        .unwrap();
        // A lockfile under `target` is build output, never read.
        fs::write(project.join("app/target/debug/Cargo.lock"), "not toml [").unwrap();
        fs::write(
            project.join("app/rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.83.0\"\n",
        )
        .unwrap();
        fs::write(
            project.join("py/requirements-dev.txt"),
            "# tools\nNumPy==1.26.4 ; python_version >= \"3.9\" \\\n    --hash=sha256:00\n\
             acme-internal==2.0\nrequests>=2\n-r other.txt\n",
        )
        .unwrap();
        fs::write(
            project.join("py/uv.lock"),
            "version = 1\n\n[[package]]\nname = \"Requests\"\nversion = \"2.32.3\"\n\
             source = { registry = \"https://pypi.org/simple\" }\n\n\
             [[package]]\nname = \"mine\"\nversion = \"0.1.0\"\nsource = { editable = \".\" }\n",
        )
        .unwrap();
        fs::write(project.join("py/.venv/requirements.txt"), "six==1.0\n").unwrap();
        fs::write(project.join("py/.python-version"), "3.12\n").unwrap();
        fs::write(project.join("py/requirements.txt"), "broken==").unwrap();

        let filter = WishFilter::of(
            &[("github.com", Kind::Git)],
            &[
                (Kind::Cargo, "serde"),
                (Kind::Pypi, "numpy"),
                (Kind::Pypi, "requests"),
                (Kind::Pypi, "acme-internal"),
                (Kind::Pypi, "six"),
            ],
            &["acme-*"],
        );
        let scanned = scan(&store, &filter, &[project]).unwrap();
        assert_eq!(
            scanned.scan,
            Scan {
                cargo: vec![["serde".into(), "1.0.210".into()]],
                cargo_git: vec![["https://github.com/rust-lang/regex".into(), commit.clone()]],
                pypi: vec![
                    ["numpy".into(), "1.26.4".into()],
                    ["requests".into(), "2.32.3".into()],
                ],
                rust_toolchain: vec!["1.83.0".into()],
                python: vec!["3.12".into()],
            }
        );
        // our-secret, the internal git repository, acme-internal and
        // `broken`, whose version is empty.
        assert_eq!(scanned.left_out, 4, "{scanned:?}");
        assert_eq!(scanned.notes, Vec::<String>::new());
    }
}
