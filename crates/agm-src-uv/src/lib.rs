//! `uv` source: what a `uv` repository mirrors (DESIGN §9.3, decision 61;
//! protocol §3.3).
//!
//! A `uv` repository mirrors uv's releases, for some triples, and the
//! Python builds each of them knows, for some Python versions.
//! [`parse_download_metadata`] reads the list of builds a uv version
//! carries, `download-metadata.json` at its tag (check C3), and
//! [`select_builds`] takes from it, for each [`PythonSpec`] and triple,
//! the build that uv installs. [`release_assets`] names the assets of a
//! release a site needs for its triples; [`leaf_path`], [`astral_alias`]
//! and [`installer_paths`] give the paths a snapshot serves them at, under
//! `github.com` and under Astral's names. [`parse_sha256sums`] reads a
//! python-build-standalone release's `SHA256SUMS`.
//!
//! There is no network code here: fetching is the caller's part.

mod builds;

pub use builds::{PythonBuild, parse_download_metadata, parse_sha256sums};

use std::fmt;
use std::str::FromStr;

/// The host of the `uv` release assets and of the python-build-standalone
/// assets (protocol §3.3).
const GITHUB_HOST: &str = "github.com";

/// Astral's mirror of both (decision 61).
pub const ASTRAL_RELEASES_HOST: &str = "releases.astral.sh";

/// The host of the installer's short URL.
pub const ASTRAL_HOST: &str = "astral.sh";

/// uv's releases, below `github.com`.
pub const UV_REPO: &str = "astral-sh/uv";

/// The releases of the Python builds uv installs, below `github.com`.
pub const BUILDS_REPO: &str = "astral-sh/python-build-standalone";

/// The longest asset name, in bytes.
const MAX_ASSET_NAME_LEN: usize = 128;

// ---------------------------------------------------------------------------
// errors
// ---------------------------------------------------------------------------

/// An error in a build list, a `SHA256SUMS`, a configured value or a URL
/// that should become a snapshot path.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// The text is not JSON, or not a list of builds: not an object, a
    /// field this crate reads missing, repeated or of the wrong type. What
    /// `serde_json` says, with the column.
    Json(String),
    /// A field this format defines has the wrong type or value.
    Field {
        /// The field's path, e.g. `cpython-3.12.16-linux-x86_64-gnu.url`.
        field: String,
        /// What is wrong with it.
        what: &'static str,
    },
    /// A URL that has no snapshot path here.
    Url {
        /// The URL.
        url: String,
        /// Why.
        what: &'static str,
    },
    /// A configured value of the wrong form.
    Value {
        /// The value.
        value: String,
        /// What it should be.
        what: &'static str,
    },
}

impl Error {
    /// A URL with no path.
    fn url(url: &str, what: &'static str) -> Self {
        Error::Url {
            url: url.to_string(),
            what,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Json(error) => write!(f, "{error}"),
            Error::Field { field, what } => write!(f, "{field:?}: {what}"),
            Error::Url { url, what } => write!(f, "{url:?}: {what}"),
            Error::Value { value, what } => write!(f, "{value:?}: {what}"),
        }
    }
}

impl std::error::Error for Error {}

// ---------------------------------------------------------------------------
// triples and Pythons
// ---------------------------------------------------------------------------

/// The triples both uv and python-build-standalone publish, with the
/// `os`, `arch` family and `libc` uv's list gives their builds (DESIGN
/// §9.3, measured on uv 0.13.9's list, 2026-12-22).
const TRIPLES: [(&str, &str, &str, &str); 10] = [
    ("x86_64-unknown-linux-gnu", "linux", "x86_64", "gnu"),
    ("aarch64-unknown-linux-gnu", "linux", "aarch64", "gnu"),
    ("i686-unknown-linux-gnu", "linux", "i686", "gnu"),
    ("x86_64-unknown-linux-musl", "linux", "x86_64", "musl"),
    ("aarch64-unknown-linux-musl", "linux", "aarch64", "musl"),
    ("x86_64-apple-darwin", "darwin", "x86_64", "none"),
    ("aarch64-apple-darwin", "darwin", "aarch64", "none"),
    ("x86_64-pc-windows-msvc", "windows", "x86_64", "none"),
    ("aarch64-pc-windows-msvc", "windows", "aarch64", "none"),
    ("i686-pc-windows-msvc", "windows", "i686", "none"),
];

