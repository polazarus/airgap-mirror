use std::collections::BTreeSet;
use std::fmt;
use std::num::NonZeroUsize;
use std::str::FromStr;

use jiff::civil::Date;

use crate::Error;
use crate::manifest::Manifest;
use crate::name::is_valid_channel_file_name;
use crate::version::{
    validate_any_release, validate_beta, validate_explicit, validate_nightly, validate_stable,
};

/// The host serving channel manifests, component archives, and rustup itself.
pub const DIST_HOST: &str = "static.rust-lang.org";
/// The host serving the rustup installer shell script.
pub const INSTALLER_SCRIPT_HOST: &str = "sh.rustup.rs";

/// A tracking channel with exact dated entries in `manifests.txt`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Channel {
    /// The stable release channel.
    Stable,
    /// The beta release channel.
    Beta,
    /// The nightly release channel.
    Nightly,
}

impl Channel {
    /// The exact name used in paths and toolchain configuration.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
            Self::Nightly => "nightly",
        }
    }
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Channel {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "stable" => Ok(Self::Stable),
            "beta" => Ok(Self::Beta),
            "nightly" => Ok(Self::Nightly),
            _ => Err(Error::InvalidChannel(text.to_string())),
        }
    }
}

/// An exact channel manifest below a `YYYY-MM-DD` directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DatedChannel {
    /// The tracking channel named by the manifest file.
    pub channel: Channel,
    /// The dated directory and manifest release date.
    pub date: Date,
}

impl DatedChannel {
    /// The served path of this exact dated manifest, without sidecars.
    #[must_use]
    pub fn manifest_path(self) -> String {
        dated_manifest_path(self)
    }

    /// The HTTPS URL of this exact dated manifest, without sidecars.
    #[must_use]
    pub fn manifest_url(self) -> String {
        url_for_path(&self.manifest_path())
    }
}

/// A validated nonzero `latest-n` request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LatestN {
    /// The channel whose exact dated entries are counted.
    pub channel: Channel,
    /// The number of distinct latest entries to select.
    pub n: NonZeroUsize,
}

/// A toolchain selector accepted by the pure online-planning boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Toolchain {
    /// An explicit stable or beta version such as `1.100.1`.
    ExplicitVersion(String),
    /// An exact dated stable, beta, or nightly manifest.
    Dated(DatedChannel),
    /// A moving stable, beta, or nightly channel.
    Tracking(Channel),
    /// The last N exact dated entries of one channel.
    LatestN(LatestN),
}

impl Toolchain {
    /// Construct a `latest-n` selector, refusing zero at the config boundary.
    ///
    /// # Errors
    /// Returns [`Error::Field`] when `n` is zero.
    pub fn latest_n(channel: Channel, n: usize) -> Result<Self, Error> {
        let n = NonZeroUsize::new(n)
            .ok_or_else(|| Error::field("latest-n.n", "N must be at least one"))?;
        Ok(Self::LatestN(LatestN { channel, n }))
    }

    /// The first manifest path the online stage must fetch.
    ///
    /// `latest-n` returns `Ok(None)`: it first needs exact entries from
    /// [`ManifestList`]. Other selectors return their one initial path.
    ///
    /// # Errors
    /// Returns [`Error::InvalidVersion`] if a hand-built explicit variant
    /// contains an unsafe version.
    pub fn initial_manifest_path(&self) -> Result<Option<String>, Error> {
        match self {
            Self::ExplicitVersion(version) => explicit_manifest_path(version).map(Some),
            Self::Dated(dated) => Ok(Some(dated.manifest_path())),
            Self::Tracking(channel) => Ok(Some(tracking_manifest_path(*channel))),
            Self::LatestN(_) => Ok(None),
        }
    }

