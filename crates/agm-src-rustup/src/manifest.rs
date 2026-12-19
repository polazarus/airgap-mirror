use std::collections::BTreeMap;

use agm_core::store::Hash;
use jiff::civil::Date;
use serde::Deserialize;

use crate::Error;
use crate::name::{is_valid_component_name, is_valid_target};
use crate::version::{validate_any_release, validate_stable};

/// The only channel-manifest version implemented by this crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManifestVersion {
    /// TOML channel manifest version 2.
    V2,
}

impl ManifestVersion {
    /// The version string used in the TOML document.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V2 => "2",
        }
    }
}

/// A strictly parsed rustup TOML v2 channel manifest.
///
/// Maps are ordered, so iteration is deterministic. The upstream
/// `[artifacts]` table is accepted and deliberately discarded: it is not
/// mirrored. Unknown fields everywhere else are refused by serde.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(try_from = "RawManifest")]
pub struct Manifest {
    /// The parsed manifest format version, always [`ManifestVersion::V2`].
    pub manifest_version: ManifestVersion,
    /// The release date, validated with `jiff`.
    pub date: Date,
    /// Packages by name, then target triple (or `*` for a wildcard).
    pub pkg: BTreeMap<String, Package>,
    /// Profile names and their manifest package names.
    pub profiles: Profiles,
    /// Configured component name to manifest package name.
    pub renames: BTreeMap<String, Rename>,
}

/// The serde representation before semantic validation.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    #[serde(rename = "manifest-version")]
    manifest_version: String,
    date: String,
    pkg: BTreeMap<String, Package>,
    #[serde(default)]
    profiles: Profiles,
    #[serde(default)]
    renames: BTreeMap<String, Rename>,
    #[serde(default, rename = "artifacts")]
    _artifacts: Option<toml::Value>,
}

impl TryFrom<RawManifest> for Manifest {
    type Error = Error;

    fn try_from(raw: RawManifest) -> Result<Self, Self::Error> {
        if raw.manifest_version != "2" {
            return Err(Error::field(
                "manifest-version",
                "only manifest-version = \"2\" is supported",
            ));
        }
        let date = raw
            .date
            .parse::<Date>()
            .map_err(|_| Error::field("date", "expected a valid YYYY-MM-DD calendar date"))?;
        if raw.date != date.to_string() {
            return Err(Error::field("date", "expected zero-padded YYYY-MM-DD"));
        }
        if let Some(rust) = raw.pkg.get("rust") {
            let version =
                rust.version.split_whitespace().next().ok_or_else(|| {
                    Error::field("pkg.rust.version", "the version string is empty")
                })?;
            validate_any_release(version)?;
        }
        for (name, package) in &raw.pkg {
            validate_package(name, package)?;
        }
        for (name, rename) in &raw.renames {
            if !is_valid_component_name(name) || !is_valid_component_name(&rename.to) {
                return Err(Error::field(
                    format!("renames.{name}"),
                    "invalid component name or rename destination",
                ));
            }
        }
        for (profile, names) in raw.profiles.iter() {
            for name in names {
                if !is_valid_component_name(name) {
                    return Err(Error::field(
                        format!("profiles.{profile}.{name}"),
                        "invalid component name",
                    ));
                }
            }
        }
        Ok(Self {
            manifest_version: ManifestVersion::V2,
            date,
            pkg: raw.pkg,
            profiles: raw.profiles,
            renames: raw.renames,
        })
    }
}

impl Manifest {
    /// Look up one package by its manifest name.
    #[must_use]
    pub fn package(&self, name: &str) -> Option<&Package> {
        self.pkg.get(name)
    }

    /// Look up one package target, including the wildcard target `*`.
    #[must_use]
    pub fn target(&self, package: &str, target: &str) -> Option<&Target> {
        self.package(package)?.target.get(target)
    }

    /// Iterate over every package-target table in sorted map order.
    pub fn target_entries(&self) -> impl Iterator<Item = (&str, &str, &Target)> {
        self.pkg.iter().flat_map(|(package_name, package)| {
            package.target.iter().map(move |(target_name, target)| {
                (package_name.as_str(), target_name.as_str(), target)
            })
        })
    }

    /// Count target tables marked `available = false`.
    #[must_use]
    pub fn unavailable_count(&self) -> usize {
        self.target_entries()
            .filter(|(_, _, target)| !target.available)
            .count()
    }

