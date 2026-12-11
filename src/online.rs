//! The online directory: its configuration, store, fetch indexes and
//! channel release lists (DESIGN §11.3, "The phase 1a commands").

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use agm_core::store::{Hash, Store};
use agm_src_http::FetchIndex;
use serde::{Deserialize, Serialize};

/// The online directory when `--online` is not given.
pub(crate) const DEFAULT_ONLINE: &str = "./agm-online";

/// The configuration file in the online directory (DESIGN §10).
pub(crate) const CONFIG_FILE: &str = "agm.toml";

/// One `[repository.<id>]` the phase 1a commands can mirror.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HttpRepository {
    /// The repository id.
    pub id: String,
    /// The URLs to mirror, each `https://`.
    pub urls: Vec<String>,
}

/// One `[channel.<c>]` (protocol §5.6).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Channel {
    /// The operator's schedule, for example `weekly`; not checked here.
    pub cadence: String,
    /// How many previous releases a release applies to.
    pub overlap: u32,
    /// The seed schedule, for example `quarterly`; not checked here.
    pub seed: String,
}

/// `[history]` (DESIGN §10), enforced by `agm gc --online`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoryConfig {
    /// How long transitions and roots are kept.
    pub retention: Option<String>,
    /// How long structural blobs are kept.
    pub metadata_retention: Option<String>,
    /// Whether catch-up transitions are kept (protocol §4.0).
    pub keep_catchups: Option<bool>,
}

/// The configuration of the phase 1a commands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Config {
    /// The repositories, by id.
    pub repositories: BTreeMap<String, HttpRepository>,
    /// The channels, by name.
    pub channels: BTreeMap<String, Channel>,
    /// The history settings, if any.
    pub history: Option<HistoryConfig>,
}

/// The file as written: repositories are read by `kind` first, so that
/// another kind gets a clear message instead of an unknown-field error.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    #[serde(default)]
    repository: BTreeMap<String, toml::Table>,
    #[serde(default)]
    channel: BTreeMap<String, Channel>,
    history: Option<HistoryConfig>,
}

/// The fields of an `http` repository.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpFields {
    #[allow(
        dead_code,
        reason = "read to be refused when unknown, and checked by the caller"
    )]
    kind: String,
    urls: Vec<String>,
}

/// The phase that brings each source kind (DESIGN §11.3).
fn phase_of(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "cargo" => "phase 2a",
        "rustup" | "uv" | "github-release" => "phase 3",
        "pypi" => "phase 4",
        "apt" => "phase 2b",
        "git" => "phase 5",
        _ => return None,
    })
}

impl Config {
    /// Parse `agm.toml`.
    ///
    /// # Errors
    /// Returns the message for stderr when the text is not valid TOML, has
    /// an unknown field, names a kind this build cannot mirror yet, or has
    /// an invalid repository id, URL or channel.
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let file: ConfigFile = toml::from_str(text).map_err(|error| error.to_string())?;
        let mut repositories = BTreeMap::new();
        for (id, table) in file.repository {
            if !agm_core::root::is_repository_id(&id) {
                return Err(format!("repository id {id:?} is not a valid key"));
            }
            let kind = table
                .get("kind")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| format!("repository {id}: `kind` is missing"))?
                .to_string();
            if kind != "http" {
                return Err(match phase_of(&kind) {
                    Some(phase) => format!(
                        "repository {id}: kind {kind:?} is not supported yet; it comes in {phase}"
                    ),
                    None => format!("repository {id}: unknown kind {kind:?}"),
                });
            }
            let fields: HttpFields = toml::Value::Table(table)
                .try_into()
                .map_err(|error| format!("repository {id}: {error}"))?;
            for url in &fields.urls {
                check_url(url).map_err(|error| format!("repository {id}: {error}"))?;
            }
            repositories.insert(
                id.clone(),
                HttpRepository {
                    id,
                    urls: fields.urls,
                },
            );
        }
        for (name, channel) in &file.channel {
            if !agm_core::root::is_repository_id(name) {
                return Err(format!("channel name {name:?} is not a valid key"));
            }
            if channel.overlap == 0 {
                return Err(format!("channel {name}: `overlap` must be at least 1"));
            }
        }
        if let Some(history) = &file.history {
            for (name, value) in [
                ("retention", &history.retention),
                ("metadata_retention", &history.metadata_retention),
            ] {
                if let Some(text) = value {
                    parse_span(text).map_err(|error| format!("history.{name}: {error}"))?;
                }
            }
        }
        Ok(Self {
            repositories,
            channels: file.channel,
            history: file.history,
        })
    }

    /// `[history] retention`: how long snapshots stay in a history
    /// (default 180 days).
    pub(crate) fn retention(&self) -> jiff::Span {
        self.history_span(|history| history.retention.as_deref(), "180d")
    }

    /// `[history] metadata_retention`: how long the structural blobs of
    /// a snapshot that left its history stay (default 3 years).
    pub(crate) fn metadata_retention(&self) -> jiff::Span {
        self.history_span(|history| history.metadata_retention.as_deref(), "3y")
    }

    fn history_span(
        &self,
        field: impl Fn(&HistoryConfig) -> Option<&str>,
        default: &str,
    ) -> jiff::Span {
        // `parse` checked the value already.
        let text = self.history.as_ref().and_then(field).unwrap_or(default);
        parse_span(text).unwrap_or_default()
    }
}

