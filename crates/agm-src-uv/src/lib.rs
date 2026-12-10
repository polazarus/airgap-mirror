//! `uv` source: GitHub release assets and the installer to a snapshot plan
//! (DESIGN §7.2, §7.3, §9.3; protocol §3.3).
//!
//! A `uv` repository mirrors one `uv` release, the python-build-standalone
//! release its Python builds come from, and the installer script (DESIGN
//! §9.3). [`parse_github_release`] reads the GitHub releases JSON of one
//! release into a [`GitHubRelease`]; [`plan_snapshot`] turns two of them,
//! plus the installer URL, into the raw files a snapshot of a `uv`
//! repository carries (protocol §3.3): the assets below `github.com` and
//! the installer below `astral.sh`.
//!
//! A snapshot path starts with the host the file is served from, because
//! the top level of a snapshot tree is the host name. There is no network
//! code here: fetching is the caller's part.

use std::collections::BTreeMap;
use std::fmt;

use agm_core::cjson;
use agm_core::store::Hash;

/// The host of the `uv` release assets and of the python-build-standalone
/// assets (protocol §3.3).
const GITHUB_HOST: &str = "github.com";

/// The prefix of a SHA-256 digest in the GitHub releases JSON.
const DIGEST_PREFIX: &str = "sha256:";

/// The longest asset name, in bytes.
const MAX_ASSET_NAME_LEN: usize = 128;

// ---------------------------------------------------------------------------
// errors
// ---------------------------------------------------------------------------

/// An error in the GitHub releases JSON, in an asset name or in a URL that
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
    /// A URL that is not `https` with a colon-free authority, so it has no
    /// snapshot path.
    NotAnHttpsUrl(String),
    /// A release asset URL that is not on `github.com`, so it has no path
    /// below `github.com` (protocol §3.3).
    NotGitHub(String),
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
            Error::NotAnHttpsUrl(url) => {
                write!(f, "not an https URL with a plain host: {url:?}")
            }
            Error::NotGitHub(url) => write!(f, "not a github.com URL: {url:?}"),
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
            | Error::NotAnHttpsUrl(_)
            | Error::NotGitHub(_) => None,
        }
    }
}

/// A required string that may not be empty.
fn non_empty(value: &str, field: &str) -> Result<String, Error> {
    if value.is_empty() {
        return Err(Error::wrong(field, "expected a non-empty string"));
    }
    Ok(value.to_string())
}

/// The SHA-256 of a `digest` field: `sha256:` and 64 lowercase hex
/// characters.
fn digest_sha256(value: &str, field: &str) -> Result<String, Error> {
    let Some(hex) = value.strip_prefix(DIGEST_PREFIX) else {
        return Err(Error::wrong(
            field,
            "expected `sha256:` and 64 lowercase hex characters",
        ));
    };
    if Hash::from_hex(hex).is_err() {
        return Err(Error::wrong(
            field,
            "expected `sha256:` and 64 lowercase hex characters",
        ));
    }
    Ok(hex.to_string())
}

// ---------------------------------------------------------------------------
// release assets
// ---------------------------------------------------------------------------

/// One asset of a GitHub release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseAsset {
    /// The asset's file name, e.g. `uv-x86_64-unknown-linux-gnu.tar.gz`.
    pub name: String,
    /// The URL the asset is fetched from.
    pub url: String,
    /// The SHA-256 of the asset, as 64 lowercase hex characters, when the
    /// release JSON gives a digest.
    pub sha256: Option<String>,
    /// The byte length, when the release JSON gives it.
    pub size: Option<u64>,
}

/// One GitHub release: its tag and its assets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitHubRelease {
    /// The tag the release downloads live under, e.g. `0.5.0`.
    pub tag: String,
    /// The assets, in the JSON's order.
    pub assets: Vec<ReleaseAsset>,
}