    /// Extract and validate the release version from `pkg.rust.version`.
    ///
    /// Only the first whitespace-separated token is used, so the trailing
    /// commit hash and date in rust's version string are not path input.
    ///
    /// # Errors
    /// Returns an error when `pkg.rust.version` is absent or its first token
    /// is not a safe stable, beta, or nightly release version.
    pub fn release_version(&self) -> Result<&str, Error> {
        let package = self
            .pkg
            .get("rust")
            .ok_or_else(|| Error::field("pkg.rust.version", "package is missing"))?;
        let version = package
            .version
            .split_whitespace()
            .next()
            .ok_or_else(|| Error::field("pkg.rust.version", "the version string is empty"))?;
        validate_any_release(version)?;
        Ok(version)
    }
}

/// One `[pkg.<name>]` table.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Package {
    /// The package's full upstream version string.
    pub version: String,
    /// An upstream commit hash that planning deliberately does not use.
    #[serde(default)]
    pub git_commit_hash: Option<String>,
    /// Archive and component tables by target triple or `*`.
    pub target: BTreeMap<String, Target>,
}

/// One `[pkg.<name>.target.<triple>]` table.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// Whether upstream makes this target available.
    pub available: bool,
    /// Gzip archive URL; empty is accepted only for an unavailable old target.
    #[serde(default)]
    pub url: Option<String>,
    /// SHA-256 paired with [`Target::url`].
    #[serde(default)]
    pub hash: Option<String>,
    /// XZ archive URL.
    #[serde(default)]
    pub xz_url: Option<String>,
    /// SHA-256 paired with [`Target::xz_url`].
    #[serde(default)]
    pub xz_hash: Option<String>,
    /// Zstandard archive URL, modeled so its presence is never overlooked.
    #[serde(default)]
    pub zst_url: Option<String>,
    /// SHA-256 paired with [`Target::zst_url`].
    #[serde(default)]
    pub zst_hash: Option<String>,
    /// Components attached to this target by the manifest.
    #[serde(default)]
    pub components: Vec<Component>,
    /// Extensions attached to this target by the manifest.
    #[serde(default)]
    pub extensions: Vec<Component>,
}

/// One `{ pkg, target }` component or extension reference.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Component {
    /// The referenced manifest package.
    pub pkg: String,
    /// The referenced target triple or `*`.
    pub target: String,
}

/// The three profile arrays defined by rustup channel manifests.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Profiles {
    /// Packages in the `minimal` profile.
    pub minimal: Vec<String>,
    /// Packages in the `default` profile.
    pub default: Vec<String>,
    /// Packages in the `complete` profile.
    pub complete: Vec<String>,
}

impl Profiles {
    /// Iterate over profile names and package names in fixed profile order.
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &Vec<String>)> {
        [
            ("minimal", &self.minimal),
            ("default", &self.default),
            ("complete", &self.complete),
        ]
        .into_iter()
    }
}

/// One nested `[renames.<name>]` table.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Rename {
    /// The manifest package name to use instead of the configured name.
    pub to: String,
}

/// The strict `rustup/release-stable.toml` document.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseStable {
    /// The release-file schema version; only `"1"` is supported.
    #[serde(rename = "schema-version")]
    pub schema_version: String,
    /// The rustup installer version to place below `rustup/archive/`.
    pub version: String,
}

/// Parse and semantically validate a TOML v2 channel manifest.
///
/// Every offered archive URL must be HTTPS with a safe snapshot path and
/// every offered hash must be 64 lowercase hex characters. URL/hash fields
/// must occur in pairs. Empty gzip fields are accepted only in pairs on an
/// unavailable target, for old manifests such as Rust 1.8.0.
///
/// # Errors
/// Returns [`Error::Toml`] for TOML syntax, type, or unknown-field errors,
/// and a structured [`Error`] for invalid dates, names, URLs, or hashes.
pub fn parse_manifest(text: &str) -> Result<Manifest, Error> {
    let raw =
        toml::from_str::<RawManifest>(text).map_err(|error| Error::Toml(error.to_string()))?;
    Manifest::try_from(raw)
}

/// Parse and validate `rustup/release-stable.toml`.
///
/// # Errors
/// Returns [`Error::Toml`] for syntax, type, or unknown fields, and
/// [`Error::Field`] or [`Error::InvalidVersion`] for unsupported values.
pub fn parse_release_stable(text: &str) -> Result<ReleaseStable, Error> {
    let release =
        toml::from_str::<ReleaseStable>(text).map_err(|error| Error::Toml(error.to_string()))?;
    if release.schema_version != "1" {
        return Err(Error::field(
            "schema-version",
            "only schema-version = \"1\" is supported",
        ));
    }
    validate_stable(&release.version)?;
    Ok(release)
}

