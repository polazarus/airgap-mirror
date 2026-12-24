//! `github.com` release assets: a release's JSON to a snapshot plan
//! (DESIGN §7.2, §8.2; protocol §3.3).
//!
//! A `github-release` repository mirrors the release assets of GitHub
//! repositories. [`parse_repo`] reads the repository a configuration
//! names, [`parse_release`] reads the releases JSON GitHub serves for one
//! release, and [`plan_snapshot`] turns the two into the raw files a
//! snapshot carries (protocol §3.3): every asset of the release at
//! `github.com/<owner>/<name>/releases/download/<tag>/<asset>`.
//!
//! A release asset is served byte-identical and this source has no index
//! to filter (DESIGN §7.2), so a plan is the assets of one release and
//! nothing else. A snapshot path starts with the host the file is served
//! from, because the top level of a snapshot tree is the host name. There
//! is no network code here: fetching is the caller's part.

use std::collections::BTreeMap;
use std::fmt;

use agm_core::store::Hash;

/// The host every release asset is served from (protocol §3.3).
const HOST: &str = "github.com";

/// The prefix of a repository URL; the source serves `github.com` only
/// (protocol §3.3).
const REPO_URL_PREFIX: &str = "https://github.com/";

/// The longest owner, repository name or tag, in bytes.
const MAX_PART_LEN: usize = 100;

/// The longest asset name, in bytes: a tree entry name (protocol §3.2).
const MAX_ASSET_NAME_LEN: usize = 255;

// ---------------------------------------------------------------------------
// errors
// ---------------------------------------------------------------------------

/// An error in a repository name, in a release's JSON, or in a URL that
/// should become a snapshot path.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// The text is not JSON, or not a release: not an object, a field
    /// this crate reads missing, repeated or of the wrong type. What
    /// `serde_json` says, with the column.
    Json(String),
    /// A field this format defines has the wrong type or value.
    Field {
        /// The field's path, e.g. `assets[0].digest`.
        field: String,
        /// What is wrong with it.
        what: &'static str,
    },
    /// Text that is neither `owner/name` nor its `github.com` URL.
    NotARepo(String),
    /// An owner or repository name a snapshot path cannot carry.
    InvalidRepoPart(String),
    /// A release tag a snapshot path cannot carry.
    InvalidTag(String),
    /// A release asset name a snapshot path cannot carry.
    InvalidAssetName(String),
    /// A URL that is not `https` with a host, or whose authority has a
    /// colon, so it has no snapshot path.
    NotAnHttpsUrl(String),
    /// An asset URL that is not the path protocol §3.3 gives that asset.
    AssetUrl {
        /// The asset's `browser_download_url`.
        url: String,
        /// The path the asset has in the snapshot tree.
        expected: String,
    },
}

impl Error {
    /// A field with the wrong type or value.
    fn wrong(field: impl Into<String>, what: &'static str) -> Self {
        Error::Field {
            field: field.into(),
            what,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Json(error) => write!(f, "{error}"),
            Error::Field { field, what } => write!(f, "{field:?}: {what}"),
            Error::NotARepo(text) => {
                write!(f, "not `owner/name` or its github.com URL: {text:?}")
            }
            Error::InvalidRepoPart(part) => {
                write!(f, "invalid owner or repository name {part:?}")
            }
            Error::InvalidTag(tag) => write!(f, "invalid release tag {tag:?}"),
            Error::InvalidAssetName(name) => write!(f, "invalid release asset name {name:?}"),
            Error::NotAnHttpsUrl(url) => write!(f, "not an https URL with a host: {url:?}"),
            Error::AssetUrl { url, expected } => {
                write!(f, "asset URL {url:?} is not {expected:?}")
            }
        }
    }
}

impl From<agm_core::url::UrlError> for Error {
    fn from(error: agm_core::url::UrlError) -> Self {
        Error::NotAnHttpsUrl(error.url)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Json(_)
            | Error::Field { .. }
            | Error::NotARepo(_)
            | Error::InvalidRepoPart(_)
            | Error::InvalidTag(_)
            | Error::InvalidAssetName(_)
            | Error::NotAnHttpsUrl(_)
            | Error::AssetUrl { .. } => None,
        }
    }
}

// ---------------------------------------------------------------------------
// names, tags and asset names
// ---------------------------------------------------------------------------

/// Whether `text` is one part of a repository: an owner or a name.
///
/// 1 to 100 ASCII alphanumerics, `.`, `-` and `_`, and not `.`, `..` or a
/// hidden `.agm-` prefix: both parts become tree levels of every asset path
/// (protocol §3.2), and hidden segments would be structural and unservable.
#[must_use]
pub fn is_valid_repo_part(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_PART_LEN
        && !text.starts_with(".agm-")
        && text.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-' || byte == b'_'
        })
        && text != "."
        && text != ".."
}

