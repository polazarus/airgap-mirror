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

use agm_core::cjson;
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
    /// The text is not valid JSON.
    Json(cjson::Error),
    /// A JSON document is not a JSON object.
    NotAnObject,
    /// A field this format defines is absent.
    MissingField {
        /// The field's path, e.g. `assets[0].browser_download_url`.
        field: String,
    },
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
    /// A missing required field.
    fn missing(field: impl Into<String>) -> Self {
        Error::MissingField {
            field: field.into(),
        }
    }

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
            Error::Json(error) => write!(f, "invalid JSON: {error}"),
            Error::NotAnObject => write!(f, "expected a JSON object"),
            Error::MissingField { field } => write!(f, "missing {field:?}"),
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

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Json(error) => Some(error),
            Error::NotAnObject
            | Error::MissingField { .. }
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
/// 1 to 100 ASCII alphanumerics, `.`, `-` and `_`, and not `.` or `..`:
/// both parts become tree levels of every asset path (protocol §3.2).
#[must_use]
pub fn is_valid_repo_part(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_PART_LEN
        && text.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-' || byte == b'_'
        })
        && text != "."
        && text != ".."
}

/// Whether `text` is a release tag a snapshot path can carry.
///
/// 1 to 100 ASCII alphanumerics, `.`, `+`, `-` and `_`, and not `.` or
/// `..`: a tag becomes one tree level of every asset path (protocol
/// §3.2). The set has no `/`, so a tag cannot add a tree level.
#[must_use]
pub fn is_valid_tag(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_PART_LEN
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

/// Whether `name` is a release asset name that is one tree entry
/// (protocol §3.2): 1 to 255 bytes, no `/` and no NUL, and not `.` or
/// `..`.
fn is_valid_asset_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_ASSET_NAME_LEN
        && !name.contains('/')
        && !name.contains('\0')
        && name != "."
        && name != ".."
}

// ---------------------------------------------------------------------------
// repository
// ---------------------------------------------------------------------------

/// A GitHub repository: the owner and the repository name.
#[derive(Clone, Debug, PartialEq, Eq)]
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
#[derive(Clone, Debug, PartialEq, Eq)]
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    /// The tag the release is published under.
    pub tag: String,
    /// The assets, in the release's order.
    pub assets: Vec<Asset>,
}