/// A retention period such as `180d`, `26 weeks` or `3y`: a positive span
/// in jiff's friendly or ISO 8601 form.
///
/// # Errors
/// Returns a message when `text` is not a positive span.
pub(crate) fn parse_span(text: &str) -> Result<jiff::Span, String> {
    let span: jiff::Span = text
        .parse()
        .map_err(|error| format!("{text:?} is not a duration: {error}"))?;
    if span.is_positive() {
        Ok(span)
    } else {
        Err(format!("{text:?} is not a positive duration"))
    }
}

/// The instant `span` before `now`, counted in UTC calendar units.
///
/// # Errors
/// Returns a message when the result is out of range.
pub(crate) fn before(now: jiff::Timestamp, span: jiff::Span) -> Result<jiff::Timestamp, String> {
    let utc = jiff::tz::TimeZone::UTC;
    utc.to_datetime(now)
        .checked_sub(span)
        .and_then(|civil| utc.to_timestamp(civil))
        .map_err(|error| format!("{span} before {now}: {error}"))
}

/// Check that `url` can be mirrored and served: `https://`, a host, a
/// path, and no query or fragment (protocol §3.2).
fn check_url(url: &str) -> Result<(), String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| format!("{url}: only https:// URLs can be served offline"))?;
    if rest.contains(['?', '#']) {
        return Err(format!("{url}: a query or fragment cannot be served"));
    }
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if host.is_empty() || host.contains(['@', ':']) {
        return Err(format!("{url}: the host must be a plain name"));
    }
    if path.is_empty() {
        return Err(format!("{url}: name a file, not a bare host"));
    }
    Ok(())
}

/// The served path of `url`: `host/path` (DESIGN §11.3).
///
/// The URL was checked by [`Config::parse`].
pub(crate) fn served_path(url: &str) -> String {
    url.trim_start_matches("https://").to_string()
}

/// The online directory, opened.
pub(crate) struct Online {
    /// The directory.
    pub dir: PathBuf,
    /// Its configuration.
    pub config: Config,
    /// Its blob store.
    pub store: Store,
}

impl Online {
    /// Open the online directory `dir`, reading its configuration and
    /// creating the store and subdirectories when absent.
    ///
    /// # Errors
    /// Returns the message for stderr when the configuration cannot be read
    /// or parsed, or the store cannot be opened.
    pub(crate) fn open(dir: &Path) -> Result<Self, String> {
        let path = dir.join(CONFIG_FILE);
        let text = fs::read_to_string(&path)
            .map_err(|error| format!("reading {}: {error}", path.display()))?;
        let config =
            Config::parse(&text).map_err(|error| format!("{}: {error}", path.display()))?;
        for sub in ["fetch-index", "releases", "tmp"] {
            fs::create_dir_all(dir.join(sub))
                .map_err(|error| format!("creating {}: {error}", dir.join(sub).display()))?;
        }
        let store = Store::open(&dir.join("store")).map_err(|error| error.to_string())?;
        Ok(Self {
            dir: dir.to_path_buf(),
            config,
            store,
        })
    }