/// Whether `text` is a release tag a snapshot path can carry.
///
/// 1 to 100 ASCII alphanumerics, `.`, `+`, `-` and `_`, and not `.` or
/// `..` or hidden `.agm-`: a tag becomes one tree level of every asset path
/// (protocol §3.2). The set has no `/`, non-ASCII or `%`, so it cannot add a
/// tree level or require an ambiguous percent-decoding (F2).
#[must_use]
pub fn is_valid_tag(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_PART_LEN
        && !text.starts_with(".agm-")
        && text.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || byte == b'.'
                || byte == b'+'
                || byte == b'-'
                || byte == b'_'
        })
        && text != "."
        && text != ".."
}

/// Whether `name` is a release asset name this source accepts unchanged in
/// both the URL and one tree entry: 1 to 255 ASCII alphanumerics, `.`, `+`,
/// `-` and `_`, not `.`/`..` and not hidden `.agm-`. Names needing percent
/// encoding, spaces, non-ASCII, `/`, `%` and other punctuation are refused
/// explicitly rather than risking two names for one path (F2).
#[must_use]
pub fn is_valid_asset_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_ASSET_NAME_LEN
        && !name.starts_with(".agm-")
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || byte == b'.'
                || byte == b'+'
                || byte == b'-'
                || byte == b'_'
        })
        && name != "."
        && name != ".."
}

// ---------------------------------------------------------------------------
// repository
// ---------------------------------------------------------------------------

/// A GitHub repository: the owner and the repository name.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Repo {
    /// The user or organisation the repository belongs to.
    pub owner: String,
    /// The repository name.
    pub name: String,
}

/// Parse the repository a `github-release` configuration names.
///
/// Accepted spellings are `owner/name` and
/// `https://github.com/owner/name`; anything else, another host
/// included, is rejected.
///
/// # Errors
/// Returns [`Error::NotARepo`] when `text` is neither spelling, e.g.
/// `owner`, `..` or `https://gitlab.com/owner/name`, and
/// [`Error::InvalidRepoPart`] when [`is_valid_repo_part`] rejects the
/// owner or the name, e.g. `owner/name/extra`, `owner/` or `owner/..`.
pub fn parse_repo(text: &str) -> Result<Repo, Error> {
    let rest = if let Some(rest) = text.strip_prefix(REPO_URL_PREFIX) {
        rest
    } else if text.contains("://") {
        // Another scheme, or another host: not this source's spelling.
        return Err(Error::NotARepo(text.to_string()));
    } else {
        text
    };
    let Some((owner, name)) = rest.split_once('/') else {
        return Err(Error::NotARepo(text.to_string()));
    };
    if !is_valid_repo_part(owner) {
        return Err(Error::InvalidRepoPart(owner.to_string()));
    }
    if !is_valid_repo_part(name) {
        return Err(Error::InvalidRepoPart(name.to_string()));
    }
    Ok(Repo {
        owner: owner.to_string(),
        name: name.to_string(),
    })
}

// ---------------------------------------------------------------------------
// release
// ---------------------------------------------------------------------------

/// One asset of a release.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Asset {
    /// The file name, one tree entry.
    pub name: String,
    /// The URL the asset is fetched from, as the release gives it.
    pub url: String,
    /// The SHA-256 of the file, as 64 lowercase hex characters, when the
    /// release gives a `sha256` digest.
    pub sha256: Option<String>,
    /// The byte length, when the release gives one.
    pub size: Option<u64>,
}

/// One release and its assets.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Release {
    /// The tag the release is published under.
    pub tag: String,
    /// Whether GitHub marks this as a draft.
    pub draft: bool,
    /// Whether GitHub marks this as a prerelease.
    pub prerelease: bool,
    /// The assets, in the release's order.
    pub assets: Vec<Asset>,
}

/// Parse the releases JSON of one GitHub release.
///
/// `tag_name` and `assets` are required. An asset needs a `name` that is
/// one tree entry and a `browser_download_url`; a `digest` that is
/// present must be `sha256:<64 lowercase hex>`, and a `size` that is
/// present is the byte length. An absent or `null` `digest` or `size` is
/// none. `draft` and `prerelease` are required booleans used by decision-45
/// selectors. Other fields the API writes (`name`, `immutable`,
/// `content_type`, `updated_at`, …) are additive and ignored, whatever they
/// hold (`docs/refs/github-release.md`).
///
/// # Errors
/// Returns [`Error::Json`] when the text is not JSON, not an object, or
/// has `tag_name`, `assets`, an asset's `name` or `browser_download_url`
/// missing, or one of those, `size` or `digest` repeated or of the wrong
/// type, [`Error::Field`] for an empty name or URL or a bad `digest`,
/// [`Error::InvalidTag`] when [`is_valid_tag`] rejects the tag,
/// and [`Error::InvalidAssetName`] when an asset name is not one tree
/// entry.
pub fn parse_release(text: &str) -> Result<Release, Error> {
    if !text.trim_start().starts_with('{') {
        return Err(Error::Json("expected a JSON object".to_string()));
    }
    let release: ReleaseIn =
        serde_json::from_str(text).map_err(|error| Error::Json(error.to_string()))?;
    convert_release(release)
}