/// Validate package, target, component, archive URL, and hash fields.
fn validate_package(name: &str, package: &Package) -> Result<(), Error> {
    if !is_valid_component_name(name) {
        return Err(Error::field(format!("pkg.{name}"), "invalid package name"));
    }
    for (target_name, target) in &package.target {
        let section = format!("pkg.{name}.target.{target_name}");
        if target_name != "*" && !is_valid_target(target_name) {
            return Err(Error::field(section, "invalid target triple"));
        }
        for component in target.components.iter().chain(&target.extensions) {
            if !is_valid_component_name(&component.pkg)
                || (component.target != "*" && !is_valid_target(&component.target))
            {
                return Err(Error::field(
                    format!("{section}.components"),
                    "invalid component package or target",
                ));
            }
        }
        let gzip = validate_archive_pair(
            &section,
            "url/hash",
            target.available,
            target.url.as_deref(),
            target.hash.as_deref(),
        )?;
        let xz = validate_archive_pair(
            &section,
            "xz_url/xz_hash",
            target.available,
            target.xz_url.as_deref(),
            target.xz_hash.as_deref(),
        )?;
        let zst = validate_archive_pair(
            &section,
            "zst_url/zst_hash",
            target.available,
            target.zst_url.as_deref(),
            target.zst_hash.as_deref(),
        )?;
        if target.available && !(gzip || xz || zst) {
            return Err(Error::field(
                section,
                "an available target needs at least one complete archive URL/hash pair",
            ));
        }
    }
    Ok(())
}