    /// The HTTPS URL corresponding to [`Toolchain::initial_manifest_path`].
    ///
    /// # Errors
    /// Returns an error under the same conditions as
    /// [`Toolchain::initial_manifest_path`].
    pub fn initial_manifest_url(&self) -> Result<Option<String>, Error> {
        Ok(self
            .initial_manifest_path()?
            .map(|path| url_for_path(&path)))
    }
}

/// Parse an explicit version, dated channel, or tracking channel.
///
/// Dated forms are `stable-YYYY-MM-DD`, `beta-YYYY-MM-DD`, and
/// `nightly-YYYY-MM-DD`; calendar validation is performed by `jiff`.
/// `latest-n` is constructed with [`Toolchain::latest_n`] because it also
/// carries a nonzero count.
///
/// # Errors
/// Returns [`Error::InvalidToolchain`], [`Error::InvalidVersion`], or
/// [`Error::InvalidChannel`] for input outside those forms.
pub fn parse_toolchain(text: &str) -> Result<Toolchain, Error> {
    if let Ok(channel) = Channel::from_str(text) {
        return Ok(Toolchain::Tracking(channel));
    }
    for channel in [Channel::Stable, Channel::Beta, Channel::Nightly] {
        let prefix = format!("{}-", channel.as_str());
        if let Some(date) = text.strip_prefix(&prefix) {
            let date = date
                .parse::<Date>()
                .map_err(|_| Error::InvalidToolchain(text.to_string()))?;
            if date.to_string() != text[prefix.len()..] {
                return Err(Error::InvalidToolchain(text.to_string()));
            }
            return Ok(Toolchain::Dated(DatedChannel { channel, date }));
        }
    }
    if text
        .bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_digit())
    {
        validate_explicit(text)?;
        return Ok(Toolchain::ExplicitVersion(text.to_string()));
    }
    Err(Error::InvalidToolchain(text.to_string()))
}

/// One generic dated entry parsed from `manifests.txt`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ManifestListEntry {
    date: Date,
    name: String,
    path: String,
}

impl ManifestListEntry {
    /// The entry's dated directory.
    #[must_use]
    pub const fn date(&self) -> Date {
        self.date
    }

    /// The exact name between `channel-rust-` and `.toml`.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The validated scheme-less upstream path.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The entry's HTTPS URL.
    #[must_use]
    pub fn url(&self) -> String {
        url_for_path(&self.path)
    }
}

/// The distinct, sorted entries of an upstream `manifests.txt` document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManifestList {
    entries: BTreeSet<ManifestListEntry>,
}

impl ManifestList {
    /// Iterate over distinct entries sorted by date, name, and path.
    pub fn entries(&self) -> impl Iterator<Item = &ManifestListEntry> {
        self.entries.iter()
    }

    /// The number of distinct entries; repeated upstream lines count once.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the list has no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Select the last N exact dated entries for one tracking channel.
    ///
    /// Versioned and oddly named beta entries do not match the exact channel
    /// name. Missing calendar dates are not synthesized, and duplicate lines
    /// do not consume the selection count.
    ///
    /// # Errors
    /// Returns [`Error::Field`] for N=0 and
    /// [`Error::NotEnoughManifests`] when fewer than N exact entries exist.
    pub fn latest_n(&self, channel: Channel, n: usize) -> Result<Vec<DatedChannel>, Error> {
        if n == 0 {
            return Err(Error::field("latest-n.n", "N must be at least one"));
        }
        let matching: Vec<&ManifestListEntry> = self
            .entries
            .iter()
            .filter(|entry| entry.name == channel.as_str())
            .collect();
        if matching.len() < n {
            return Err(Error::NotEnoughManifests {
                channel: channel.to_string(),
                requested: n,
                available: matching.len(),
            });
        }
        Ok(matching[matching.len() - n..]
            .iter()
            .map(|entry| DatedChannel {
                channel,
                date: entry.date,
            })
            .collect())
    }
}