/// Whether `triple` is one a `uv` repository mirrors.
#[must_use]
pub fn is_known_triple(triple: &str) -> bool {
    TRIPLES.iter().any(|(known, ..)| *known == triple)
}

/// A Python a `uv` repository mirrors: `3.N`, the newest patch release of
/// that minor version a uv knows, or `3.N.P`; with a `t`, its
/// free-threaded build.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PythonSpec {
    /// The major version.
    pub major: u32,
    /// The minor version.
    pub minor: u32,
    /// The patch release, when one is named.
    pub patch: Option<u32>,
    /// Whether the free-threaded build is meant.
    pub freethreaded: bool,
}

impl FromStr for PythonSpec {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Error> {
        let wrong = || Error::Value {
            value: text.to_string(),
            what: "expected a Python version: 3.N or 3.N.P, with `t` for free-threaded",
        };
        let (version, freethreaded) = match text.strip_suffix('t') {
            Some(version) => (version, true),
            None => (text, false),
        };
        let number = |part: &str| -> Result<u32, Error> {
            if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(wrong());
            }
            part.parse().map_err(|_| wrong())
        };
        let parts: Vec<&str> = version.split('.').collect();
        let (major, minor, patch) = match parts.as_slice() {
            [major, minor] => (number(major)?, number(minor)?, None),
            [major, minor, patch] => (number(major)?, number(minor)?, Some(number(patch)?)),
            _ => return Err(wrong()),
        };
        if major != 3 {
            return Err(wrong());
        }
        Ok(PythonSpec {
            major,
            minor,
            patch,
            freethreaded,
        })
    }
}

impl fmt::Display for PythonSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)?;
        if let Some(patch) = self.patch {
            write!(f, ".{patch}")?;
        }
        if self.freethreaded {
            f.write_str("t")?;
        }
        Ok(())
    }
}

/// What a python-build-standalone file name says, as the setup page lists
/// a site's Pythons (H9).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildName {
    /// The Python version, `3.12.16`.
    pub version: String,
    /// The triple, one [`is_known_triple`] accepts.
    pub triple: String,
    /// Whether it is a free-threaded build.
    pub freethreaded: bool,
}

/// The Python, triple and threading of a `CPython` build's file name,
/// `cpython-<version>+<build>-<triple>-<flavor>.tar.gz`; `None` for any
/// other name.
#[must_use]
pub fn parse_build_name(name: &str) -> Option<BuildName> {
    let rest = name.strip_prefix("cpython-")?;
    let (version, rest) = rest.split_once('+')?;
    let (_build, rest) = rest.split_once('-')?;
    let (triple, ..) = TRIPLES.iter().find(|(triple, ..)| {
        rest.strip_prefix(triple)
            .is_some_and(|flavor| flavor.starts_with('-'))
    })?;
    let flavor = &rest[triple.len() + 1..];
    let digits =
        |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_alphanumeric());
    if version.is_empty() || !version.split('.').all(digits) {
        return None;
    }
    Some(BuildName {
        version: version.to_string(),
        triple: (*triple).to_string(),
        freethreaded: flavor.starts_with("freethreaded"),
    })
}

/// What [`select_builds`] chose.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Selected {
    /// The builds, in the list's order, each once.
    pub builds: Vec<PythonBuild>,
    /// A Python a triple has no build of in this list, or a build the
    /// repository cannot mirror; one line each.
    pub notes: Vec<String>,
}