/// Validate one optional URL/hash pair and report whether it has content.
fn validate_archive_pair(
    section: &str,
    field: &str,
    available: bool,
    url: Option<&str>,
    hash: Option<&str>,
) -> Result<bool, Error> {
    let (Some(url), Some(hash)) = (url, hash) else {
        if url.is_none() && hash.is_none() {
            return Ok(false);
        }
        return Err(Error::field(
            format!("{section}.{field}"),
            "URL and hash must be supplied together",
        ));
    };
    if url.is_empty() && hash.is_empty() {
        if available {
            return Err(Error::field(
                format!("{section}.{field}"),
                "empty URL/hash fields are allowed only when available = false",
            ));
        }
        return Ok(false);
    }
    if url.is_empty() || hash.is_empty() {
        return Err(Error::field(
            format!("{section}.{field}"),
            "URL and hash must both be nonempty",
        ));
    }
    Hash::from_hex(hash).map_err(|_| {
        Error::field(
            format!("{section}.{field}"),
            "expected a SHA-256 of 64 lowercase hex characters",
        )
    })?;
    agm_core::url::served_path(url)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "af0ca83f2915f0cd4a75dccb9d0de3194ec6d351797da489b77befa7e045c270";

    /// A small valid manifest with one host and one wildcard package.
    fn valid_text() -> String {
        format!(
            "manifest-version = \"2\"\n\
             date = \"2026-11-27\"\n\
             [pkg.rust]\n\
             version = \"1.100.1 (20ddd0171 2026-11-25)\"\n\
             git_commit_hash = \"20ddd01716a87c0fcf06ae4752d85a4abc15bcdf\"\n\
             [pkg.rust.target.x86_64-unknown-linux-gnu]\n\
             available = true\n\
             url = \"https://static.rust-lang.org/dist/2026-11-27/rust.tar.gz\"\n\
             hash = \"{HASH}\"\n\
             xz_url = \"https://static.rust-lang.org/dist/2026-11-27/rust.tar.xz\"\n\
             xz_hash = \"{HASH}\"\n\
             components = [{{ pkg = \"rustc\", target = \"x86_64-unknown-linux-gnu\" }}]\n\
             extensions = [{{ pkg = \"rust-src\", target = \"*\" }}]\n\
             [pkg.rustc]\n\
             version = \"1.100.1\"\n\
             [pkg.rustc.target.x86_64-unknown-linux-gnu]\n\
             available = true\n\
             url = \"https://static.rust-lang.org/dist/2026-11-27/rustc.tar.gz\"\n\
             hash = \"{HASH}\"\n\
             [pkg.rust-src]\n\
             version = \"1.100.1\"\n\
             [pkg.rust-src.target.\"*\"]\n\
             available = true\n\
             url = \"https://static.rust-lang.org/dist/2026-11-27/rust-src.tar.gz\"\n\
             hash = \"{HASH}\"\n\
             [profiles]\n\
             minimal = [\"rustc\"]\n\
             default = [\"rustc\"]\n\
             complete = [\"rustc\", \"rust-src\"]\n\
             [renames.rust-src]\n\
             to = \"rust-src\"\n\
             [artifacts.source-code.target.\"*\"]\n\
             available = true\n\
             anything = \"is deliberately ignored\"\n"
        )
    }

    #[test]
    fn parses_typed_nested_tables_and_ignores_only_artifacts() {
        let manifest = parse_manifest(&valid_text()).expect("valid manifest");
        assert_eq!(manifest.manifest_version.as_str(), "2");
        assert_eq!(manifest.date.to_string(), "2026-11-27");
        assert_eq!(manifest.release_version(), Ok("1.100.1"));
        assert_eq!(manifest.target_entries().count(), 3);
        assert_eq!(
            manifest
                .target("rust", "x86_64-unknown-linux-gnu")
                .expect("host")
                .extensions[0],
            Component {
                pkg: "rust-src".to_string(),
                target: "*".to_string(),
            }
        );
        assert_eq!(manifest.renames["rust-src"].to, "rust-src".to_string());
    }

    #[test]
    fn unknown_fields_are_refused_outside_artifacts() {
        for (needle, replacement) in [
            (
                "date = \"2026-11-27\"",
                "date = \"2026-11-27\"\nunknown = true",
            ),
            ("git_commit_hash =", "unknown = true\ngit_commit_hash ="),
            (
                "available = true\nurl",
                "available = true\nunknown = true\nurl",
            ),
            ("to = \"rust-src\"", "to = \"rust-src\"\nunknown = true"),
            (
                "minimal = [\"rustc\"]",
                "minimal = [\"rustc\"]\nfuture = []",
            ),
        ] {
            let text = valid_text().replacen(needle, replacement, 1);
            assert!(
                matches!(parse_manifest(&text), Err(Error::Toml(_))),
                "{needle}"
            );
        }
    }

    #[test]
    fn old_unavailable_empty_pairs_are_valid_but_not_for_available_targets() {
        let old = valid_text().replacen(
            "available = true\nurl = \"https://static.rust-lang.org/dist/2026-11-27/rustc.tar.gz\"\nhash = \"af0ca83f2915f0cd4a75dccb9d0de3194ec6d351797da489b77befa7e045c270\"",
            "available = false\nurl = \"\"\nhash = \"\"",
            1,
        );
        assert!(parse_manifest(&old).is_ok());
        let available = old.replacen("available = false", "available = true", 1);
        assert!(matches!(
            parse_manifest(&available),
            Err(Error::Field { .. })
        ));
    }

    #[test]
    fn rejects_bad_dates_versions_hashes_urls_and_incomplete_pairs() {
        for (needle, replacement) in [
            ("2026-11-27\"", "2026-02-30\""),
            ("manifest-version = \"2\"", "manifest-version = \"1\""),
            ("1.100.1 (20ddd0171 2026-11-25)", "1.100.1/evil (20ddd0171)"),
            (HASH, "ABC"),
            (
                "https://static.rust-lang.org/dist/2026-11-27/rust.tar.gz",
                "http://static.rust-lang.org/dist/2026-11-27/rust.tar.gz",
            ),
            (
                "xz_hash = \"af0ca83f2915f0cd4a75dccb9d0de3194ec6d351797da489b77befa7e045c270\"\n",
                "",
            ),
        ] {
            let text = valid_text().replacen(needle, replacement, 1);
            assert!(parse_manifest(&text).is_err(), "{needle}");
        }
    }

    #[test]
    fn release_stable_is_strict_and_validated() {
        let release = parse_release_stable("schema-version = '1'\nversion = '1.29.4'\n")
            .expect("release file");
        assert_eq!(release.version, "1.29.4");
        assert!(
            parse_release_stable("schema-version = '1'\nversion = '1.29.4'\nextra = true\n")
                .is_err()
        );
        assert!(parse_release_stable("schema-version = '2'\nversion = '1.29.4'\n").is_err());
        assert!(parse_release_stable("schema-version = '1'\nversion = '../1.29.4'\n").is_err());
    }
}