/// Parse and validate every line of an upstream `manifests.txt` document.
///
/// Entries are scheme-less
/// `static.rust-lang.org/dist/YYYY-MM-DD/channel-rust-<name>.toml` paths.
/// Generic versioned names are valid and retained, but [`ManifestList::latest_n`]
/// matches only the requested exact tracking name. Duplicate lines are
/// deduplicated and iteration is sorted.
///
/// # Errors
/// Returns [`Error::InvalidManifestList`] for a malformed line, unsafe name,
/// invalid calendar date, blank interior line, or CRLF input.
pub fn parse_manifests_txt(text: &str) -> Result<ManifestList, Error> {
    if text.is_empty() {
        return Err(Error::InvalidManifestList {
            line: 1,
            what: "expected at least one path".to_string(),
        });
    }
    if let Some(carriage_return) = text.find('\r') {
        return Err(Error::InvalidManifestList {
            line: text[..carriage_return]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count()
                + 1,
            what: "CRLF is not accepted; expected LF-only paths".to_string(),
        });
    }
    let mut entries = BTreeSet::new();
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        let invalid = |what: &str| Error::InvalidManifestList {
            line: number,
            what: what.to_string(),
        };
        if line.is_empty() || line.contains('\r') {
            return Err(invalid("expected one nonempty LF-terminated path"));
        }
        let rest = line
            .strip_prefix("static.rust-lang.org/dist/")
            .ok_or_else(|| invalid("expected the static.rust-lang.org/dist/ prefix"))?;
        let (date_text, filename) = rest
            .split_once('/')
            .ok_or_else(|| invalid("expected a date and a manifest filename"))?;
        if filename.contains('/') {
            return Err(invalid("the manifest filename must be one path segment"));
        }
        let date = date_text
            .parse::<Date>()
            .map_err(|_| invalid("invalid YYYY-MM-DD calendar date"))?;
        if date.to_string() != date_text {
            return Err(invalid("expected a zero-padded YYYY-MM-DD date"));
        }
        let name = filename
            .strip_prefix("channel-rust-")
            .and_then(|name| name.strip_suffix(".toml"))
            .ok_or_else(|| invalid("expected channel-rust-<name>.toml"))?;
        if !is_valid_channel_file_name(name) {
            return Err(invalid("unsafe or empty channel manifest name"));
        }
        let path = format!("{DIST_HOST}/dist/{date}/{filename}");
        entries.insert(ManifestListEntry {
            date,
            name: name.to_string(),
            path,
        });
    }
    Ok(ManifestList { entries })
}

/// One fetched release and the aliases its manifest bytes can serve.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ManifestRelease {
    /// The tracking channel this release was selected through.
    pub channel: Channel,
    /// The manifest's validated date.
    pub date: Date,
    /// The first token of `pkg.rust.version`.
    pub version: String,
}

impl ManifestRelease {
    /// Build a release from a fetched manifest and its selected channel/date.
    ///
    /// # Errors
    /// Returns an error for a date mismatch, missing rust version, unsafe
    /// version, or a version suffix that does not belong to `channel`.
    pub fn from_manifest(channel: Channel, date: Date, manifest: &Manifest) -> Result<Self, Error> {
        if date != manifest.date {
            return Err(Error::MismatchedManifestDate {
                expected: date.to_string(),
                actual: manifest.date.to_string(),
            });
        }
        let version = manifest.release_version()?;
        validate_channel_version(channel, version)?;
        Ok(Self {
            channel,
            date,
            version: version.to_string(),
        })
    }
}

/// A resolved selector and the release metadata needed for manifest aliases.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestSelection {
    /// Keep only the explicit version's own top-level manifest path.
    ExplicitVersion(String),
    /// Keep only the exact dated channel manifest path.
    Dated(DatedChannel),
    /// A tracking or latest-N resolution; each release has dated and
    /// versioned paths, and the newest per channel also has a canonical path.
    Releases(Vec<ManifestRelease>),
}