/// The fields of one release that `agm` reads. Every other upstream field
/// is additive and ignored (R76).
#[derive(serde::Deserialize)]
struct ReleaseIn {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<AssetIn>,
}

#[derive(serde::Deserialize)]
struct AssetIn {
    name: String,
    browser_download_url: String,
    /// Absent or `null` is none.
    #[serde(default)]
    size: Option<u64>,
    /// Absent or `null` is none.
    #[serde(default)]
    digest: Option<String>,
}

/// Parse one page of the list-releases response.
///
/// # Errors
/// As [`parse_release`], and when the top level is not an array.
pub fn parse_release_list(text: &str) -> Result<Vec<Release>, Error> {
    if !text.trim_start().starts_with('[') {
        return Err(Error::Json("expected a JSON array".to_string()));
    }
    let releases: Vec<ReleaseIn> =
        serde_json::from_str(text).map_err(|error| Error::Json(error.to_string()))?;
    releases.into_iter().map(convert_release).collect()
}

fn convert_release(release: ReleaseIn) -> Result<Release, Error> {
    let tag = release.tag_name;
    if !is_valid_tag(&tag) {
        return Err(Error::InvalidTag(tag));
    }
    let mut assets = Vec::with_capacity(release.assets.len());
    for (position, asset) in release.assets.into_iter().enumerate() {
        let parent = format!("assets[{position}]");
        let non_empty = |text: String, field: &str| {
            if text.is_empty() {
                return Err(Error::wrong(
                    format!("{parent}.{field}"),
                    "expected a non-empty string",
                ));
            }
            Ok(text)
        };
        let name = non_empty(asset.name, "name")?;
        if !is_valid_asset_name(&name) {
            return Err(Error::InvalidAssetName(name));
        }
        let url = non_empty(asset.browser_download_url, "browser_download_url")?;
        // A present digest names its algorithm, and only `sha256` is one
        // this plan can carry.
        let sha256 = match asset.digest {
            None => None,
            Some(digest) => {
                let path = format!("{parent}.digest");
                let Some(hex) = digest.strip_prefix("sha256:") else {
                    return Err(Error::wrong(path, "expected \"sha256:<hex>\""));
                };
                if Hash::from_hex(hex).is_err() {
                    return Err(Error::wrong(path, "expected 64 lowercase hex characters"));
                }
                Some(hex.to_string())
            }
        };
        assets.push(Asset {
            name,
            url,
            sha256,
            size: asset.size,
        });
    }
    Ok(Release {
        tag,
        draft: release.draft,
        prerelease: release.prerelease,
        assets,
    })
}

// ---------------------------------------------------------------------------
// paths
// ---------------------------------------------------------------------------

/// The snapshot path of one release asset (protocol §3.3).
#[must_use]
pub fn asset_path(repo: &Repo, tag: &str, asset_name: &str) -> String {
    format!(
        "{HOST}/{}/{}/releases/download/{tag}/{asset_name}",
        repo.owner, repo.name
    )
}

// ---------------------------------------------------------------------------
// snapshot plan
// ---------------------------------------------------------------------------

/// One raw file a snapshot carries (protocol §3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanFile {
    /// The path in the snapshot tree, starting with `github.com`.
    pub path: String,
    /// The SHA-256 the content must have, when the release gives one.
    pub sha256: Option<String>,
    /// The byte length, when the release gives one.
    pub size: Option<u64>,
}

/// The raw files of one `github-release` snapshot (protocol §3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GhrelPlan {
    /// The files, sorted by path.
    pub files: Vec<PlanFile>,
}