/// The builds uv installs for each of `pythons` on each of `triples`, from
/// its list `builds`: `CPython`, of the triple's `os`, `arch` and `libc`
/// without an arch variant (uv installs the baseline build unless told
/// otherwise), free-threaded or not as asked, not a pre-release unless
/// the patch is named; for `3.N`, the newest patch release, its newest
/// build. A build must have a SHA-256 and a URL below python-build-
/// standalone's releases on `github.com`, or it is a note.
#[must_use]
pub fn select_builds(
    builds: &[PythonBuild],
    pythons: &[PythonSpec],
    triples: &[String],
) -> Selected {
    let mut chosen = std::collections::BTreeSet::new();
    let mut notes = Vec::new();
    for triple in triples {
        let Some((_, os, arch, libc)) = TRIPLES.iter().find(|(known, ..)| known == triple) else {
            notes.push(format!(
                "{triple}: not a triple uv's Python builds are mirrored for"
            ));
            continue;
        };
        for python in pythons {
            let best = builds
                .iter()
                .enumerate()
                .filter(|(_, build)| {
                    build.name == "cpython"
                        && build.os == *os
                        && build.arch == *arch
                        && build.libc == *libc
                        && build.arch_variant.is_none()
                        && build.major == python.major
                        && build.minor == python.minor
                        && python.patch.is_none_or(|patch| build.patch == patch)
                        && (python.patch.is_some() || build.prerelease.is_empty())
                        && build.variant.as_deref() == python.freethreaded.then_some("freethreaded")
                })
                .max_by(|(_, left), (_, right)| {
                    (left.patch, &left.build).cmp(&(right.patch, &right.build))
                });
            let Some((at, build)) = best else {
                notes.push(format!("{python} on {triple}: no build in this uv's list"));
                continue;
            };
            if build.sha256.is_none() {
                notes.push(format!("{}: no SHA-256 in the list", build.key));
            } else if leaf_path(&build.url).is_err() {
                notes.push(format!("{}: not a python-build-standalone URL", build.key));
            } else {
                chosen.insert(at);
            }
        }
    }
    Selected {
        builds: chosen.into_iter().map(|at| builds[at].clone()).collect(),
        notes,
    }
}

/// The assets of a uv release a site needs for `triples`: both
/// installers, `sha256.sum`, `dist-manifest.json`, and each triple's
/// archive (`uv-<triple>.tar.gz`, `.zip` on Windows) with its `.sha256`.
/// Sorted, each once.
#[must_use]
pub fn release_assets(triples: &[String]) -> Vec<String> {
    let mut names = std::collections::BTreeSet::from([
        "dist-manifest.json".to_string(),
        "sha256.sum".to_string(),
        "uv-installer.ps1".to_string(),
        "uv-installer.sh".to_string(),
    ]);
    for triple in triples {
        let extension = if triple.contains("-windows-") {
            "zip"
        } else {
            "tar.gz"
        };
        names.insert(format!("uv-{triple}.{extension}"));
        names.insert(format!("uv-{triple}.{extension}.sha256"));
    }
    names.into_iter().collect()
}

/// The URLs of a uv version's list of builds at `tag`, the current place
/// first, then the older one (`docs/refs/uv.md` §7).
#[must_use]
pub fn download_metadata_urls(tag: &str) -> [String; 2] {
    ["crates/uv-python-managed", "crates/uv-python"].map(|dir| {
        format!("https://raw.githubusercontent.com/{UV_REPO}/{tag}/{dir}/download-metadata.json")
    })
}

// ---------------------------------------------------------------------------
// paths
// ---------------------------------------------------------------------------