/// Parse the releases JSON of one GitHub release.
///
/// `tag_name` and `assets` are required. An asset needs a `name` that is
/// one tree entry and a `browser_download_url`; a `digest` that is
/// present must be `sha256:<64 lowercase hex>`, and a `size` that is
/// present is the byte length. An absent or `null` `digest` or `size` is
/// none. The other fields the API writes (`name`, `prerelease`,
/// `content_type`, …) are ignored.
///
/// # Errors
/// Returns [`Error::Json`] when the text is not JSON,
/// [`Error::NotAnObject`] when it is not an object,
/// [`Error::MissingField`] for an absent `tag_name`, `assets`, asset
/// `name` or `browser_download_url`, [`Error::Field`] for one of those
/// with a wrong type, for an empty name or URL, or for a bad `digest` or
/// `size`, [`Error::InvalidTag`] when [`is_valid_tag`] rejects the tag,
/// and [`Error::InvalidAssetName`] when an asset name is not one tree
/// entry.
pub fn parse_release(text: &str) -> Result<Release, Error> {
    let value = cjson::from_cjson(text).map_err(Error::Json)?;
    let object = value.as_object().ok_or(Error::NotAnObject)?;
    let Some(value) = object.get("tag_name") else {
        return Err(Error::missing("tag_name"));
    };
    let tag = value
        .as_str()
        .ok_or_else(|| Error::wrong("tag_name", "expected a string"))?;
    if !is_valid_tag(tag) {
        return Err(Error::InvalidTag(tag.to_string()));
    }
    let Some(value) = object.get("assets") else {
        return Err(Error::missing("assets"));
    };
    let entries = value
        .as_array()
        .ok_or_else(|| Error::wrong("assets", "expected an array"))?;
    let mut assets = Vec::with_capacity(entries.len());
    for (position, value) in entries.iter().enumerate() {
        let parent = format!("assets[{position}]");
        let Some(entry) = value.as_object() else {
            return Err(Error::wrong(parent.as_str(), "expected an object"));
        };
        let string = |field: &str| -> Result<String, Error> {
            let path = format!("{parent}.{field}");
            let Some(value) = entry.get(field) else {
                return Err(Error::missing(path));
            };
            let Some(text) = value.as_str() else {
                return Err(Error::wrong(path, "expected a string"));
            };
            if text.is_empty() {
                return Err(Error::wrong(path, "expected a non-empty string"));
            }
            Ok(text.to_string())
        };
        let name = string("name")?;
        if !is_valid_asset_name(&name) {
            return Err(Error::InvalidAssetName(name));
        }
        let url = string("browser_download_url")?;
        // An absent or null digest is none; a present one names its
        // algorithm, and only `sha256` is one this plan can carry.
        let sha256 = match entry.get("digest").filter(|value| !value.is_null()) {
            None => None,
            Some(value) => {
                let path = format!("{parent}.digest");
                let Some(digest) = value.as_str() else {
                    return Err(Error::wrong(path, "expected a string"));
                };
                let Some(hex) = digest.strip_prefix("sha256:") else {
                    return Err(Error::wrong(path, "expected \"sha256:<hex>\""));
                };
                if Hash::from_hex(hex).is_err() {
                    return Err(Error::wrong(path, "expected 64 lowercase hex characters"));
                }
                Some(hex.to_string())
            }
        };
        let size = match entry.get("size").filter(|value| !value.is_null()) {
            None => None,
            Some(value) => Some(value.as_u64().ok_or_else(|| {
                Error::wrong(format!("{parent}.size"), "expected an unsigned integer")
            })?),
        };
        assets.push(Asset {
            name,
            url,
            sha256,
            size,
        });
    }
    Ok(Release {
        tag: tag.to_string(),
        assets,
    })
}

// ---------------------------------------------------------------------------
// paths
// ---------------------------------------------------------------------------

/// A snapshot path from a URL: the URL without its scheme (protocol §3.3).
///
/// The result is `<host>/<path>`, the form a snapshot tree uses.
///
/// # Errors
/// Returns [`Error::NotAnHttpsUrl`] unless `url` starts with `https://`
/// and names a host. A snapshot path may not contain a colon, so a URL
/// with another scheme, or none, or an authority with a port, is
/// rejected rather than mangled.
pub fn url_without_scheme(url: &str) -> Result<String, Error> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| Error::NotAnHttpsUrl(url.to_string()))?;
    let host = rest.split_once('/').map_or(rest, |(host, _)| host);
    if host.is_empty() || host.contains(':') {
        return Err(Error::NotAnHttpsUrl(url.to_string()));
    }
    Ok(rest.to_string())
}