/// Combine a toolchain selector with releases fetched by the online stage.
///
/// Explicit and dated selectors take no release metadata. Tracking takes
/// exactly one matching release. Latest-N takes exactly N matching releases.
///
/// # Errors
/// Returns [`Error::Field`] when release counts or channels do not match the
/// selector, and [`Error::EmptySelection`] for an empty release list.
pub fn resolve_manifest_selection(
    toolchain: &Toolchain,
    releases: Vec<ManifestRelease>,
) -> Result<ManifestSelection, Error> {
    match toolchain {
        Toolchain::ExplicitVersion(version) => {
            require_no_releases(&releases)?;
            validate_explicit(version)?;
            Ok(ManifestSelection::ExplicitVersion(version.clone()))
        }
        Toolchain::Dated(dated) => {
            require_no_releases(&releases)?;
            Ok(ManifestSelection::Dated(*dated))
        }
        Toolchain::Tracking(channel) => {
            if releases.len() != 1 || releases[0].channel != *channel {
                return Err(Error::field(
                    "toolchains",
                    "a tracking selector needs exactly one release from its channel",
                ));
            }
            Ok(ManifestSelection::Releases(releases))
        }
        Toolchain::LatestN(latest) => {
            if releases.len() != latest.n.get()
                || releases
                    .iter()
                    .any(|release| release.channel != latest.channel)
            {
                return Err(Error::field(
                    "toolchains",
                    "latest-n needs exactly N releases from its requested channel",
                ));
            }
            if releases.is_empty() {
                return Err(Error::EmptySelection);
            }
            Ok(ManifestSelection::Releases(releases))
        }
    }
}

/// Require that explicit and dated-only selections have no alias metadata.
fn require_no_releases(releases: &[ManifestRelease]) -> Result<(), Error> {
    if releases.is_empty() {
        Ok(())
    } else {
        Err(Error::field(
            "toolchains",
            "explicit and dated-only selectors do not take resolved releases",
        ))
    }
}

/// The canonical moving-channel manifest path.
#[must_use]
pub fn tracking_manifest_path(channel: Channel) -> String {
    format!("{DIST_HOST}/dist/channel-rust-{}.toml", channel.as_str())
}

/// The exact dated channel manifest path.
#[must_use]
pub fn dated_manifest_path(dated: DatedChannel) -> String {
    format!(
        "{DIST_HOST}/dist/{}/channel-rust-{}.toml",
        dated.date,
        dated.channel.as_str()
    )
}

/// The top-level path of an explicit stable or beta version.
///
/// # Errors
/// Returns [`Error::InvalidVersion`] for a version outside rustup's explicit
/// syntax or one containing path syntax.
pub fn explicit_manifest_path(version: &str) -> Result<String, Error> {
    validate_explicit(version)?;
    Ok(versioned_manifest_path_unchecked(version))
}

/// The top-level path of a release version extracted from a manifest.
///
/// Unlike an explicit toolchain selector, this also accepts the `-nightly`
/// suffix needed for latest-N nightly aliases.
///
/// # Errors
/// Returns [`Error::InvalidVersion`] for an unsafe or malformed version.
pub fn versioned_manifest_path(version: &str) -> Result<String, Error> {
    validate_any_release(version)?;
    Ok(versioned_manifest_path_unchecked(version))
}

/// Construct a versioned path after its version has been validated.
fn versioned_manifest_path_unchecked(version: &str) -> String {
    format!("{DIST_HOST}/dist/channel-rust-{version}.toml")
}

/// Validate that a release version has the suffix required by its channel.
pub(crate) fn validate_channel_version(channel: Channel, version: &str) -> Result<(), Error> {
    match channel {
        Channel::Stable => validate_stable(version),
        Channel::Beta => validate_beta(version),
        Channel::Nightly => validate_nightly(version),
    }
}