/// The snapshot path of a uv release asset's or a build's `url`: the URL
/// without `https://`, below `github.com/astral-sh/uv/releases/download/`
/// or `github.com/astral-sh/python-build-standalone/releases/download/`,
/// a tag and an asset name, its percent escapes decoded (the list writes
/// a build's `+` as `%2B`, and a request is decoded before lookup).
///
/// # Errors
/// [`Error::Url`] for any other URL, or a tag or name that is not an
/// asset name ([`is_valid_asset_name`]) once decoded.
pub fn leaf_path(url: &str) -> Result<String, Error> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| Error::url(url, "not https"))?;
    let (repo, rest) = [UV_REPO, BUILDS_REPO]
        .iter()
        .find_map(|repo| {
            rest.strip_prefix(&format!("{GITHUB_HOST}/{repo}/releases/download/"))
                .map(|rest| (*repo, rest))
        })
        .ok_or_else(|| Error::url(url, "not a release asset of uv or of its Python builds"))?;
    let (tag, name) = rest
        .split_once('/')
        .ok_or_else(|| Error::url(url, "no tag and asset name"))?;
    let tag = decode(tag).ok_or_else(|| Error::url(url, "a bad percent escape"))?;
    let name = decode(name).ok_or_else(|| Error::url(url, "a bad percent escape"))?;
    if !is_valid_asset_name(&tag) || !is_valid_asset_name(&name) {
        return Err(Error::url(url, "a tag or asset name a tree cannot carry"));
    }
    Ok(format!(
        "{GITHUB_HOST}/{repo}/releases/download/{tag}/{name}"
    ))
}