/// Plan the raw files of one `github-release` snapshot (protocol §3.3).
///
/// Every asset of `release` is one file at
/// `github.com/<owner>/<name>/releases/download/<tag>/<asset>`, sorted by
/// path, with the hash and the byte length the release gave. An asset the
/// release lists twice keeps the first entry.
///
/// # Errors
/// Returns [`Error::NotAnHttpsUrl`] for an asset URL that is not `https`
/// with a host, [`Error::AssetUrl`] when the URL without its scheme,
/// its `%XX` escapes decoded, is not exactly the asset's path (another
/// host, another tag, or another asset name), and [`Error::InvalidRepoPart`], [`Error::InvalidTag`] or
/// [`Error::InvalidAssetName`] when a hand-built [`Repo`] or [`Release`]
/// carries a part a tree path cannot carry.
pub fn plan_snapshot(repo: &Repo, release: &Release) -> Result<GhrelPlan, Error> {
    for part in [repo.owner.as_str(), repo.name.as_str()] {
        if !is_valid_repo_part(part) {
            return Err(Error::InvalidRepoPart(part.to_string()));
        }
    }
    if !is_valid_tag(&release.tag) {
        return Err(Error::InvalidTag(release.tag.clone()));
    }
    // Path to hash and size, in path order; the first of a repeated
    // asset wins.
    let mut found: BTreeMap<String, (Option<String>, Option<u64>)> = BTreeMap::new();
    for asset in &release.assets {
        if !is_valid_asset_name(&asset.name) {
            return Err(Error::InvalidAssetName(asset.name.clone()));
        }
        let path = asset_path(repo, &release.tag, &asset.name);
        // GitHub escapes a `+` of the name as `%2B` (R94): the URL's path
        // is compared decoded, a segment at a time.
        let decoded: Option<Vec<String>> = agm_core::url::served_path(&asset.url)?
            .split('/')
            .map(agm_core::url::percent_decode)
            .collect();
        if decoded.map(|segments| segments.join("/")).as_ref() != Some(&path) {
            return Err(Error::AssetUrl {
                url: asset.url.clone(),
                expected: path,
            });
        }
        found
            .entry(path)
            .or_insert((asset.sha256.clone(), asset.size));
    }
    Ok(GhrelPlan {
        files: found
            .into_iter()
            .map(|(path, (sha256, size))| PlanFile { path, sha256, size })
            .collect(),
    })
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// The repository every plan test uses.
    fn repo() -> Repo {
        Repo {
            owner: "cli".to_string(),
            name: "cli".to_string(),
        }
    }

    /// The URL protocol §3.3 gives an asset of `repo()` at `tag`.
    fn asset_url(tag: &str, name: &str) -> String {
        format!("https://github.com/cli/cli/releases/download/{tag}/{name}")
    }

    /// One asset of `repo()` at `tag`.
    fn asset(tag: &str, name: &str, sha256: Option<&str>, size: Option<u64>) -> Asset {
        Asset {
            name: name.to_string(),
            url: asset_url(tag, name),
            sha256: sha256.map(ToString::to_string),
            size,
        }
    }

    /// One entry of the releases JSON's `assets` array; `digest` is the
    /// field's JSON text, so the tests can write a bad one.
    fn asset_json(name: &str, tag: &str, size: u64, digest: Option<&str>) -> String {
        let digest = digest.map_or_else(|| "null".to_string(), |value| format!("\"{value}\""));
        format!(
            "{{\"name\":\"{name}\",\"browser_download_url\":\"{}\",\"size\":{size},\"digest\":{digest},\"content_type\":\"application/octet-stream\"}}",
            asset_url(tag, name)
        )
    }

    #[test]
    fn parses_a_plain_pair_and_its_url_alike() {
        let expected = Repo {
            owner: "rust-lang".to_string(),
            name: "rust".to_string(),
        };
        for text in ["rust-lang/rust", "https://github.com/rust-lang/rust"] {
            assert_eq!(parse_repo(text), Ok(expected.clone()), "for {text:?}");
        }
        // Both spellings of a name with the allowed punctuation agree.
        assert_eq!(
            parse_repo("cli/cli_2.0-x"),
            parse_repo("https://github.com/cli/cli_2.0-x")
        );
        assert_eq!(
            parse_repo("cli/cli_2.0-x"),
            Ok(Repo {
                owner: "cli".to_string(),
                name: "cli_2.0-x".to_string(),
            })
        );
    }

    #[test]
    fn rejects_a_repository_that_is_neither_a_pair_nor_its_url() {
        for text in [
            "cli",
            "..",
            ".",
            "https://github.com/cli",
            "https://github.com/",
            "http://github.com/cli/cli",
            "https://gitlab.com/cli/cli",
        ] {
            assert!(
                matches!(parse_repo(text), Err(Error::NotARepo(_))),
                "accepted {text:?}"
            );
        }
    }

    #[test]
    fn rejects_a_repository_part_without_a_place_in_the_tree() {
        for text in [
            "cli/",
            "cli/cli/extra",
            // A host with no scheme is the owner, and the rest is no name.
            "github.com/cli/cli",
            "cli/..",
            "./cli",
            "cli/.cli/../..",
            "cli/cli name",
            "cli/cli\u{0}",
            "cli/cli:tag",
        ] {
            assert!(
                matches!(parse_repo(text), Err(Error::InvalidRepoPart(_))),
                "accepted {text:?}"
            );
        }
        let long = "a".repeat(MAX_PART_LEN + 1);
        assert!(matches!(
            parse_repo(&format!("cli/{long}")),
            Err(Error::InvalidRepoPart(_))
        ));
    }

    #[test]
    fn repository_parts_are_one_to_a_hundred_ascii_characters() {
        assert!(is_valid_repo_part("a"));
        assert!(is_valid_repo_part("rust-lang"));
        assert!(is_valid_repo_part("cli_2.0"));
        assert!(is_valid_repo_part("A-Z_09"));
        assert!(is_valid_repo_part(&"a".repeat(MAX_PART_LEN)));
        assert!(!is_valid_repo_part(""));
        assert!(!is_valid_repo_part(&"a".repeat(MAX_PART_LEN + 1)));
        assert!(!is_valid_repo_part("."));
        assert!(!is_valid_repo_part(".."));
        assert!(!is_valid_repo_part("with/slash"));
        assert!(!is_valid_repo_part("with+plus"));
        assert!(!is_valid_repo_part("with space"));
        assert!(!is_valid_repo_part("wíth-accent"));
        assert!(!is_valid_repo_part(".agm-owner"));
        assert!(!is_valid_repo_part(".agm-repo"));
        assert!(matches!(
            parse_repo(".agm-owner/repo"),
            Err(Error::InvalidRepoPart(_))
        ));
        assert!(matches!(
            parse_repo("owner/.agm-repo"),
            Err(Error::InvalidRepoPart(_))
        ));
    }

    #[test]
    fn tags_are_one_to_a_hundred_ascii_characters_with_no_slash() {
        assert!(is_valid_tag("v2.0.0"));
        assert!(is_valid_tag("v2.0.0-rc.1+build.5"));
        assert!(is_valid_tag("nightly_2024-01-01"));
        assert!(is_valid_tag(&"1".repeat(MAX_PART_LEN)));
        assert!(!is_valid_tag(""));
        assert!(!is_valid_tag(&"1".repeat(MAX_PART_LEN + 1)));
        assert!(!is_valid_tag("."));
        assert!(!is_valid_tag(".."));
        assert!(!is_valid_tag("v2/0"));
        assert!(!is_valid_tag("v2/../../0"));
        assert!(!is_valid_tag("v 2"));
        assert!(!is_valid_tag("v2\t0"));
        assert!(!is_valid_tag("v2-é"));
    }

    #[test]
    fn parses_a_release_with_two_assets_one_of_them_with_a_digest() {
        let digest = Hash::of(b"cli_2.0.0_linux_amd64.tar.gz").to_hex();
        let field = format!("sha256:{digest}");
        let text = format!(
            "{{\"tag_name\":\"v2.0.0\",\"draft\":false,\"name\":\"v2.0.0\",\"prerelease\":false,\"assets\":[{},{}]}}",
            asset_json("cli_2.0.0_linux_amd64.tar.gz", "v2.0.0", 1000, Some(&field)),
            asset_json("checksums.txt", "v2.0.0", 42, None),
        );
        let release = parse_release(&text).expect("the release parses");
        assert_eq!(release.tag, "v2.0.0");
        assert_eq!(release.assets.len(), 2);
        assert_eq!(
            release.assets[0],
            Asset {
                name: "cli_2.0.0_linux_amd64.tar.gz".to_string(),
                url: asset_url("v2.0.0", "cli_2.0.0_linux_amd64.tar.gz"),
                sha256: Some(digest),
                size: Some(1000),
            }
        );
        // A null digest is no digest.
        assert_eq!(
            release.assets[1],
            Asset {
                name: "checksums.txt".to_string(),
                url: asset_url("v2.0.0", "checksums.txt"),
                sha256: None,
                size: Some(42),
            }
        );
    }

    #[test]
    fn a_release_without_assets_or_without_a_digest_or_size_parses() {
        let release = parse_release(
            "{\"tag_name\":\"v1\",\"draft\":false,\"prerelease\":false,\"assets\":[]}",
        )
        .expect("it parses");
        assert_eq!(release.tag, "v1");
        assert_eq!(release.assets, Vec::new());
        let text = "{\"tag_name\":\"v1\",\"draft\":false,\"prerelease\":false,\"assets\":[{\"name\":\"a\",\"browser_download_url\":\"https://github.com/cli/cli/releases/download/v1/a\"}]}";
        let release = parse_release(text).expect("it parses");
        assert_eq!(release.assets[0].sha256, None);
        assert_eq!(release.assets[0].size, None);
    }

    #[test]
    fn rejects_a_digest_that_is_not_a_sha256() {
        let good = Hash::of(b"a").to_hex();
        for digest in [
            format!("sha256:{}", good.to_uppercase()),
            format!("sha256:{}", &good[..63]),
            "sha256:".to_string(),
            format!("md5:{good}"),
            // A digest without its algorithm.
            good.clone(),
        ] {
            let text = format!(
                "{{\"tag_name\":\"v1\",\"draft\":false,\"prerelease\":false,\"assets\":[{}]}}",
                asset_json("a", "v1", 1, Some(&digest))
            );
            assert!(
                matches!(
                    parse_release(&text),
                    Err(Error::Field { field, .. }) if field == "assets[0].digest"
                ),
                "accepted digest {digest:?}"
            );
        }
    }

    /// The `serde_json` message of a release's error.
    fn json_error<T: std::fmt::Debug>(result: Result<T, Error>) -> String {
        match result {
            Err(Error::Json(error)) => error,
            other => panic!("expected a JSON error, got {other:?}"),
        }
    }

    /// Fields this crate does not read are skipped, whatever they hold:
    /// the API adds fields, and may give any of them a float.
    #[test]
    fn unknown_fields_are_ignored_floats_included() {
        let text = "{\"tag_name\":\"v1\",\"draft\":false,\"prerelease\":false,\"id\":18446744073709551616,\"score\":0.5,\"author\":{\"login\":\"x\"},\"assets\":[{\"name\":\"a\",\"browser_download_url\":\"https://github.com/cli/cli/releases/download/v1/a\",\"download_count\":3,\"ratio\":1.5,\"size\":null,\"digest\":null}]}";
        let release = parse_release(text).expect("the release parses");
        assert_eq!(release.assets.len(), 1);
        assert_eq!(release.assets[0].size, None);
        let twice = "{\"tag_name\":\"v1\",\"draft\":false,\"prerelease\":false,\"tag_name\":\"v2\",\"assets\":[]}";
        assert!(json_error(parse_release(twice)).contains("duplicate field `tag_name`"));
    }

    #[test]
    fn rejects_an_asset_without_a_url_and_the_other_broken_shapes() {
        let text = "{\"tag_name\":\"v1\",\"draft\":false,\"prerelease\":false,\"assets\":[{\"name\":\"a\",\"size\":1}]}";
        assert!(json_error(parse_release(text)).contains("missing field `browser_download_url`"));
        let text = "{\"tag_name\":\"v1\",\"draft\":false,\"prerelease\":false,\"assets\":[{\"browser_download_url\":\"https://github.com/cli/cli/releases/download/v1/a\"}]}";
        assert!(json_error(parse_release(text)).contains("missing field `name`"));
        assert!(
            json_error(parse_release(
                "{\"draft\":false,\"prerelease\":false,\"assets\":[]}"
            ))
            .contains("missing field `tag_name`")
        );
        assert!(
            json_error(parse_release(
                "{\"tag_name\":\"v1\",\"draft\":false,\"prerelease\":false}"
            ))
            .contains("missing field `assets`")
        );
        for text in [
            "{\"tag_name\":\"v1\",\"draft\":false,\"prerelease\":false,\"assets\":{}}",
            "{\"tag_name\":\"v1\",\"draft\":false,\"prerelease\":false,\"assets\":[1]}",
        ] {
            assert!(
                json_error(parse_release(text)).contains("invalid type"),
                "{text}"
            );
        }
        assert_eq!(json_error(parse_release("[]")), "expected a JSON object");
        assert!(json_error(parse_release("{")).contains("EOF"));
    }

    #[test]
    fn rejects_a_tag_and_an_asset_name_without_a_place_in_the_tree() {
        assert!(matches!(
            parse_release(
                "{\"tag_name\":\"v1/../2\",\"draft\":false,\"prerelease\":false,\"assets\":[]}"
            ),
            Err(Error::InvalidTag(_))
        ));
        let name = "a/b";
        let text = format!(
            "{{\"tag_name\":\"v1\",\"draft\":false,\"prerelease\":false,\"assets\":[{{\"name\":\"{name}\",\"browser_download_url\":\"{}\"}}]}}",
            asset_url("v1", name)
        );
        assert!(matches!(
            parse_release(&text),
            Err(Error::InvalidAssetName(part)) if part == name
        ));
    }

    #[test]
    fn recorded_ripgrep_releases_cover_new_and_null_digests() {
        let current = parse_release(include_str!("../tests/fixtures/ripgrep-16.0.0.json"))
            .expect("the recorded 16.0.0 response");
        assert_eq!(current.tag, "16.0.0");
        assert_eq!(current.assets.len(), 34);
        assert!(current.assets.iter().all(|asset| asset.sha256.is_some()));
        let recorded = current
            .assets
            .iter()
            .find(|asset| asset.name == "ripgrep-16.0.0-aarch64-apple-darwin.tar.gz.sha256")
            .expect("the recorded asset");
        assert_eq!(recorded.size, Some(109));
        assert_eq!(
            recorded.sha256.as_deref(),
            Some("608bc0984b8eccd5093eebaf38ca3407a3447d829f19e0278141bc9b51c13e27")
        );
        let old = parse_release(include_str!("../tests/fixtures/ripgrep-11.0.0.json"))
            .expect("the recorded 11.0.0 response");
        assert_eq!(old.tag, "11.0.0");
        assert_eq!(old.assets.len(), 9);
        assert!(old.assets.iter().all(|asset| asset.sha256.is_none()));
    }

    #[test]
    fn visibility_and_list_pages_are_typed() {
        let text = "[{\"tag_name\":\"v2-rc\",\"draft\":false,\"prerelease\":true,\"assets\":[]},{\"tag_name\":\"v3\",\"draft\":true,\"prerelease\":false,\"assets\":[],\"new_field\":1.5}]";
        let releases = parse_release_list(text).expect("the page parses");
        assert_eq!(releases.len(), 2);
        assert!(releases[0].prerelease && !releases[0].draft);
        assert!(releases[1].draft && !releases[1].prerelease);
        assert!(json_error(parse_release_list("{}")).contains("array"));
        assert!(json_error(parse_release("{\"tag_name\":\"v1\",\"assets\":[]}")).contains("draft"));
    }

    #[test]
    fn unsafe_path_names_are_refused_explicitly() {
        for tag in ["v2/0", "v 2", "v%20", "v2-é", ".agm-tag"] {
            assert!(!is_valid_tag(tag), "accepted tag {tag:?}");
        }
        for name in ["a/b", "a b", "a%b", "caf\u{e9}", ".agm-asset", ".", ".."] {
            assert!(!is_valid_asset_name(name), "accepted asset {name:?}");
        }
        assert!(is_valid_asset_name("ripgrep-16.0.0-x86_64.tar.gz"));
    }

    #[test]
    fn plan_snapshot_lists_every_asset_at_its_protocol_path() {
        let sha = Hash::of(b"cli_2.0.0_linux_amd64.tar.gz").to_hex();
        let release = Release {
            tag: "v2.0.0".to_string(),
            draft: false,
            prerelease: false,
            // Given out of path order, to show that the plan is sorted.
            assets: vec![
                asset(
                    "v2.0.0",
                    "cli_2.0.0_linux_amd64.tar.gz",
                    Some(&sha),
                    Some(1000),
                ),
                asset("v2.0.0", "checksums.txt", None, Some(42)),
            ],
        };
        let plan = plan_snapshot(&repo(), &release).expect("the plan builds");
        let paths: Vec<&str> = plan.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "github.com/cli/cli/releases/download/v2.0.0/checksums.txt",
                "github.com/cli/cli/releases/download/v2.0.0/cli_2.0.0_linux_amd64.tar.gz",
            ]
        );
        assert_eq!(plan.files[0].sha256, None);
        assert_eq!(plan.files[0].size, Some(42));
        assert_eq!(plan.files[1].sha256, Some(sha));
        assert_eq!(plan.files[1].size, Some(1000));
    }

    #[test]
    fn every_plan_path_follows_the_protocol_pattern_and_has_no_colon() {
        let release = Release {
            tag: "v2.0.0".to_string(),
            draft: false,
            prerelease: false,
            assets: vec![asset("v2.0.0", "checksums.txt", None, None)],
        };
        let plan = plan_snapshot(&repo(), &release).expect("the plan builds");
        for file in &plan.files {
            assert_eq!(
                file.path,
                "github.com/cli/cli/releases/download/v2.0.0/checksums.txt"
            );
            assert!(!file.path.contains(':'), "path {:?} has a colon", file.path);
            assert!(
                !file.path.contains("https"),
                "path {:?} has a scheme",
                file.path
            );
        }
    }

    #[test]
    fn plan_snapshot_rejects_a_url_that_is_not_the_asset_path() {
        for url in [
            // Another tag.
            "https://github.com/cli/cli/releases/download/v1.0.0/checksums.txt",
            // Another host.
            "https://example.com/cli/cli/releases/download/v2.0.0/checksums.txt",
            // Another asset name.
            "https://github.com/cli/cli/releases/download/v2.0.0/other.txt",
            // Another repository.
            "https://github.com/other/cli/releases/download/v2.0.0/checksums.txt",
            // A deeper path.
            "https://github.com/cli/cli/releases/download/v2.0.0/extra/checksums.txt",
        ] {
            let release = Release {
                tag: "v2.0.0".to_string(),
                draft: false,
                prerelease: false,
                assets: vec![Asset {
                    name: "checksums.txt".to_string(),
                    url: url.to_string(),
                    sha256: None,
                    size: None,
                }],
            };
            assert!(
                matches!(
                    plan_snapshot(&repo(), &release),
                    Err(Error::AssetUrl { .. })
                ),
                "accepted {url:?}"
            );
        }
    }

    /// R94: GitHub writes a `+` of the name as `%2B` (python-build-standalone
    /// 20261215, 2026-12-24); the asset is planned at its decoded path. An
    /// escape that makes another path, or a bad one, is still refused.
    #[test]
    fn plan_snapshot_decodes_the_urls_escapes() {
        let name = "cpython-3.11.18+20261215-x86_64-unknown-linux-gnu-install_only.tar.gz";
        let base = "https://github.com/cli/cli/releases/download/20261215";
        let release = |url: String| Release {
            tag: "20261215".to_string(),
            draft: false,
            prerelease: false,
            assets: vec![Asset {
                name: name.to_string(),
                url,
                sha256: None,
                size: None,
            }],
        };
        let plan = plan_snapshot(
            &repo(),
            &release(format!("{base}/{}", name.replace('+', "%2B"))),
        )
        .expect("a %2B URL plans");
        assert_eq!(
            plan.files[0].path,
            format!("github.com/cli/cli/releases/download/20261215/{name}")
        );
        for url in [
            format!("{base}/x%2F{}", name.replace('+', "%2B")),
            format!("{base}/{}", name.replace('+', "%2")),
            format!("{base}/{}", name.replace('+', "%zz")),
        ] {
            assert!(
                matches!(
                    plan_snapshot(&repo(), &release(url.clone())),
                    Err(Error::AssetUrl { .. })
                ),
                "accepted {url:?}"
            );
        }
    }

    #[test]
    fn plan_snapshot_rejects_a_url_without_https() {
        let release = Release {
            tag: "v2.0.0".to_string(),
            draft: false,
            prerelease: false,
            assets: vec![Asset {
                name: "checksums.txt".to_string(),
                url: "http://github.com/cli/cli/releases/download/v2.0.0/checksums.txt".to_string(),
                sha256: None,
                size: None,
            }],
        };
        assert!(matches!(
            plan_snapshot(&repo(), &release),
            Err(Error::NotAnHttpsUrl(_))
        ));
    }

    #[test]
    fn plan_snapshot_rejects_parts_a_hand_built_plan_could_not_carry() {
        let release = Release {
            tag: "v2.0.0".to_string(),
            draft: false,
            prerelease: false,
            assets: vec![asset("v2.0.0", "checksums.txt", None, None)],
        };
        let bad_repo = Repo {
            owner: "cli/../../etc".to_string(),
            name: "cli".to_string(),
        };
        assert!(matches!(
            plan_snapshot(&bad_repo, &release),
            Err(Error::InvalidRepoPart(_))
        ));
        let bad_tag = Release {
            tag: "v2/0".to_string(),
            draft: false,
            prerelease: false,
            assets: release.assets.clone(),
        };
        assert!(matches!(
            plan_snapshot(&repo(), &bad_tag),
            Err(Error::InvalidTag(_))
        ));
        let bad_asset = Release {
            tag: "v2.0.0".to_string(),
            draft: false,
            prerelease: false,
            assets: vec![asset("v2.0.0", "a/b", None, None)],
        };
        assert!(matches!(
            plan_snapshot(&repo(), &bad_asset),
            Err(Error::InvalidAssetName(_))
        ));
    }

    #[test]
    fn plan_snapshot_keeps_the_first_of_a_repeated_asset() {
        let first = Hash::of(b"first").to_hex();
        let second = Hash::of(b"second").to_hex();
        let release = Release {
            tag: "v2.0.0".to_string(),
            draft: false,
            prerelease: false,
            assets: vec![
                asset("v2.0.0", "checksums.txt", Some(&first), Some(1)),
                asset("v2.0.0", "checksums.txt", Some(&second), Some(2)),
            ],
        };
        let plan = plan_snapshot(&repo(), &release).expect("the plan builds");
        assert_eq!(plan.files.len(), 1);
        assert_eq!(plan.files[0].sha256, Some(first));
        assert_eq!(plan.files[0].size, Some(1));
    }
}