    /// The directory for downloads in progress.
    pub(crate) fn tmp(&self) -> PathBuf {
        self.dir.join("tmp")
    }

    /// The fetch index of `repository`, empty when there is none yet.
    ///
    /// # Errors
    /// Returns the message for stderr when the file cannot be read or parsed.
    pub(crate) fn fetch_index(&self, repository: &str) -> Result<FetchIndex, String> {
        let path = self.fetch_index_path(repository);
        match fs::read_to_string(&path) {
            Ok(text) => FetchIndex::from_cjson(&text)
                .map_err(|error| format!("{}: {error}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(FetchIndex::new()),
            Err(error) => Err(format!("reading {}: {error}", path.display())),
        }
    }

    /// Replace the fetch index of `repository`.
    ///
    /// # Errors
    /// Returns the message for stderr when the file cannot be written.
    pub(crate) fn save_fetch_index(
        &self,
        repository: &str,
        index: &FetchIndex,
    ) -> Result<(), String> {
        let path = self.fetch_index_path(repository);
        crate::write_atomic(&path, index.to_cjson().as_bytes())
            .map_err(|error| format!("writing {}: {error}", path.display()))
    }

    fn fetch_index_path(&self, repository: &str) -> PathBuf {
        self.dir
            .join("fetch-index")
            .join(format!("{repository}.json"))
    }

    /// The release list of `channel`, empty when there is none yet.
    ///
    /// # Errors
    /// Returns the message for stderr when the file cannot be read or parsed.
    pub(crate) fn releases(&self, channel: &str) -> Result<ReleaseList, String> {
        let path = self.releases_path(channel);
        match fs::read_to_string(&path) {
            Ok(text) => {
                let list: ReleaseList = serde_json::from_str(&text)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                if list.agm != RELEASES_FORMAT || list.channel != channel {
                    return Err(format!(
                        "{}: not the release list of {channel}",
                        path.display()
                    ));
                }
                Ok(list)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(ReleaseList {
                agm: RELEASES_FORMAT.to_string(),
                channel: channel.to_string(),
                releases: Vec::new(),
            }),
            Err(error) => Err(format!("reading {}: {error}", path.display())),
        }
    }

    /// Replace the release list of its channel.
    ///
    /// # Errors
    /// Returns the message for stderr when the file cannot be written.
    pub(crate) fn save_releases(&self, list: &ReleaseList) -> Result<(), String> {
        let path = self.releases_path(&list.channel);
        let mut text = serde_json::to_string_pretty(list).map_err(|error| error.to_string())?;
        text.push('\n');
        crate::write_atomic(&path, text.as_bytes())
            .map_err(|error| format!("writing {}: {error}", path.display()))
    }

    /// The snapshots that left their history, whose structural blobs stay
    /// for `metadata_retention` (DESIGN §3.5).
    ///
    /// # Errors
    /// Returns the message for stderr when the file cannot be read or parsed.
    pub(crate) fn retired(&self) -> Result<Retired, String> {
        let path = self.dir.join(RETIRED_FILE);
        match fs::read_to_string(&path) {
            Ok(text) => {
                let retired: Retired = serde_json::from_str(&text)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                if retired.agm != RETIRED_FORMAT {
                    return Err(format!(
                        "{}: not a list of retired snapshots",
                        path.display()
                    ));
                }
                Ok(retired)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Retired {
                agm: RETIRED_FORMAT.to_string(),
                snapshots: Vec::new(),
            }),
            Err(error) => Err(format!("reading {}: {error}", path.display())),
        }
    }

    /// Replace the list of retired snapshots.
    ///
    /// # Errors
    /// Returns the message for stderr when the file cannot be written.
    pub(crate) fn save_retired(&self, retired: &Retired) -> Result<(), String> {
        let path = self.dir.join(RETIRED_FILE);
        let mut text = serde_json::to_string_pretty(retired).map_err(|error| error.to_string())?;
        text.push('\n');
        crate::write_atomic(&path, text.as_bytes())
            .map_err(|error| format!("writing {}: {error}", path.display()))
    }

    fn releases_path(&self, channel: &str) -> PathBuf {
        self.dir.join("releases").join(format!("{channel}.json"))
    }
}

/// The file of retired snapshots in the online directory.
const RETIRED_FILE: &str = "retired.json";

/// The format tag of [`Retired`].
pub(crate) const RETIRED_FORMAT: &str = "retired/1";

/// The snapshots that left their history (DESIGN §3.5), oldest first.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Retired {
    /// Always [`RETIRED_FORMAT`].
    pub agm: String,
    /// The retired snapshots.
    pub snapshots: Vec<RetiredSnapshot>,
}

/// One snapshot that left its history.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct RetiredSnapshot {
    /// Its repository.
    pub repository: String,
    /// Its sequence number.
    pub seq: u64,
    /// Its root id, as hex.
    #[serde(with = "hash_hex")]
    pub root: Hash,
    /// Its creation time, RFC 3339 UTC.
    pub created: String,
}

/// The format tag of a release list.
pub(crate) const RELEASES_FORMAT: &str = "releases/1";

/// A channel's releases, oldest first (protocol §5.6, "Online memory").
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleaseList {
    /// Always [`RELEASES_FORMAT`].
    pub agm: String,
    /// The channel name.
    pub channel: String,
    /// The releases, `n` = 1, 2, ….
    pub releases: Vec<Release>,
}

/// One release `R_n`: the snapshot of every repository at that point.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Release {
    /// The release number.
    pub n: u64,
    /// The reference time of the export, RFC 3339 UTC.
    pub created: String,
    /// The bundle id of the volume that carried it.
    pub bundle: String,
    /// The snapshot of each repository, by id.
    pub snapshots: BTreeMap<String, ReleaseSnapshot>,
}