/// Turn a validated scheme-less served path into its original HTTPS URL.
#[must_use]
pub(crate) fn url_for_path(path: &str) -> String {
    format!("https://{path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toolchain_forms_and_initial_paths_are_exact() {
        let explicit = parse_toolchain("1.100.1").expect("explicit");
        assert_eq!(
            explicit.initial_manifest_path(),
            Ok(Some(
                "static.rust-lang.org/dist/channel-rust-1.100.1.toml".to_string()
            ))
        );
        let dated = parse_toolchain("nightly-2024-02-29").expect("dated");
        assert_eq!(
            dated.initial_manifest_url(),
            Ok(Some(
                "https://static.rust-lang.org/dist/2024-02-29/channel-rust-nightly.toml"
                    .to_string()
            ))
        );
        assert_eq!(
            parse_toolchain("stable").expect("tracking"),
            Toolchain::Tracking(Channel::Stable)
        );
        assert_eq!(
            Toolchain::latest_n(Channel::Beta, 2)
                .expect("latest")
                .initial_manifest_path(),
            Ok(None)
        );
        for invalid in [
            "nightly-2023-02-29",
            "stable-2026-02-30",
            "1.0.999",
            "1.100.1/evil",
            "latest-n",
            "Stable",
        ] {
            assert!(parse_toolchain(invalid).is_err(), "{invalid}");
        }
        assert!(Toolchain::latest_n(Channel::Stable, 0).is_err());
    }

    /// A list with gaps, duplicates, exact channels, and unrelated versions.
    fn list_text() -> String {
        "static.rust-lang.org/dist/2026-01-01/channel-rust-nightly.toml\n\
         static.rust-lang.org/dist/2026-01-03/channel-rust-nightly.toml\n\
         static.rust-lang.org/dist/2026-01-03/channel-rust-nightly.toml\n\
         static.rust-lang.org/dist/2026-01-03/channel-rust-1.103.0-nightly.toml\n\
         static.rust-lang.org/dist/2026-01-04/channel-rust-nightly.toml\n\
         static.rust-lang.org/dist/2026-01-04/channel-rust-1.101-beta.toml\n\
         static.rust-lang.org/dist/2026-01-04/channel-rust-beta.toml\n"
            .to_string()
    }

    #[test]
    fn latest_n_uses_exact_distinct_entries_and_does_not_fill_gaps() {
        let list = parse_manifests_txt(&list_text()).expect("list");
        assert_eq!(list.len(), 6);
        let latest = list.latest_n(Channel::Nightly, 2).expect("two nightlies");
        assert_eq!(
            latest
                .iter()
                .map(|entry| entry.date.to_string())
                .collect::<Vec<_>>(),
            ["2026-01-03", "2026-01-04"]
        );
        assert_eq!(
            list.latest_n(Channel::Beta, 1).expect("beta")[0]
                .date
                .to_string(),
            "2026-01-04"
        );
        assert!(matches!(
            list.latest_n(Channel::Stable, 1),
            Err(Error::NotEnoughManifests { available: 0, .. })
        ));
        assert!(list.latest_n(Channel::Nightly, 0).is_err());
        assert!(list.latest_n(Channel::Nightly, 4).is_err());
        assert!(list.entries().any(|entry| entry.name() == "1.101-beta"));
    }

    #[test]
    fn list_parser_refuses_unsafe_or_invalid_lines() {
        for line in [
            "https://static.rust-lang.org/dist/2026-01-01/channel-rust-stable.toml",
            "static.rust-lang.org/dist/2026-02-30/channel-rust-stable.toml",
            "static.rust-lang.org/dist/2026-01-01/channel-rust-../toml",
            "static.rust-lang.org/dist/2026-01-01/other.toml",
            "static.rust-lang.org/dist/2026-01-01/channel-rust-stable.toml/extra",
            "",
        ] {
            assert!(parse_manifests_txt(line).is_err(), "{line:?}");
        }
    }
}
