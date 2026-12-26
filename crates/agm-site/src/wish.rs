//! What the wishlist records (protocol §10, §11.2, I6).
//!
//! A request answered `404` becomes a wish only when all of these hold:
//!
//! - its host is served by a repository of the site;
//! - the path is one the kind of such a repository recognises (protocol
//!   §10's table): a crate or its index file, a `PyPI` project page or a
//!   distribution file, an apt `.deb` in a pool, a rustup `dist/` file, a
//!   release asset, a git repository. An `http` repository's host records
//!   nothing;
//! - the package it names, for cargo, `PyPI` and apt, is a public one: in the
//!   repository's public name list (`.agm-names`) or the `Packages` indexes
//!   the site holds. A name only the site knows, such as an internal crate
//!   asked of crates.io by mistake, never leaves;
//! - no `redact` pattern matches the URL (`host/path`) or the name. The
//!   patterns are the lines of `<store>/redact.txt`, globs as
//!   [`agm_core::glob`] reads them, `#` comments and blank lines skipped.
//!
//! The filter is built when `agm serve --wishlist` or `agm wishlist
//! --from-log` starts, from the live snapshots.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use agm_core::root::Kind;
use agm_serve::{SiteView, TreeView};

/// The redact file below the store.
pub const REDACT_FILE: &str = "redact.txt";

/// The largest redact file read.
pub const MAX_REDACT: u64 = 64 * 1024;

/// The largest decompressed `Packages` read: as the sync's bound.
const MAX_INDEX: u64 = agm_src_apt::MAX_INDEX;

/// The rules a wish must pass.
#[derive(Debug, Default)]
pub struct WishFilter {
    /// The kinds serving each host.
    owners: BTreeMap<String, BTreeSet<Kind>>,
    /// The public names of each kind with names: cargo's in lower case
    /// with `_` as `-`, `PyPI`'s normalized, apt's as written.
    names: BTreeMap<Kind, BTreeSet<String>>,
    /// The redact patterns.
    redact: Vec<String>,
}

impl WishFilter {
    /// The filter of the site at `store_dir` serving `site`. A host only a
    /// git repository's single files are served on is git's.
    ///
    /// # Errors
    /// Returns the message for stderr when a snapshot, a name list, a
    /// `Packages` index or the redact file cannot be read.
    pub fn load(store_dir: &Path, site: &SiteView) -> Result<Self, String> {
        let mut filter = Self {
            redact: read_patterns(&store_dir.join(REDACT_FILE))?,
            ..Self::default()
        };
        for view in site.views() {
            let kind = view.root().kind;
            for host in view.hosts().map_err(|error| error.to_string())? {
                filter.owners.entry(host).or_default().insert(kind);
            }
            let names = filter.names.entry(kind).or_default();
            match kind {
                Kind::Cargo | Kind::Pypi => {
                    let list = view.public_names().map_err(|error| error.to_string())?;
                    let text = String::from_utf8_lossy(list.as_deref().unwrap_or_default());
                    names.extend(text.lines().map(|name| name_key(kind, name)));
                }
                Kind::Apt => names.extend(apt_names(view)?),
                _ => {}
            }
        }
        for host in site.hosts().map_err(|error| error.to_string())? {
            filter
                .owners
                .entry(host)
                .or_insert_with(|| [Kind::Git].into());
        }
        Ok(filter)
    }

    /// A filter of these hosts and names, without redact patterns: for
    /// tests.
    #[must_use]
    pub fn of(owners: &[(&str, Kind)], names: &[(Kind, &str)], redact: &[&str]) -> Self {
        let mut filter = Self::default();
        for (host, kind) in owners {
            filter
                .owners
                .entry((*host).to_string())
                .or_default()
                .insert(*kind);
        }
        for (kind, name) in names {
            filter
                .names
                .entry(*kind)
                .or_default()
                .insert(name_key(*kind, name));
        }
        filter.redact = redact
            .iter()
            .map(|pattern| (*pattern).to_string())
            .collect();
        filter
    }

    /// The hosts the site serves.
    pub fn hosts(&self) -> impl Iterator<Item = &str> {
        self.owners.keys().map(String::as_str)
    }

    /// Whether a miss of `path` on `host` is a wish to record.
    #[must_use]
    pub fn admits(&self, host: &str, path: &str) -> bool {
        let Some(kinds) = self.owners.get(host) else {
            return false;
        };
        let url = format!("{host}{path}");
        if self.redacted(&url) {
            return false;
        }
        kinds.iter().any(|kind| match request(*kind, host, path) {
            None => false,
            Some(Named::Nothing) => true,
            Some(Named::Any(candidates)) => {
                candidates.iter().any(|name| self.is_public(*kind, name))
            }
        })
    }