/// `text` with its `%XX` escapes decoded; `None` for a bad escape or
/// bytes that are not UTF-8.
fn decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let hex = std::str::from_utf8(bytes.get(at + 1..at + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The path Astral's mirror serves a [`leaf_path`] at:
/// `releases.astral.sh/github/<repo>/releases/download/…`, the owner
/// dropped (decision 61); `None` for another path.
#[must_use]
pub fn astral_alias(path: &str) -> Option<String> {
    let rest = path.strip_prefix(&format!("{GITHUB_HOST}/astral-sh/"))?;
    let (repo, _) = rest.split_once('/')?;
    (repo == "uv" || repo == "python-build-standalone")
        .then(|| format!("{ASTRAL_RELEASES_HOST}/github/{rest}"))
}

/// The other paths of the installer of uv `version`: its own short URL
/// and Astral's, and, for the newest version selected (`latest`), those of
/// the latest installer, where upstream redirects (`docs/refs/uv.md` §2).
#[must_use]
pub fn installer_paths(version: &str, latest: bool) -> Vec<String> {
    let mut paths = vec![
        format!("{ASTRAL_HOST}/uv/{version}/install.sh"),
        format!("{ASTRAL_RELEASES_HOST}/installers/uv/{version}/uv-installer.sh"),
    ];
    if latest {
        paths.push(format!("{ASTRAL_HOST}/uv/install.sh"));
        paths.push(format!(
            "{ASTRAL_RELEASES_HOST}/installers/uv/latest/uv-installer.sh"
        ));
    }
    paths
}

/// Whether `text` is an asset name a snapshot tree can carry.
///
/// 1 to 128 ASCII characters of `[A-Za-z0-9._+-]`, with no leading dot:
/// neither `.` nor `..`, and no name that protocol §3.3 reads as `agm`
/// metadata. It is what a release asset's name looks like, e.g.
/// `uv-x86_64-unknown-linux-gnu.tar.gz` or
/// `cpython-3.12.7+20241002-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz`.
#[must_use]
pub fn is_valid_asset_name(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_ASSET_NAME_LEN
        && !text.starts_with('.')
        && text.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || byte == b'-'
                || byte == b'.'
                || byte == b'_'
                || byte == b'+'
        })
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const BUILD_URL: &str = "https://github.com/astral-sh/python-build-standalone/releases/download/20261215/cpython-3.12.16%2B20261215-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz";

    fn build(key: &str, patch: u32, build: &str, variant: Option<&str>) -> PythonBuild {
        PythonBuild {
            key: key.to_string(),
            name: "cpython".to_string(),
            arch: "x86_64".to_string(),
            arch_variant: None,
            os: "linux".to_string(),
            libc: "gnu".to_string(),
            major: 3,
            minor: 12,
            patch,
            prerelease: String::new(),
            variant: variant.map(str::to_string),
            build: build.to_string(),
            url: BUILD_URL.replace("3.12.16", &format!("3.12.{patch}")),
            sha256: Some("ab".repeat(32)),
        }
    }

    #[test]
    fn pythons_parse_and_print_back() {
        for text in ["3.12", "3.12.5", "3.13t", "3.14.0t"] {
            assert_eq!(text.parse::<PythonSpec>().unwrap().to_string(), text);
        }
        assert!("3.13t".parse::<PythonSpec>().unwrap().freethreaded);
        for bad in ["3", "2.7", "3.x", "3.12.", "3.12.5.1", "", "t", "3.+1"] {
            assert!(bad.parse::<PythonSpec>().is_err(), "{bad}");
        }
    }

    #[test]
    fn the_newest_patch_and_build_is_chosen_per_python_and_triple() {
        let mut aarch64 = build("arm", 16, "20261215", None);
        aarch64.arch = "aarch64".to_string();
        let mut v2 = build("v2", 17, "20261215", None);
        v2.arch_variant = Some("v2".to_string());
        let mut pre = build("pre", 18, "20261215", None);
        pre.prerelease = "rc1".to_string();
        let builds = vec![
            build("old", 15, "20261110", None),
            build("new", 16, "20261110", None),
            build("newer", 16, "20261215", None),
            build("ft", 16, "20261215", Some("freethreaded")),
            aarch64,
            v2,
            pre,
        ];
        let triples = ["x86_64-unknown-linux-gnu".to_string()];
        let pythons: Vec<PythonSpec> = ["3.12", "3.12.15", "3.12t", "3.11"]
            .iter()
            .map(|text| text.parse().unwrap())
            .collect();
        let selected = select_builds(&builds, &pythons, &triples);
        let keys: Vec<&str> = selected
            .builds
            .iter()
            .map(|build| build.key.as_str())
            .collect();
        assert_eq!(keys, ["old", "newer", "ft"]);
        assert_eq!(
            selected.notes,
            ["3.11 on x86_64-unknown-linux-gnu: no build in this uv's list"]
        );
        let other = select_builds(&builds, &pythons[..1], &["sparc-sun-solaris".to_string()]);
        assert!(other.builds.is_empty() && other.notes.len() == 1);
    }

    #[test]
    fn a_build_without_a_hash_or_from_elsewhere_is_a_note() {
        let mut unhashed = build("a", 16, "1", None);
        unhashed.sha256 = None;
        let mut elsewhere = build("b", 16, "1", Some("freethreaded"));
        elsewhere.url = "https://downloads.python.org/x.tar.gz".to_string();
        let pythons = ["3.12".parse().unwrap(), "3.12t".parse().unwrap()];
        let selected = select_builds(
            &[unhashed, elsewhere],
            &pythons,
            &["x86_64-unknown-linux-gnu".to_string()],
        );
        assert_eq!(selected.builds, Vec::<PythonBuild>::new());
        assert_eq!(selected.notes.len(), 2);
    }

    #[test]
    fn release_assets_follow_the_triples() {
        let triples = [
            "x86_64-unknown-linux-gnu".to_string(),
            "x86_64-pc-windows-msvc".to_string(),
        ];
        assert_eq!(
            release_assets(&triples),
            [
                "dist-manifest.json",
                "sha256.sum",
                "uv-installer.ps1",
                "uv-installer.sh",
                "uv-x86_64-pc-windows-msvc.zip",
                "uv-x86_64-pc-windows-msvc.zip.sha256",
                "uv-x86_64-unknown-linux-gnu.tar.gz",
                "uv-x86_64-unknown-linux-gnu.tar.gz.sha256",
            ]
        );
        assert!(TRIPLES.iter().all(|(triple, ..)| is_known_triple(triple)));
    }

    #[test]
    fn paths_decode_the_plus_and_alias_under_astral() {
        let path = leaf_path(BUILD_URL).unwrap();
        assert_eq!(
            path,
            "github.com/astral-sh/python-build-standalone/releases/download/20261215/cpython-3.12.16+20261215-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz"
        );
        assert_eq!(
            astral_alias(&path).unwrap(),
            "releases.astral.sh/github/python-build-standalone/releases/download/20261215/cpython-3.12.16+20261215-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz"
        );
        let uv =
            leaf_path("https://github.com/astral-sh/uv/releases/download/0.13.9/uv-installer.sh")
                .unwrap();
        assert_eq!(
            astral_alias(&uv).unwrap(),
            "releases.astral.sh/github/uv/releases/download/0.13.9/uv-installer.sh"
        );
        for bad in [
            "http://github.com/astral-sh/uv/releases/download/0.13.9/uv-installer.sh",
            "https://github.com/astral-sh/ruff/releases/download/1/x",
            "https://github.com/astral-sh/uv/releases/download/0.13.9",
            "https://github.com/astral-sh/uv/releases/download/0.13.9/a%2Fb",
            "https://github.com/astral-sh/uv/releases/download/0.13.9/.agm-x",
            "https://github.com/astral-sh/uv/releases/download/0.13.9/a%zz",
        ] {
            assert!(leaf_path(bad).is_err(), "{bad}");
        }
        assert_eq!(astral_alias("github.com/o/r/releases/download/1/x"), None);
        assert_eq!(
            installer_paths("0.13.9", true),
            [
                "astral.sh/uv/0.13.9/install.sh",
                "releases.astral.sh/installers/uv/0.13.9/uv-installer.sh",
                "astral.sh/uv/install.sh",
                "releases.astral.sh/installers/uv/latest/uv-installer.sh",
            ]
        );
        assert_eq!(installer_paths("0.13.9", false).len(), 2);
        assert_eq!(
            download_metadata_urls("0.13.9")[0],
            "https://raw.githubusercontent.com/astral-sh/uv/0.13.9/crates/uv-python-managed/download-metadata.json"
        );
    }

    #[test]
    fn build_names_give_their_python_and_triple() {
        let name = |version: &str, triple: &str, freethreaded| BuildName {
            version: version.to_string(),
            triple: triple.to_string(),
            freethreaded,
        };
        assert_eq!(
            parse_build_name(
                "cpython-3.12.16+20261110-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz"
            ),
            Some(name("3.12.16", "x86_64-unknown-linux-gnu", false))
        );
        assert_eq!(
            parse_build_name(
                "cpython-3.14.11+20261215-aarch64-apple-darwin-freethreaded-install_only_stripped.tar.gz"
            ),
            Some(name("3.14.11", "aarch64-apple-darwin", true))
        );
        assert_eq!(
            parse_build_name(
                "cpython-3.15.0a2+20261215-x86_64-pc-windows-msvc-install_only.tar.gz"
            ),
            Some(name("3.15.0a2", "x86_64-pc-windows-msvc", false))
        );
        for other in [
            "uv-x86_64-unknown-linux-gnu.tar.gz",
            "cpython-3.12.16+20261110-sparc-sun-solaris-install_only.tar.gz",
            "cpython-3.12.16+20261110-x86_64-unknown-linux-gnu",
            "cpython-+1-x86_64-unknown-linux-gnu-x.tar.gz",
            "pypy-3.11+1-x86_64-unknown-linux-gnu-x.tar.gz",
        ] {
            assert_eq!(parse_build_name(other), None, "{other}");
        }
    }

    #[test]
    fn asset_names_are_checked() {
        assert!(is_valid_asset_name("uv-x86_64-unknown-linux-gnu.tar.gz"));
        assert!(is_valid_asset_name("cpython-3.12.7+20241002-x86_64.tar.gz"));
        for bad in ["", ".agm-names", "a b", "a/b", &"a".repeat(129)] {
            assert!(!is_valid_asset_name(bad), "{bad}");
        }
    }
}