/// Parse the GitHub releases JSON of one release (DESIGN §9.3).
///
/// [`GitHubRelease::tag`] is `tag_name`, and every entry of `assets`
/// becomes a [`ReleaseAsset`]: `name` and `browser_download_url` are
/// required and may not be empty, `size` is the byte length, and a
/// `digest` of the form `sha256:<64 lowercase hex>` is
/// [`ReleaseAsset::sha256`]. An absent or `null` `size` or `digest` is
/// `None`. A release with no assets is fine.
///
/// The many other fields the API returns (`id`, `draft`, `prerelease`,
/// `content_type`, `uploader`, …) are ignored; every field this format
/// defines is checked.
///
/// # Errors
/// Returns [`Error::Json`] when the text is not JSON, [`Error::NotAnObject`]
/// when it is not an object, [`Error::MissingField`] for an absent
/// `tag_name`, `assets`, `assets[i].name` or
/// `assets[i].browser_download_url`, and [`Error::Field`] for one of those
/// with a wrong type or an empty string, for an asset that is not an
/// object, for a `size` that is not a non-negative integer, and for a
/// `digest` that is present but not `sha256:` plus 64 lowercase hex
/// characters.
pub fn parse_github_release(text: &str) -> Result<GitHubRelease, Error> {
    let value = cjson::from_cjson(text).map_err(Error::Json)?;
    let object = value.as_object().ok_or(Error::NotAnObject)?;
    let string = |field: &str| -> Result<String, Error> {
        let Some(value) = object.get(field) else {
            return Err(Error::missing(field));
        };
        let Some(text) = value.as_str() else {
            return Err(Error::wrong(field, "expected a string"));
        };
        non_empty(text, field)
    };
    let tag = string("tag_name")?;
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
                return Err(Error::missing(path.as_str()));
            };
            let Some(text) = value.as_str() else {
                return Err(Error::wrong(path.as_str(), "expected a string"));
            };
            non_empty(text, &path)
        };
        let name = string("name")?;
        let url = string("browser_download_url")?;
        // An absent or null size is none; anything else must be a
        // non-negative integer the JSON can carry.
        let path = format!("{parent}.size");
        let size = entry
            .get("size")
            .filter(|value| !value.is_null())
            .map(|value| {
                value
                    .as_u64()
                    .ok_or_else(|| Error::wrong(path.as_str(), "expected a non-negative integer"))
            })
            .transpose()?;
        // An absent or null digest is no digest; anything else must name
        // a SHA-256.
        let path = format!("{parent}.digest");
        let sha256 = entry
            .get("digest")
            .filter(|value| !value.is_null())
            .map(|value| {
                let Some(text) = value.as_str() else {
                    return Err(Error::wrong(path.as_str(), "expected a string"));
                };
                digest_sha256(text, &path)
            })
            .transpose()?;
        assets.push(ReleaseAsset {
            name,
            url,
            sha256,
            size,
        });
    }
    Ok(GitHubRelease { tag, assets })
}

// ---------------------------------------------------------------------------
// asset names and URLs
// ---------------------------------------------------------------------------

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

/// A snapshot path from a URL: the URL without its scheme (protocol §3.3).
///
/// The host name is the first segment of a snapshot path, so the
/// authority the URL names has to be a plain host name: a colon, and so a
/// port or user info with a password, never gets into a path (protocol
/// §3.2).
///
/// # Errors
/// Returns [`Error::NotAnHttpsUrl`] unless `url` starts with `https://`
/// and names a non-empty authority with no colon.
pub fn url_without_scheme(url: &str) -> Result<String, Error> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| Error::NotAnHttpsUrl(url.to_string()))?;
    let authority = rest
        .split_once('/')
        .map_or(rest, |(authority, _)| authority);
    if authority.is_empty() || authority.contains(':') {
        return Err(Error::NotAnHttpsUrl(url.to_string()));
    }
    Ok(rest.to_string())
}

// ---------------------------------------------------------------------------
// snapshot plan
// ---------------------------------------------------------------------------

/// One raw file a snapshot carries (protocol §3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanFile {
    /// The path in the snapshot tree, starting with the host name.
    pub path: String,
    /// The SHA-256 the content must have, when the release JSON gives one.
    pub sha256: Option<String>,
    /// The byte length, when the release JSON gives it.
    pub size: Option<u64>,
}

/// The raw files of one `uv` snapshot (protocol §3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UvPlan {
    /// The files, sorted by path.
    pub files: Vec<PlanFile>,
}