    /// Whether `name` is a public package of `kind`: in its name lists and
    /// matching no redact pattern (protocol §11.2).
    #[must_use]
    pub fn is_public(&self, kind: Kind, name: &str) -> bool {
        self.names
            .get(&kind)
            .is_some_and(|names| names.contains(&name_key(kind, name)))
            && !self.redacted(name)
    }

    /// Whether a repository of the site serves `host`.
    #[must_use]
    pub fn serves(&self, host: &str) -> bool {
        self.owners.contains_key(host)
    }

    /// Whether a redact pattern matches `text`.
    #[must_use]
    pub fn redacted(&self, text: &str) -> bool {
        self.redact
            .iter()
            .any(|pattern| agm_core::glob::matches(pattern, text))
    }
}

/// What a recognised request names.
#[derive(Debug, PartialEq, Eq)]
enum Named {
    /// No package name: a toolchain, a release asset, a git repository.
    Nothing,
    /// A package, one of these names (an sdist's name is ambiguous).
    Any(Vec<String>),
}

/// What the request for `path` on `host` names in a repository of `kind`,
/// or `None` when that kind does not recognise it (protocol §10).
fn request(kind: Kind, host: &str, path: &str) -> Option<Named> {
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let last = segments.last().copied().filter(|name| !name.is_empty());
    match kind {
        Kind::Cargo if host == agm_core::served::CARGO_INDEX_HOST => match segments.as_slice() {
            [_, name] | [_, _, name] => Some(Named::Any(vec![(*name).to_string()])),
            _ => None,
        },
        Kind::Cargo => match segments.as_slice() {
            ["crates", name, _, "download"] => Some(Named::Any(vec![(*name).to_string()])),
            ["crates", name, file] if file.starts_with(&format!("{name}-")) => {
                Some(Named::Any(vec![(*name).to_string()]))
            }
            _ => None,
        },
        Kind::Pypi if host == agm_core::served::PYPI_HOST => match segments.as_slice() {
            ["simple", project] | ["simple", project, ""] | ["pypi", project, "json"] => {
                Some(Named::Any(vec![(*project).to_string()]))
            }
            ["pypi", project, _, "json"] => Some(Named::Any(vec![(*project).to_string()])),
            _ => None,
        },
        Kind::Pypi => {
            let file = last?;
            let file = file.strip_suffix(".metadata").unwrap_or(file);
            let projects = agm_src_pypi::file_projects(file);
            (!projects.is_empty()).then_some(Named::Any(projects))
        }
        Kind::Apt => {
            let file = last?;
            let is_package = [".deb", ".udeb", ".ddeb"]
                .iter()
                .any(|extension| file.ends_with(extension));
            (segments.contains(&"pool") && is_package)
                .then(|| file.split('_').next().map(str::to_string))
                .flatten()
                .map(|name| Named::Any(vec![name]))
        }
        Kind::Rustup => matches!(segments.first(), Some(&("dist" | "rustup")))
            .then_some(Named::Nothing)
            .filter(|_| last.is_some()),
        Kind::Uv | Kind::GithubRelease => match segments.as_slice() {
            [.., "releases", "download", _, asset] if !asset.is_empty() => Some(Named::Nothing),
            _ => None,
        },
        Kind::Git => (segments.len() >= 2 && segments.iter().take(2).all(|s| !s.is_empty()))
            .then_some(Named::Nothing),
        Kind::Http => None,
    }
}

/// `name` as the name lists of `kind` are compared: a crate's in lower
/// case with `_` as `-`, a `PyPI` project's normalized, an apt package's as
/// written.
fn name_key(kind: Kind, name: &str) -> String {
    match kind {
        Kind::Cargo => name.to_ascii_lowercase().replace('_', "-"),
        Kind::Pypi => agm_src_pypi::normalize_name(name).unwrap_or_default(),
        _ => name.to_string(),
    }
}

/// The package names of the `Packages` indexes of an apt `view`.
fn apt_names(view: &TreeView) -> Result<BTreeSet<String>, String> {
    let store = view.store();
    let mut leaves = Vec::new();
    crate::static_tree::walk(store, view.root().tree, &mut leaves, &mut Vec::new())?;
    let mut indexes = BTreeMap::new();
    for (path, hash, _) in &leaves {
        if crate::holes::packages_archive(path).is_some() {
            indexes.entry(*hash).or_insert(path.as_str());
        }
    }
    let mut names = BTreeSet::new();
    for (hash, path) in indexes {
        // A hole is no index: its names are not held.
        let Some(bytes) = store.get(&hash).map_err(|error| error.to_string())? else {
            continue;
        };
        let text = agm_src_apt::decompress(path, &bytes, MAX_INDEX)
            .map_err(|error| format!("{path}: {error}"))?;
        let text = String::from_utf8(text).map_err(|error| format!("{path}: {error}"))?;
        for entry in
            agm_src_apt::parse_packages(&text).map_err(|error| format!("{path}: {error}"))?
        {
            names.insert(entry.package);
        }
    }
    Ok(names)
}