/// The snapshot path of one release asset (protocol §3.3).
fn asset_path(repo: &Repo, tag: &str, asset_name: &str) -> String {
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
/// with a host, [`Error::AssetUrl`] when the URL without its scheme is
/// not exactly the asset's path (another host, another tag, or another
/// asset name), and [`Error::InvalidRepoPart`], [`Error::InvalidTag`] or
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
        if url_without_scheme(&asset.url)? != path {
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
            "{{\"tag_name\":\"v2.0.0\",\"name\":\"v2.0.0\",\"prerelease\":false,\"assets\":[{},{}]}}",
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
        let release = parse_release("{\"tag_name\":\"v1\",\"assets\":[]}").expect("it parses");
        assert_eq!(release.tag, "v1");
        assert_eq!(release.assets, Vec::new());
        let text = "{\"tag_name\":\"v1\",\"assets\":[{\"name\":\"a\",\"browser_download_url\":\"https://github.com/cli/cli/releases/download/v1/a\"}]}";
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
                "{{\"tag_name\":\"v1\",\"assets\":[{}]}}",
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

    #[test]
    fn rejects_an_asset_without_a_url_and_the_other_broken_shapes() {
        let text = "{\"tag_name\":\"v1\",\"assets\":[{\"name\":\"a\",\"size\":1}]}";
        assert!(matches!(
            parse_release(text),
            Err(Error::MissingField { field }) if field == "assets[0].browser_download_url"
        ));
        let text = "{\"tag_name\":\"v1\",\"assets\":[{\"browser_download_url\":\"https://github.com/cli/cli/releases/download/v1/a\"}]}";
        assert!(matches!(
            parse_release(text),
            Err(Error::MissingField { field }) if field == "assets[0].name"
        ));
        assert!(matches!(
            parse_release("{\"assets\":[]}"),
            Err(Error::MissingField { field }) if field == "tag_name"
        ));
        assert!(matches!(
            parse_release("{\"tag_name\":\"v1\"}"),
            Err(Error::MissingField { field }) if field == "assets"
        ));
        assert!(matches!(
            parse_release("{\"tag_name\":\"v1\",\"assets\":{}}"),
            Err(Error::Field { field, .. }) if field == "assets"
        ));
        assert!(matches!(
            parse_release("{\"tag_name\":\"v1\",\"assets\":[1]}"),
            Err(Error::Field { field, .. }) if field == "assets[0]"
        ));
        assert!(matches!(parse_release("[]"), Err(Error::NotAnObject)));
        assert!(matches!(parse_release("{"), Err(Error::Json(_))));
    }

    #[test]
    fn rejects_a_tag_and_an_asset_name_without_a_place_in_the_tree() {
        assert!(matches!(
            parse_release("{\"tag_name\":\"v1/../2\",\"assets\":[]}"),
            Err(Error::InvalidTag(_))
        ));
        let name = "a/b";
        let text = format!(
            "{{\"tag_name\":\"v1\",\"assets\":[{{\"name\":\"{name}\",\"browser_download_url\":\"{}\"}}]}}",
            asset_url("v1", name)
        );
        assert!(matches!(
            parse_release(&text),
            Err(Error::InvalidAssetName(part)) if part == name
        ));
    }

    #[test]
    fn plan_snapshot_lists_every_asset_at_its_protocol_path() {
        let sha = Hash::of(b"cli_2.0.0_linux_amd64.tar.gz").to_hex();
        let release = Release {
            tag: "v2.0.0".to_string(),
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

    #[test]
    fn plan_snapshot_rejects_a_url_without_https() {
        let release = Release {
            tag: "v2.0.0".to_string(),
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
            assets: release.assets.clone(),
        };
        assert!(matches!(
            plan_snapshot(&repo(), &bad_tag),
            Err(Error::InvalidTag(_))
        ));
        let bad_asset = Release {
            tag: "v2.0.0".to_string(),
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

    #[test]
    fn url_without_scheme_keeps_the_host_and_path() {
        assert_eq!(
            url_without_scheme("https://github.com/cli/cli/releases/download/v2.0.0/checksums.txt"),
            Ok("github.com/cli/cli/releases/download/v2.0.0/checksums.txt".to_string())
        );
        assert_eq!(
            url_without_scheme("https://github.com"),
            Ok("github.com".to_string())
        );
    }

    #[test]
    fn url_without_scheme_rejects_a_url_with_another_scheme_or_a_port() {
        for url in [
            "http://github.com/cli/cli",
            "github.com/cli/cli",
            "https://",
            "https:///cli/cli",
            "https://github.com:443/cli/cli/releases/download/v2.0.0/checksums.txt",
            "https://user:pw@github.com/cli/cli",
        ] {
            assert!(
                matches!(url_without_scheme(url), Err(Error::NotAnHttpsUrl(_))),
                "accepted {url:?}"
            );
        }
    }
}