/// A repository's snapshot in a release.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleaseSnapshot {
    /// The snapshot's sequence number.
    pub seq: u64,
    /// Its root id, as hex.
    #[serde(with = "hash_hex")]
    pub root: Hash,
}

/// A [`Hash`] as 64 lowercase hex characters.
mod hash_hex {
    use agm_core::store::Hash;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(hash: &Hash, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&hash.to_hex())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Hash, D::Error> {
        let text = String::deserialize(deserializer)?;
        Hash::from_hex(&text).map_err(serde::de::Error::custom)
    }
}

/// A byte count such as `700MiB`, `4.7GB` or `1048576`: decimal units
/// (`kB`, `MB`, `GB`, `TB`) count in powers of 1000, binary ones (`KiB`,
/// `MiB`, `GiB`, `TiB`) in powers of 1024. Media capacities are sold in
/// decimal units, so `4.7GB` is a DVD.
///
/// # Errors
/// Returns a message when the text is not a positive size.
pub(crate) fn parse_size(text: &str) -> Result<u64, String> {
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let unit_bytes: u64 = match unit.trim() {
        "" | "B" => 1,
        "kB" | "KB" => 1000,
        "MB" => 1000_u64.pow(2),
        "GB" => 1000_u64.pow(3),
        "TB" => 1000_u64.pow(4),
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        "TiB" => 1 << 40,
        other => return Err(format!("unknown size unit {other:?}")),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    let parse = |digits: &str| -> Result<u64, String> {
        if digits.is_empty() {
            Ok(0)
        } else {
            digits
                .parse::<u64>()
                .map_err(|_| format!("{text:?} is not a size"))
        }
    };
    let mut bytes = parse(whole)?
        .checked_mul(unit_bytes)
        .ok_or_else(|| format!("{text:?} is too large"))?;
    if !fraction.is_empty() {
        let scale = 10_u64
            .checked_pow(u32::try_from(fraction.len()).unwrap_or(u32::MAX))
            .ok_or_else(|| format!("{text:?} has too many decimals"))?;
        let part = u128::from(parse(fraction)?) * u128::from(unit_bytes) / u128::from(scale);
        bytes = bytes.saturating_add(u64::try_from(part).unwrap_or(u64::MAX));
    }
    if number.is_empty() || bytes == 0 {
        return Err(format!("{text:?} is not a positive size"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {

    #[test]
    fn sizes_parse_in_decimal_and_binary_units() {
        assert_eq!(parse_size("1048576"), Ok(1_048_576));
        assert_eq!(parse_size("700MiB"), Ok(700 << 20));
        assert_eq!(parse_size("4.7GB"), Ok(4_700_000_000));
        assert_eq!(parse_size("25 GB"), Ok(25_000_000_000));
        assert_eq!(parse_size("1.5KiB"), Ok(1536));
        for bad in ["", "0", "GB", "1XB", "1.2.3GB", "99999999999TB"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
    }
    use super::*;

    const CONFIG: &str = r#"
[repository.misc]
kind = "http"
urls = ["https://example.org/some/file.tar.gz", "https://example.org/docs/"]

[channel.weekly]
cadence = "weekly"
overlap = 2
seed    = "quarterly"

[history]
retention = "180d"
"#;

    #[test]
    fn an_http_configuration_parses() {
        let config = Config::parse(CONFIG).expect("parse");
        assert_eq!(
            config.repositories["misc"].urls,
            vec![
                "https://example.org/some/file.tar.gz".to_string(),
                "https://example.org/docs/".to_string()
            ]
        );
        assert_eq!(config.channels["weekly"].overlap, 2);
        assert_eq!(config.retention().get_days(), 180);
        assert_eq!(config.metadata_retention().get_years(), 3);
        let now: jiff::Timestamp = "2026-03-01T00:00:00Z".parse().unwrap();
        assert_eq!(
            before(now, config.metadata_retention()).unwrap(),
            "2023-03-01T00:00:00Z".parse::<jiff::Timestamp>().unwrap()
        );
        for bad in ["0d", "-3d", "soon"] {
            let text = format!("[history]\nretention = \"{bad}\"\n");
            let error = Config::parse(&text).expect_err(bad);
            assert!(error.contains("history.retention"), "{error}");
        }
        assert_eq!(
            served_path("https://example.org/docs/"),
            "example.org/docs/"
        );
    }

    #[test]
    fn other_kinds_name_their_phase() {
        let error = Config::parse("[repository.c]\nkind = \"cargo\"\nbudget = \"1GiB\"\n")
            .expect_err("cargo is not here yet");
        assert!(error.contains("phase 2"), "{error}");
        let error = Config::parse("[repository.c]\nkind = \"ftp\"\n").expect_err("unknown kind");
        assert!(error.contains("unknown kind"), "{error}");
    }

    #[test]
    fn strict_parsing_refuses_unknown_fields_and_bad_urls() {
        for (text, needle) in [
            (
                "[repository.m]\nkind = \"http\"\nurls = []\nextra = 1\n",
                "extra",
            ),
            (
                "[repository.m]\nkind = \"http\"\nurls = [\"http://a.test/x\"]\n",
                "https",
            ),
            (
                "[repository.m]\nkind = \"http\"\nurls = [\"https://a.test/x?y=1\"]\n",
                "query",
            ),
            (
                "[repository.m]\nkind = \"http\"\nurls = [\"https://a.test\"]\n",
                "bare host",
            ),
            (
                "[channel.w]\ncadence = \"weekly\"\noverlap = 0\nseed = \"x\"\n",
                "overlap",
            ),
            ("[mirror]\nx = 1\n", "mirror"),
        ] {
            let error = Config::parse(text).expect_err(text);
            assert!(error.contains(needle), "{text}: {error}");
        }
    }

    #[test]
    fn a_release_list_roundtrips() {
        let list = ReleaseList {
            agm: RELEASES_FORMAT.to_string(),
            channel: "weekly".to_string(),
            releases: vec![Release {
                n: 1,
                created: "2026-12-08T19:47:50Z".to_string(),
                bundle: "20261208T1947Z-3f2a9c1e".to_string(),
                snapshots: BTreeMap::from([(
                    "misc".to_string(),
                    ReleaseSnapshot {
                        seq: 1,
                        root: Hash::of(b"root"),
                    },
                )]),
            }],
        };
        let text = serde_json::to_string(&list).unwrap();
        assert_eq!(serde_json::from_str::<ReleaseList>(&text).unwrap(), list);
        assert!(serde_json::from_str::<ReleaseList>(&text.replace("\"n\"", "\"m\"")).is_err());
    }
}