/// Plan the raw files of one `uv` snapshot (protocol §3.3).
///
/// Below `github.com`: the assets of `uv_release` and then those of
/// `python_release`, each at the path its `browser_download_url` gives
/// with the scheme dropped, that is
/// `<owner>/<repo>/releases/download/<tag>/<asset>` (DESIGN §9.3).
/// Below `astral.sh`: the installer, `installer_url` with its scheme
/// dropped, which is `astral.sh/uv/install.sh` for the upstream installer.
///
/// The files are sorted by path. A path both releases give appears once,
/// with the `uv` asset's hash and size. An asset keeps the `sha256` and
/// the `size` its release JSON gives it; the installer's hash and length
/// are unknown before the fetch, as is an asset's when the JSON has no
/// digest.
///
/// # Errors
/// Returns [`Error::NotAnHttpsUrl`] for a URL that is not `https` with a
/// colon-free authority, and [`Error::NotGitHub`] for a release asset
/// whose URL is not on `github.com`: neither has a path in the tree.
pub fn plan_snapshot(
    uv_release: &GitHubRelease,
    python_release: &GitHubRelease,
    installer_url: &str,
) -> Result<UvPlan, Error> {
    // Path to the hash and size the file's URL gives, so the map sorts
    // the files by path and a path given twice appears once.
    let mut files: BTreeMap<String, (Option<String>, Option<u64>)> = BTreeMap::new();
    for release in [uv_release, python_release] {
        for asset in &release.assets {
            let path = url_without_scheme(&asset.url)?;
            let host = path.split_once('/').map_or(path.as_str(), |(host, _)| host);
            if host != GITHUB_HOST {
                return Err(Error::NotGitHub(asset.url.clone()));
            }
            files
                .entry(path)
                .or_insert_with(|| (asset.sha256.clone(), asset.size));
        }
    }
    let installer = url_without_scheme(installer_url)?;
    files.entry(installer).or_insert((None, None));
    Ok(UvPlan {
        files: files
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

    /// A hash of the given tag, as a release JSON writes its digest.
    fn hash(tag: &str) -> String {
        Hash::of(tag.as_bytes()).to_hex()
    }

    /// One release asset, with a `digest` only when `digest` is given.
    fn asset_json(name: &str, url: &str, size: u64, digest: Option<&str>) -> String {
        let digest = digest.map_or_else(|| "null".to_string(), |text| format!("\"{text}\""));
        format!(
            concat!(
                "{{\"name\":\"{}\",\"browser_download_url\":\"{}\",",
                "\"size\":{},\"digest\":{},",
                "\"id\":7,\"content_type\":\"application/gzip\"}}",
            ),
            name, url, size, digest,
        )
    }

    /// One release asset below `github.com/<owner>/<repo>`.
    fn github_asset(
        name: &str,
        owner: &str,
        repo: &str,
        tag: &str,
        size: u64,
        digest: Option<&str>,
    ) -> String {
        let url = format!("https://github.com/{owner}/{repo}/releases/download/{tag}/{name}");
        asset_json(name, &url, size, digest)
    }

    /// A GitHub releases JSON document with the given assets.
    fn release_json(tag: &str, assets: &[String]) -> String {
        format!(
            "{{\"tag_name\":\"{tag}\",\"draft\":false,\"prerelease\":false,\"assets\":[{}],\"body\":\"notes\"}}",
            assets.join(","),
        )
    }

    /// One `uv` release: two assets, the first with a digest.
    fn uv_release() -> GitHubRelease {
        let name = "uv-x86_64-unknown-linux-gnu.tar.gz".to_string();
        let digest = format!("sha256:{}", hash(&name));
        let text = release_json(
            "0.5.0",
            &[
                github_asset(&name, "astral-sh", "uv", "0.5.0", 12_345_678, Some(&digest)),
                github_asset(
                    "uv-aarch64-apple-darwin.tar.gz",
                    "astral-sh",
                    "uv",
                    "0.5.0",
                    11_111_111,
                    None,
                ),
            ],
        );
        parse_github_release(&text).expect("the uv release parses")
    }

    /// One python-build-standalone release: one asset with a digest.
    fn python_release() -> GitHubRelease {
        let name = "cpython-3.12.7+20241002-aarch64-apple-darwin-install_only_stripped.tar.gz";
        let digest = format!("sha256:{}", hash(name));
        let text = release_json(
            "20241002",
            &[github_asset(
                name,
                "astral-sh",
                "python-build-standalone",
                "20241002",
                22_222_222,
                Some(&digest),
            )],
        );
        parse_github_release(&text).expect("the python release parses")
    }

    #[test]
    fn parses_a_release_with_two_assets_one_with_a_digest() {
        let release = uv_release();
        assert_eq!(release.tag, "0.5.0");
        assert_eq!(
            release.assets,
            vec![
                ReleaseAsset {
                    name: "uv-x86_64-unknown-linux-gnu.tar.gz".to_string(),
                    url: "https://github.com/astral-sh/uv/releases/download/0.5.0/uv-x86_64-unknown-linux-gnu.tar.gz".to_string(),
                    sha256: Some(hash("uv-x86_64-unknown-linux-gnu.tar.gz")),
                    size: Some(12_345_678),
                },
                ReleaseAsset {
                    name: "uv-aarch64-apple-darwin.tar.gz".to_string(),
                    url: "https://github.com/astral-sh/uv/releases/download/0.5.0/uv-aarch64-apple-darwin.tar.gz".to_string(),
                    sha256: None,
                    size: Some(11_111_111),
                },
            ]
        );
    }

    #[test]
    fn a_release_may_have_no_assets() {
        let release = parse_github_release(&release_json("0.5.0", &[])).expect("it parses");
        assert_eq!(release.tag, "0.5.0");
        assert_eq!(release.assets, Vec::<ReleaseAsset>::new());
    }

    #[test]
    fn a_null_size_and_a_null_digest_are_none() {
        let text = release_json(
            "0.5.0",
            &[concat!(
                "{\"name\":\"uv.tar.gz\",",
                "\"browser_download_url\":\"https://github.com/astral-sh/uv/releases/download/0.5.0/uv.tar.gz\",",
                "\"size\":null,\"digest\":null}",
            )
            .to_string()],
        );
        let release = parse_github_release(&text).expect("it parses");
        assert_eq!(release.assets[0].size, None);
        assert_eq!(release.assets[0].sha256, None);
    }

    #[test]
    fn rejects_a_digest_that_is_not_a_sha256() {
        let good = hash("uv.tar.gz");
        let cases = [
            good.to_uppercase(),
            good[..63].to_string(),
            format!("sha512:{good}"),
            good.clone(),
            format!("sha256:{}", "z".repeat(64)),
            String::new(),
        ];
        for bad in &cases {
            let name = "uv.tar.gz";
            let text = release_json(
                "0.5.0",
                &[github_asset(name, "astral-sh", "uv", "0.5.0", 1, Some(bad))],
            );
            assert!(
                matches!(
                    parse_github_release(&text),
                    Err(Error::Field { field, what })
                        if field == "assets[0].digest"
                            && what == "expected `sha256:` and 64 lowercase hex characters"
                ),
                "accepted digest {bad:?}"
            );
        }
    }

    #[test]
    fn rejects_an_asset_without_a_url_or_a_name() {
        let no_url = release_json(
            "0.5.0",
            &["{\"name\":\"uv.tar.gz\",\"size\":1}".to_string()],
        );
        assert!(matches!(
            parse_github_release(&no_url),
            Err(Error::MissingField { field }) if field == "assets[0].browser_download_url"
        ));
        let empty_url = release_json(
            "0.5.0",
            &["{\"name\":\"uv.tar.gz\",\"browser_download_url\":\"\"}".to_string()],
        );
        assert!(matches!(
            parse_github_release(&empty_url),
            Err(Error::Field { field, what })
                if field == "assets[0].browser_download_url"
                    && what == "expected a non-empty string"
        ));
        let no_name = release_json(
            "0.5.0",
            &["{\"browser_download_url\":\"https://github.com/a/b/releases/download/1/c.tar.gz\"}"
                .to_string()],
        );
        assert!(matches!(
            parse_github_release(&no_name),
            Err(Error::MissingField { field }) if field == "assets[0].name"
        ));
    }

    #[test]
    fn rejects_a_release_without_a_tag_or_assets() {
        assert!(matches!(
            parse_github_release("{\"assets\":[]}"),
            Err(Error::MissingField { field }) if field == "tag_name"
        ));
        assert!(matches!(
            parse_github_release("{\"tag_name\":\"0.5.0\"}"),
            Err(Error::MissingField { field }) if field == "assets"
        ));
        assert!(matches!(
            parse_github_release("{\"tag_name\":\"\",\"assets\":[]}"),
            Err(Error::Field { field, .. }) if field == "tag_name"
        ));
    }

    #[test]
    fn rejects_a_release_document_that_is_not_an_object_with_assets() {
        assert!(matches!(
            parse_github_release("[]"),
            Err(Error::NotAnObject)
        ));
        assert!(matches!(
            parse_github_release("{\"tag_name\":\"0.5.0\",\"assets\":{}}"),
            Err(Error::Field { field, .. }) if field == "assets"
        ));
        assert!(matches!(
            parse_github_release("{\"tag_name\":\"0.5.0\",\"assets\":[7]}"),
            Err(Error::Field { field, .. }) if field == "assets[0]"
        ));
        assert!(matches!(
            parse_github_release("{\"tag_name\":7,\"assets\":[]}"),
            Err(Error::Field { field, .. }) if field == "tag_name"
        ));
        assert!(matches!(parse_github_release("{"), Err(Error::Json(_))));
    }

    #[test]
    fn rejects_a_size_that_is_not_a_byte_length() {
        let text = release_json(
            "0.5.0",
            &[concat!(
                "{\"name\":\"uv.tar.gz\",",
                "\"browser_download_url\":\"https://github.com/astral-sh/uv/releases/download/0.5.0/uv.tar.gz\",",
                "\"size\":\"big\"}",
            )
            .to_string()],
        );
        assert!(matches!(
            parse_github_release(&text),
            Err(Error::Field { field, what })
                if field == "assets[0].size" && what == "expected a non-negative integer"
        ));
    }

    #[test]
    fn asset_names_are_one_to_one_hundred_and_twenty_eight_characters() {
        assert!(is_valid_asset_name("uv-x86_64-unknown-linux-gnu.tar.gz"));
        assert!(is_valid_asset_name("uv.sh"));
        assert!(is_valid_asset_name("a+b_c-d.e"));
        assert!(is_valid_asset_name(
            "cpython-3.12.7+20241002-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz"
        ));
        assert!(is_valid_asset_name(&"a".repeat(128)));
        assert!(!is_valid_asset_name(""));
        assert!(!is_valid_asset_name(&"a".repeat(129)));
        // No leading dot: not `.`, not `..`, and no `agm` metadata name.
        assert!(!is_valid_asset_name("."));
        assert!(!is_valid_asset_name(".."));
        assert!(!is_valid_asset_name(".agm-names"));
        assert!(!is_valid_asset_name("with space"));
        assert!(!is_valid_asset_name("with/slash"));
        assert!(!is_valid_asset_name("with:colon"));
        assert!(!is_valid_asset_name("wíth-accent"));
    }

    #[test]
    fn url_without_scheme_keeps_the_host_and_the_path() {
        assert_eq!(
            url_without_scheme(
                "https://github.com/astral-sh/uv/releases/download/0.5.0/uv-x86_64-unknown-linux-gnu.tar.gz"
            ),
            Ok(
                "github.com/astral-sh/uv/releases/download/0.5.0/uv-x86_64-unknown-linux-gnu.tar.gz"
                    .to_string()
            )
        );
        assert_eq!(
            url_without_scheme("https://astral.sh/uv/install.sh"),
            Ok("astral.sh/uv/install.sh".to_string())
        );
        assert_eq!(
            url_without_scheme("https://github.com"),
            Ok("github.com".to_string())
        );
    }

    #[test]
    fn url_without_scheme_rejects_a_url_without_https_or_with_a_colon() {
        for url in [
            "http://github.com/astral-sh/uv/releases/download/0.5.0/uv.tar.gz",
            "github.com/astral-sh/uv/releases/download/0.5.0/uv.tar.gz",
            "https://github.com:443/astral-sh/uv/releases/download/0.5.0/uv.tar.gz",
            "https://user:secret@github.com/astral-sh/uv/releases/download/0.5.0/uv.tar.gz",
            "https://",
            "https:///astral-sh/uv/releases/download/0.5.0/uv.tar.gz",
        ] {
            assert!(
                matches!(url_without_scheme(url), Err(Error::NotAnHttpsUrl(_))),
                "accepted {url:?}"
            );
        }
    }

    #[test]
    fn the_plan_holds_the_release_assets_and_the_installer_by_host() {
        let plan = plan_snapshot(
            &uv_release(),
            &python_release(),
            "https://astral.sh/uv/install.sh",
        )
        .expect("the plan builds");
        let paths: Vec<&str> = plan.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "astral.sh/uv/install.sh",
                "github.com/astral-sh/python-build-standalone/releases/download/20241002/cpython-3.12.7+20241002-aarch64-apple-darwin-install_only_stripped.tar.gz",
                "github.com/astral-sh/uv/releases/download/0.5.0/uv-aarch64-apple-darwin.tar.gz",
                "github.com/astral-sh/uv/releases/download/0.5.0/uv-x86_64-unknown-linux-gnu.tar.gz",
            ]
        );
        assert!(
            plan.files.iter().all(|file| !file.path.contains(':')),
            "a snapshot path carries no scheme"
        );
        // The installer has no hash and no size before the fetch.
        assert_eq!(plan.files[0].sha256, None);
        assert_eq!(plan.files[0].size, None);
        // The assets carry what the release JSON gives them.
        assert_eq!(
            plan.files[1].sha256,
            Some(hash(
                "cpython-3.12.7+20241002-aarch64-apple-darwin-install_only_stripped.tar.gz"
            ))
        );
        assert_eq!(plan.files[1].size, Some(22_222_222));
        assert_eq!(plan.files[2].sha256, None);
        assert_eq!(plan.files[2].size, Some(11_111_111));
        assert_eq!(
            plan.files[3].sha256,
            Some(hash("uv-x86_64-unknown-linux-gnu.tar.gz"))
        );
        assert_eq!(plan.files[3].size, Some(12_345_678));
    }

    #[test]
    fn the_plan_gives_a_path_both_releases_name_once() {
        let name = "uv-x86_64-unknown-linux-gnu.tar.gz";
        let digest = format!("sha256:{}", hash(name));
        let text = release_json(
            "0.5.0",
            &[github_asset(
                name,
                "astral-sh",
                "uv",
                "0.5.0",
                42,
                Some(&digest),
            )],
        );
        let first = parse_github_release(&text).expect("the release parses");
        let plan = plan_snapshot(&first, &first, "https://astral.sh/uv/install.sh")
            .expect("the plan builds");
        assert_eq!(plan.files.len(), 2);
        assert_eq!(plan.files[0].path, "astral.sh/uv/install.sh");
        assert_eq!(
            plan.files[1].path,
            format!("github.com/astral-sh/uv/releases/download/0.5.0/{name}")
        );
        assert_eq!(plan.files[1].sha256, Some(hash(name)));
        assert_eq!(plan.files[1].size, Some(42));
    }

    #[test]
    fn the_plan_rejects_an_asset_url_of_another_host() {
        let text = release_json(
            "0.5.0",
            &[asset_json(
                "uv-x86_64-unknown-linux-gnu.tar.gz",
                "https://gitlab.com/astral-sh/uv/releases/download/0.5.0/uv-x86_64-unknown-linux-gnu.tar.gz",
                1,
                None,
            )],
        );
        let foreign = parse_github_release(&text).expect("the release parses");
        assert!(matches!(
            plan_snapshot(&foreign, &python_release(), "https://astral.sh/uv/install.sh"),
            Err(Error::NotGitHub(url)) if url.starts_with("https://gitlab.com/")
        ));
        // The other direction too: a `github.com` asset in the python
        // release's place is fine, a foreign one is not.
        assert!(matches!(
            plan_snapshot(
                &python_release(),
                &foreign,
                "https://astral.sh/uv/install.sh"
            ),
            Err(Error::NotGitHub(_))
        ));
    }

    #[test]
    fn the_plan_rejects_an_asset_url_without_https() {
        let text = release_json(
            "0.5.0",
            &[asset_json(
                "uv-x86_64-unknown-linux-gnu.tar.gz",
                "http://github.com/astral-sh/uv/releases/download/0.5.0/uv-x86_64-unknown-linux-gnu.tar.gz",
                1,
                None,
            )],
        );
        let insecure = parse_github_release(&text).expect("the release parses");
        assert!(matches!(
            plan_snapshot(
                &insecure,
                &python_release(),
                "https://astral.sh/uv/install.sh"
            ),
            Err(Error::NotAnHttpsUrl(_))
        ));
    }

    #[test]
    fn the_plan_rejects_an_installer_url_without_a_place_in_the_tree() {
        assert!(matches!(
            plan_snapshot(
                &uv_release(),
                &python_release(),
                "http://astral.sh/uv/install.sh"
            ),
            Err(Error::NotAnHttpsUrl(_))
        ));
        assert!(matches!(
            plan_snapshot(
                &uv_release(),
                &python_release(),
                "https://astral.sh:443/uv/install.sh"
            ),
            Err(Error::NotAnHttpsUrl(_))
        ));
    }
}