/// The patterns of the file at `path`, one per line, `#` comments and
/// blank lines skipped; none when it is absent.
///
/// # Errors
/// Returns the message for stderr when the file cannot be read.
pub(crate) fn read_patterns(path: &Path) -> Result<Vec<String>, String> {
    let bytes = match agm_core::fsio::read_bounded(path, MAX_REDACT) {
        Ok(bytes) => bytes,
        Err(agm_core::fsio::BoundedError::Missing) => return Ok(Vec::new()),
        Err(error) => return Err(format!("reading {}: {error}", path.display())),
    };
    let text =
        String::from_utf8(bytes).map_err(|_| format!("{}: patterns are text", path.display()))?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter() -> WishFilter {
        WishFilter::of(
            &[
                ("index.crates.io", Kind::Cargo),
                ("static.crates.io", Kind::Cargo),
                ("pypi.org", Kind::Pypi),
                ("files.pythonhosted.org", Kind::Pypi),
                ("deb.debian.org", Kind::Apt),
                ("static.rust-lang.org", Kind::Rustup),
                ("github.com", Kind::GithubRelease),
                ("github.com", Kind::Git),
                ("example.org", Kind::Http),
            ],
            &[
                (Kind::Cargo, "serde_json"),
                (Kind::Pypi, "my-pkg"),
                (Kind::Apt, "curl"),
                (Kind::Apt, "acme-tools"),
            ],
            &["github.com/acme/**", "acme-*"],
        )
    }

    /// A public name on a recognised path is a wish; an unknown name, an
    /// unrecognised path, another host or a redacted URL or name is not.
    #[test]
    fn only_public_names_on_recognised_paths_are_wishes() {
        let filter = filter();
        for (host, path) in [
            ("static.crates.io", "/crates/serde_json/1.0.0/download"),
            ("index.crates.io", "/se/rd/serde-json"),
            ("pypi.org", "/simple/My_Pkg/"),
            (
                "files.pythonhosted.org",
                "/packages/ab/cd/my-pkg-1.0.tar.gz",
            ),
            (
                "files.pythonhosted.org",
                "/packages/ab/cd/my_pkg-1.0-py3-none-any.whl.metadata",
            ),
            (
                "deb.debian.org",
                "/debian/pool/main/c/curl/curl_8.0_amd64.deb",
            ),
            (
                "static.rust-lang.org",
                "/dist/2026-12-01/rust-std-1.90.0-x86_64-unknown-linux-gnu.tar.xz",
            ),
            ("github.com", "/o/r/releases/download/v1/tool.tar.gz"),
            ("github.com", "/o/r"),
        ] {
            assert!(filter.admits(host, path), "{host}{path}");
        }
        for (host, path) in [
            ("static.crates.io", "/crates/internal-crate/1.0.0/download"),
            ("index.crates.io", "/config.json"),
            ("pypi.org", "/simple/internal/"),
            (
                "deb.debian.org",
                "/debian/dists/trixie/main/Contents-amd64.gz",
            ),
            (
                "deb.debian.org",
                "/debian/pool/main/a/acme-tools/acme-tools_1_all.deb",
            ),
            ("static.rust-lang.org", "/other/file"),
            ("github.com", "/acme/secret"),
            ("example.org", "/missing.txt"),
            ("unmirrored.example", "/crates/serde_json/1.0.0/download"),
        ] {
            assert!(!filter.admits(host, path), "{host}{path}");
        }
    }

    /// The redact file: comments and blank lines skipped, none when absent.
    #[test]
    fn the_redact_file_is_read_line_by_line() {
        let dir = agm_testutil::TestDir::new("site-redact");
        let path = dir.path().join(REDACT_FILE);
        assert_eq!(read_patterns(&path).unwrap(), Vec::<String>::new());
        std::fs::write(&path, "# ours\n\nacme-*\n  github.com/acme/**  \n").unwrap();
        assert_eq!(
            read_patterns(&path).unwrap(),
            vec!["acme-*".to_string(), "github.com/acme/**".to_string()]
        );
    }
}
