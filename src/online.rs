//! The online directory: its configuration, store, fetch indexes and
//! channel release lists (DESIGN §11.3, "The phase 1a commands").

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use agm_core::store::{Hash, Store};
use agm_plan::{Cargo, Dep};
use agm_src_http::FetchIndex;
use serde::{Deserialize, Serialize};

use crate::upstream::{AptUpstream, CargoUpstream, Upstream};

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

/// One `[repository.<id>]` of kind `cargo` (DESIGN §7.3, §10; phase 2a).
///
/// Phase 2a mirrors an explicit selection: `pins` are forced in with their
/// closure, `hold` allows exactly one version of a crate, `lockfiles` name
/// the operator's `Cargo.lock` files, `drop` removes crates at once, and
/// `dev_deps` decides whether development dependencies are followed.
/// Popularity, budgets, version policies and stickiness are phase 2c and
/// are refused by name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CargoRepository {
    /// The repository id.
    pub id: String,
    /// The upstream it is a view of: its own id when it has no `from`
    /// (decision 38). The fetch index and the name list are the upstream's.
    pub upstream: String,
    /// The crates forced in with their closure, as `name@requirement`.
    pub pins: Vec<Dep<Cargo>>,
    /// The crates of which only a version matching the requirement is allowed:
    /// the planner takes the newest such version.
    pub hold: Vec<Dep<Cargo>>,
    /// The operator's `Cargo.lock` files, as globs below the online
    /// directory.
    pub lockfiles: Vec<String>,
    /// Whether development dependencies are followed.
    pub dev_deps: bool,
    /// The crates removed at once, overriding everything else.
    pub drop: Vec<String>,
    /// The base URL of the `.crate` downloads.
    pub base_url: String,
    /// How often the crates.io database dump is read for the name list, as
    /// the operator wrote it (A7, default `7d`).
    ///
    /// The text is kept rather than a span because a span is not
    /// comparable for equality; the parser has validated it already.
    pub names_refresh: jiff::SpanFieldwise,
}

/// One `[repository.<id>]` of kind `apt`, resolved against its upstream
/// (DESIGN §7.3, §10; `docs/refs/apt.md` §4; decision 38).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AptRepository {
    /// The repository id.
    pub id: String,
    /// The upstream it is a view of: its own id when it has no `from`.
    pub upstream: String,
    /// `full`, `subset` or `newest`.
    pub mode: AptMode,
    /// The dist sets, one per release, each with its archives, suites and
    /// what they carry.
    pub dist_sets: Vec<crate::upstream::DistSet>,
    /// The keyring that signs every suite: a path below the online
    /// directory, or absolute.
    pub keyring: PathBuf,
    /// The packages a subset carries with their closure (B5).
    pub pins: Vec<String>,
    /// Whether a subset also carries what building its source packages
    /// needs (B29): `build_deps = true`, with `sources`.
    pub build_deps: bool,
}

/// How much of a suite an apt repository carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AptMode {
    /// Every package the configured indexes list.
    Full,
    /// The closure of `pins` (B5).
    Subset,
    /// The newest N versions of each package, by name, in each index
    /// (B16, `docs/refs/apt.md` §6): for vendors that keep every version.
    Newest(u32),
}

/// One archive of an apt dist set: a base URL and the suites below it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AptArchive {
    /// The base URL, `https://`, without a trailing `/`: the parent of
    /// `dists/` and `pool/`.
    pub url: String,
    /// The suites, as `dists/<suite>/` names them.
    pub suites: Vec<String>,
    /// The other base URLs this archive is served under (`docs/refs/apt.md` §4.7).
    pub also: Vec<String>,
}

/// A repository this build can configure, by its source kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Repository {
    /// An `http` repository: explicit URLs.
    Http(HttpRepository),
    /// A `cargo` repository: crates.io, from explicit lists.
    Cargo(CargoRepository),
    /// An `apt` repository: a Debian or Ubuntu dist set, or a vendor's.
    Apt(AptRepository),
}

impl Repository {
    /// The repository id.
    pub(crate) fn id(&self) -> &str {
        match self {
            Self::Http(repository) => &repository.id,
            Self::Cargo(repository) => &repository.id,
            Self::Apt(repository) => &repository.id,
        }
    }

    /// Whether the repository is a subset of its upstream, whose data
    /// phase comes before the full ones' (B23): an apt subset, and every
    /// cargo repository until phase 2c brings a full one.
    pub(crate) fn is_subset(&self) -> bool {
        match self {
            Self::Http(_) => false,
            Self::Cargo(_) => true,
            Self::Apt(repository) => repository.mode == AptMode::Subset,
        }
    }

    /// The upstream an apt or cargo repository is a view of.
    pub(crate) fn upstream(&self) -> Option<&str> {
        match self {
            Self::Http(_) => None,
            Self::Cargo(repository) => Some(&repository.upstream),
            Self::Apt(repository) => Some(&repository.upstream),
        }
    }

    /// The `http` repository, when this is one.
    pub(crate) fn http(&self) -> Option<&HttpRepository> {
        match self {
            Self::Http(repository) => Some(repository),
            Self::Cargo(_) | Self::Apt(_) => None,
        }
    }

    /// The `apt` repository, when this is one.
    pub(crate) fn apt(&self) -> Option<&AptRepository> {
        match self {
            Self::Apt(repository) => Some(repository),
            Self::Http(_) | Self::Cargo(_) => None,
        }
    }

    /// The `cargo` repository, when this is one.
    ///
    /// A2 only parses the selection; A4's closure and A5's sync read it.
    #[allow(dead_code, reason = "read by the closure and the sync of phase 2a")]
    pub(crate) fn cargo(&self) -> Option<&CargoRepository> {
        match self {
            Self::Cargo(repository) => Some(repository),
            Self::Http(_) | Self::Apt(_) => None,
        }
    }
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

/// `[history]` as written (DESIGN §10).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryFields {
    retention: Option<String>,
    metadata_retention: Option<String>,
    keep_catchups: Option<bool>,
}

/// `[history]` (DESIGN §10), enforced by `agm gc --online`, its defaults
/// applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HistoryConfig {
    /// How long transitions and roots are kept (default 180 days).
    pub retention: jiff::SpanFieldwise,
    /// How long structural blobs are kept (default 3 years).
    pub metadata_retention: jiff::SpanFieldwise,
    /// Whether catch-up transitions are kept (protocol §4.0).
    pub keep_catchups: Option<bool>,
}

impl HistoryConfig {
    /// The settings of `fields`, each checked, the defaults where absent.
    fn parse(fields: Option<HistoryFields>) -> Result<Self, String> {
        let fields = fields.unwrap_or(HistoryFields {
            retention: None,
            metadata_retention: None,
            keep_catchups: None,
        });
        let span = |name: &str, text: Option<String>, default: &str| {
            parse_span(text.as_deref().unwrap_or(default))
                .map(jiff::Span::fieldwise)
                .map_err(|error| format!("history.{name}: {error}"))
        };
        Ok(Self {
            retention: span("retention", fields.retention, "180d")?,
            metadata_retention: span("metadata_retention", fields.metadata_retention, "3y")?,
            keep_catchups: fields.keep_catchups,
        })
    }
}

/// The configuration of the phase 1a commands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Config {
    /// The upstreams, by id: the `[upstream.<id>]` tables, and each apt or
    /// cargo repository without `from` under its own id (decision 38).
    pub upstreams: BTreeMap<String, Upstream>,
    /// The repositories, by id: the views sites receive.
    pub repositories: BTreeMap<String, Repository>,
    /// The repository ids in the order `agm.toml` declares them: the data
    /// phase of a sync follows it (B23, DESIGN §3.5).
    pub order: Vec<String>,
    /// At most this many requests at once per host in a sync's metadata
    /// phase (`[sync] fetch_concurrency`, B25).
    pub fetch_concurrency: usize,
    /// The channels, by name.
    pub channels: BTreeMap<String, Channel>,
    /// The history settings.
    pub history: HistoryConfig,
}

/// The file as written: repositories are read by `kind` first, so that
/// another kind gets a clear message instead of an unknown-field error.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    #[serde(default)]
    upstream: BTreeMap<String, toml::Table>,
    #[serde(default)]
    repository: BTreeMap<String, toml::Spanned<toml::Table>>,
    #[serde(default)]
    channel: BTreeMap<String, Channel>,
    history: Option<HistoryFields>,
    sync: Option<SyncFields>,
}

/// `[sync]`: how `agm sync` fetches (B25).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncFields {
    /// At most this many requests at once per host, 1 to
    /// [`MAX_FETCH_CONCURRENCY`].
    fetch_concurrency: Option<usize>,
}

/// The default of `[sync] fetch_concurrency` (B25, DESIGN §3.5).
pub(crate) const FETCH_CONCURRENCY: usize = 8;

/// The largest `[sync] fetch_concurrency`.
const MAX_FETCH_CONCURRENCY: usize = 64;

/// The repository ids in the order the file declares them.
fn file_order(repositories: &BTreeMap<String, toml::Spanned<toml::Table>>) -> Vec<String> {
    let mut order: Vec<(usize, &String)> = repositories
        .iter()
        .map(|(id, table)| (table.span().start, id))
        .collect();
    order.sort();
    order.into_iter().map(|(_, id)| id.clone()).collect()
}

/// `[sync] fetch_concurrency`, or its default; within its bounds.
fn fetch_concurrency(sync: Option<&SyncFields>) -> Result<usize, String> {
    let value = sync
        .and_then(|sync| sync.fetch_concurrency)
        .unwrap_or(FETCH_CONCURRENCY);
    if (1..=MAX_FETCH_CONCURRENCY).contains(&value) {
        Ok(value)
    } else {
        Err(format!(
            "sync.fetch_concurrency must be 1 to {MAX_FETCH_CONCURRENCY}, not {value}"
        ))
    }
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

/// The fields of a `cargo` repository (phase 2a; DESIGN §7.3, §10).
///
/// The phase 2c fields are checked for before this is read, so the operator
/// gets the phase in the message rather than an unknown-field error.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CargoFields {
    #[allow(
        dead_code,
        reason = "read to be refused when unknown, and checked by the caller"
    )]
    kind: String,
    #[serde(default)]
    pins: Vec<String>,
    #[serde(default)]
    hold: Vec<String>,
    #[serde(default)]
    lockfiles: Vec<String>,
    #[serde(default)]
    dev_deps: Option<bool>,
    #[serde(default)]
    drop: Vec<String>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    names_refresh: Option<String>,
}

/// The fields of a cargo view: a repository with `from` (decision 38).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CargoViewFields {
    #[allow(dead_code, reason = "read by the caller from the table")]
    from: Option<String>,
    #[allow(
        dead_code,
        reason = "read to be refused when unknown, and checked by the caller"
    )]
    kind: Option<String>,
    #[serde(default)]
    pins: Vec<String>,
    #[serde(default)]
    hold: Vec<String>,
    #[serde(default)]
    lockfiles: Vec<String>,
    #[serde(default)]
    dev_deps: Option<bool>,
    #[serde(default)]
    drop: Vec<String>,
}

/// The fields of a cargo `[upstream.<id>]` (decision 38).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CargoUpstreamFields {
    #[allow(
        dead_code,
        reason = "read to be refused when unknown, and checked by the caller"
    )]
    kind: String,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    names_refresh: Option<String>,
}

/// The `pins` of an apt repository: package names, each named once.
fn apt_pins(id: &str, pins: &[String]) -> Result<(), String> {
    let mut named = std::collections::BTreeSet::new();
    for pin in pins {
        // Debian Policy §5.6.7: lowercase letters, digits, `+`, `-` and
        // `.`, at least two, starting with a letter or digit.
        let valid = pin.len() >= 2
            && pin.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && pin.bytes().all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'+' | b'-' | b'.')
            });
        if !valid {
            return Err(format!(
                "repository {id}: pin {pin:?} is not a package name"
            ));
        }
        if !named.insert(pin) {
            return Err(format!("repository {id}: pin {pin:?} is named twice"));
        }
    }
    Ok(())
}

/// The mode of an apt view: `full` (the default), `subset`, or `newest`
/// with `versions`, which no other mode takes.
fn apt_mode(id: &str, mode: Option<&str>, versions: Option<u32>) -> Result<AptMode, String> {
    let mode = match mode.unwrap_or("full") {
        "full" => AptMode::Full,
        "subset" => AptMode::Subset,
        "newest" => match versions {
            Some(0) => return Err(format!("repository {id}: `versions` is at least 1")),
            Some(versions) => return Ok(AptMode::Newest(versions)),
            None => {
                return Err(format!(
                    "repository {id}: mode \"newest\" needs `versions`, how many of each package"
                ));
            }
        },
        other => {
            return Err(format!(
                "repository {id}: mode {other:?} is not \"full\", \"subset\" or \"newest\""
            ));
        }
    };
    match versions {
        Some(_) => Err(format!(
            "repository {id}: `versions` goes with mode \"newest\""
        )),
        None => Ok(mode),
    }
}

/// The `versions` of an apt repository, taken out of `table`: a positive
/// integer, for mode `newest` (B16). Cargo's `versions`, a policy, is a
/// phase 2c field.
fn apt_versions(id: &str, table: &mut toml::Table) -> Result<Option<u32>, String> {
    match table.remove("versions") {
        None => Ok(None),
        Some(toml::Value::Integer(versions)) => u32::try_from(versions)
            .map(Some)
            .map_err(|_| format!("repository {id}: `versions` is a count, 1 or more")),
        Some(_) => Err(format!(
            "repository {id}: `versions` is a count, for mode \"newest\""
        )),
    }
}

/// Refuse the phase 2c selection fields by name.
fn refuse_phase_2c(id: &str, table: &toml::Table, what: &str) -> Result<(), String> {
    match PHASE_2C_FIELDS
        .iter()
        .find(|field| table.contains_key(**field))
    {
        Some(field) => Err(format!(
            "repository {id}: `{field}` comes in phase 2c; {what}"
        )),
        None => Ok(()),
    }
}

/// The phase 2c message for an apt repository.
const APT_2C: &str = "phase 2b mirrors suites in full or from pins";

/// An apt view of `upstream`: its mode, pins and dist sets.
fn apt_view(
    id: &str,
    upstream: &AptUpstream,
    (mode, versions): (Option<&str>, Option<u32>),
    (pins, build_deps): (Vec<String>, bool),
    releases: Option<&[String]>,
    narrowing: &crate::upstream::Narrowing,
) -> Result<AptRepository, String> {
    let mode = apt_mode(id, mode, versions)?;
    if mode != AptMode::Subset && !pins.is_empty() {
        return Err(format!(
            "repository {id}: `pins` select a subset; mode \"{}\" carries every package",
            if mode == AptMode::Full {
                "full"
            } else {
                "newest"
            }
        ));
    }
    apt_pins(id, &pins)?;
    let dist_sets = upstream.dist_sets(&format!("repository {id}"), releases, narrowing)?;
    if build_deps && mode != AptMode::Subset {
        return Err(format!(
            "repository {id}: `build_deps` goes with mode \"subset\": a full view carries every package"
        ));
    }
    if build_deps && !dist_sets.iter().all(|set| set.indexes.sources) {
        return Err(format!(
            "repository {id}: `build_deps` reads the source packages: add \"sources\" to `indexes`"
        ));
    }
    Ok(AptRepository {
        id: id.to_string(),
        upstream: upstream.id.clone(),
        mode,
        dist_sets,
        keyring: upstream.keyring.clone(),
        pins,
        build_deps,
    })
}

/// An `apt` repository without `from`: its own upstream, and a view of
/// all of it.
fn apt_own(id: &str, mut table: toml::Table) -> Result<(AptUpstream, AptRepository), String> {
    let versions = apt_versions(id, &mut table)?;
    refuse_phase_2c(id, &table, APT_2C)?;
    let mode = match table.remove("mode") {
        None => None,
        Some(toml::Value::String(mode)) => Some(mode),
        Some(_) => return Err(format!("repository {id}: `mode` is a string")),
    };
    let pins: Vec<String> = match table.remove("pins") {
        None => Vec::new(),
        Some(value) => value
            .try_into()
            .map_err(|error| format!("repository {id}: pins: {error}"))?,
    };
    let build_deps = match table.remove("build_deps") {
        None => false,
        Some(toml::Value::Boolean(build_deps)) => build_deps,
        Some(_) => return Err(format!("repository {id}: `build_deps` is true or false")),
    };
    let who = format!("repository {id}");
    let fields: crate::upstream::AptUpstreamFields = toml::Value::Table(table)
        .try_into()
        .map_err(|error| format!("{who}: {error}"))?;
    let upstream = crate::upstream::apt_upstream(&who, id, fields)?;
    let view = apt_view(
        id,
        &upstream,
        (mode.as_deref(), versions),
        (pins, build_deps),
        None,
        &crate::upstream::Narrowing::default(),
    )?;
    Ok((upstream, view))
}

/// An `apt` repository with `from`: a view of `upstream`.
fn apt_from(
    id: &str,
    upstream: &AptUpstream,
    mut table: toml::Table,
) -> Result<AptRepository, String> {
    let versions = apt_versions(id, &mut table)?;
    refuse_phase_2c(id, &table, APT_2C)?;
    let who = format!("repository {id}");
    let fields: crate::upstream::AptViewFields = toml::Value::Table(table)
        .try_into()
        .map_err(|error| format!("{who}: {error}"))?;
    let (releases, narrowing) = fields.narrowing(&who, upstream)?;
    apt_view(
        id,
        upstream,
        (fields.mode.as_deref(), versions),
        (fields.pins, fields.build_deps),
        releases.as_deref(),
        &narrowing,
    )
}

/// An archive's base URL: `https://host[/path]`, without a trailing `/`.
pub(crate) fn archive_url(url: &str) -> Result<String, String> {
    let trimmed = url.trim_end_matches('/');
    let path = agm_core::url::served_path(trimmed).map_err(|error| {
        if error.reason == agm_core::url::Reason::NotHttps {
            format!("{url}: an archive is fetched over https:// (clients may still use http://)")
        } else {
            format!("{url}: not a plain https:// base URL: {error}")
        }
    })?;
    // A base URL's segments are directories: none of them empty.
    if path.contains("//") {
        return Err(format!("{url}: not a plain https:// base URL"));
    }
    Ok(trimmed.to_string())
}

/// Whether `word` is a suite, component or architecture name: letters,
/// digits, `-`, `.`, `_`, `+`, and `/` inside when `slash` allows it.
pub(crate) fn is_path_word(word: &str, slash: bool) -> bool {
    !word.is_empty()
        && !word.starts_with(['/', '.'])
        && !word.ends_with('/')
        && !word.contains("..")
        && !word.contains("//")
        && word.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || b"-._+".contains(&byte) || (slash && byte == b'/')
        })
}

/// The selection fields phase 2c brings, refused by name (DESIGN §11.3).
///
/// `exclude` is one of them: it filters the roots, and phase 2a mirrors
/// explicit lists, which have no roots to filter.
const PHASE_2C_FIELDS: [&str; 5] = ["roots", "budget", "versions", "stick", "exclude"];

/// A `cargo` repository without `from` (phase 2a; DESIGN §7.3, §10): its
/// own upstream, and a view of it.
///
/// The phase 2c selection fields are refused by name first, so the message
/// names the phase rather than reporting an unknown field.
fn cargo_own(id: &str, table: toml::Table) -> Result<(CargoUpstream, CargoRepository), String> {
    refuse_phase_2c(id, &table, CARGO_2C)?;
    let fields: CargoFields = toml::Value::Table(table)
        .try_into()
        .map_err(|error| format!("repository {id}: {error}"))?;
    let upstream = cargo_upstream(
        &format!("repository {id}"),
        id,
        fields.base_url,
        fields.names_refresh.as_deref(),
    )?;
    let view = cargo_view(
        id,
        &upstream,
        &CargoViewFields {
            from: None,
            kind: None,
            pins: fields.pins,
            hold: fields.hold,
            lockfiles: fields.lockfiles,
            dev_deps: fields.dev_deps,
            drop: fields.drop,
        },
    )?;
    Ok((upstream, view))
}

/// The phase 2c message for a cargo repository.
const CARGO_2C: &str =
    "phase 2a mirrors explicit lists only (pins, hold, lockfiles, dev_deps, drop)";

/// A `cargo` repository with `from`: a view of `upstream`.
fn cargo_from(
    id: &str,
    upstream: &CargoUpstream,
    table: toml::Table,
) -> Result<CargoRepository, String> {
    refuse_phase_2c(id, &table, CARGO_2C)?;
    let fields: CargoViewFields = toml::Value::Table(table)
        .try_into()
        .map_err(|error| format!("repository {id}: {error}"))?;
    cargo_view(id, upstream, &fields)
}

/// A cargo upstream from its fields; `who` prefixes the messages.
fn cargo_upstream(
    who: &str,
    id: &str,
    base_url: Option<String>,
    names_refresh: Option<&str>,
) -> Result<CargoUpstream, String> {
    let base_url = match base_url {
        Some(url) => {
            agm_src_cargo::base_url_host(&url)
                .map_err(|error| format!("{who}: base_url: {error}"))?;
            url
        }
        None => agm_src_cargo::DEFAULT_BASE_URL.to_string(),
    };
    let names_refresh = parse_span(names_refresh.unwrap_or("7d"))
        .map_err(|error| format!("{who}: names_refresh: {error}"))?
        .fieldwise();
    Ok(CargoUpstream {
        id: id.to_string(),
        base_url,
        names_refresh,
    })
}

/// A cargo view of `upstream`: its explicit selection (phase 2a).
fn cargo_view(
    id: &str,
    upstream: &CargoUpstream,
    fields: &CargoViewFields,
) -> Result<CargoRepository, String> {
    let pins = selection(id, "pins", &fields.pins)?;
    let hold = selection(id, "hold", &fields.hold)?;
    for pin in &pins {
        if hold.iter().any(|held| held.name == pin.name) {
            return Err(format!(
                "repository {id}: {:?} is pinned and held; a pin forces one version in, a hold \
                 allows exactly one, so it cannot be both",
                pin.name
            ));
        }
    }
    let lockfiles = fields
        .lockfiles
        .iter()
        .map(|glob| lockfile_glob(id, glob))
        .collect::<Result<Vec<_>, _>>()?;
    let dropped = dropped_names(id, &fields.drop)?;
    Ok(CargoRepository {
        id: id.to_string(),
        upstream: upstream.id.clone(),
        pins,
        hold,
        lockfiles,
        dev_deps: fields.dev_deps.unwrap_or(false),
        drop: dropped,
        base_url: upstream.base_url.clone(),
        names_refresh: upstream.names_refresh,
    })
}

/// The `pins` or `hold` of a cargo repository: `name@requirement` entries,
/// with Cargo's requirement syntax.
fn selection(id: &str, which: &str, entries: &[String]) -> Result<Vec<Dep<Cargo>>, String> {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut selection = Vec::with_capacity(entries.len());
    for text in entries {
        let Some((name, req)) = text.split_once('@') else {
            return Err(format!(
                "repository {id}: {which} entry {text:?} is not `name@requirement`"
            ));
        };
        if !agm_src_cargo::is_valid_crate_name(name) {
            return Err(format!(
                "repository {id}: {which} entry {text:?}: {name:?} is not a crate name"
            ));
        }
        if req.trim().is_empty() {
            return Err(format!(
                "repository {id}: {which} entry {text:?} names no requirement"
            ));
        }
        if !seen.insert(name) {
            return Err(format!("repository {id}: {which} names {name:?} twice"));
        }
        let dep = Dep::<Cargo>::parse(name, req).ok_or_else(|| {
            format!(
                "repository {id}: {which} entry {text:?}: {req:?} is not a Cargo version requirement"
            )
        })?;
        selection.push(dep);
    }
    Ok(selection)
}

/// A `lockfiles` entry: a glob relative to the online directory.
///
/// The operator's lockfiles are files placed in the online directory by
/// hand (DESIGN §10), so an absolute path or one that leaves the directory
/// is refused. The syntax is a plain glob: `*`, `?` and `[...]`, with `/`
/// between segments, which is all the expansion needs.
fn lockfile_glob(id: &str, glob: &str) -> Result<String, String> {
    if glob.is_empty() {
        return Err(format!("repository {id}: a lockfiles entry is empty"));
    }
    if glob.starts_with('/') {
        return Err(format!(
            "repository {id}: lockfiles entry {glob:?} is absolute; lockfiles are relative to the \
             online directory"
        ));
    }
    if glob.split('/').any(|component| component == "..") {
        return Err(format!(
            "repository {id}: lockfiles entry {glob:?} leaves the online directory"
        ));
    }
    let plain = glob.bytes().all(|byte| {
        byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'/' | b'*' | b'?' | b'[' | b']' | b'!'
            )
    });
    if !plain {
        return Err(format!(
            "repository {id}: lockfiles entry {glob:?} is not a plain glob (*, ?, [...], /)"
        ));
    }
    // A `[...]` set must be closed, so a typo is refused here rather than
    // matching nothing when the glob is expanded (A5).
    let mut open = false;
    for byte in glob.bytes() {
        match byte {
            b'[' if open => {
                return Err(format!(
                    "repository {id}: lockfiles entry {glob:?} nests a character set"
                ));
            }
            b'[' => open = true,
            b']' if !open => {
                return Err(format!(
                    "repository {id}: lockfiles entry {glob:?} closes a set that never opened"
                ));
            }
            b']' => open = false,
            _ => {}
        }
    }
    if open {
        return Err(format!(
            "repository {id}: lockfiles entry {glob:?} has an unterminated set"
        ));
    }
    Ok(glob.to_string())
}

/// The `drop` list of a cargo repository: crate names, each once.
fn dropped_names(id: &str, names: &[String]) -> Result<Vec<String>, String> {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for name in names {
        if !agm_src_cargo::is_valid_crate_name(name) {
            return Err(format!(
                "repository {id}: drop entry {name:?} is not a crate name"
            ));
        }
        if !seen.insert(name) {
            return Err(format!("repository {id}: drop names {name:?} twice"));
        }
    }
    Ok(names.to_vec())
}

/// A repository with `from`: a view of one of `upstreams`.
fn view(
    id: &str,
    table: toml::Table,
    upstreams: &BTreeMap<String, Upstream>,
) -> Result<Repository, String> {
    let from = table
        .get("from")
        .and_then(toml::Value::as_str)
        .ok_or_else(|| format!("repository {id}: `from` names an upstream"))?;
    let upstream = upstreams
        .get(from)
        .ok_or_else(|| format!("repository {id}: from {from:?} names no upstream"))?;
    if let Some(kind) = table.get("kind")
        && kind.as_str() != Some(upstream.kind())
    {
        return Err(format!(
            "repository {id}: kind {kind} is not that of upstream {from}, {:?}",
            upstream.kind()
        ));
    }
    Ok(match upstream {
        Upstream::Apt(upstream) => Repository::Apt(apt_from(id, upstream, table)?),
        Upstream::Cargo(upstream) => Repository::Cargo(cargo_from(id, upstream, table)?),
    })
}

/// An `[upstream.<id>]` from its table: apt or cargo (decision 38).
fn parse_upstream(id: &str, table: toml::Table) -> Result<Upstream, String> {
    if !agm_core::root::is_repository_id(id) {
        return Err(format!("upstream id {id:?} is not a valid key"));
    }
    let who = format!("upstream {id}");
    let kind = table
        .get("kind")
        .and_then(toml::Value::as_str)
        .ok_or_else(|| format!("{who}: `kind` is missing"))?
        .to_string();
    match kind.as_str() {
        "apt" => {
            let fields = toml::Value::Table(table)
                .try_into()
                .map_err(|error| format!("{who}: {error}"))?;
            Ok(Upstream::Apt(crate::upstream::apt_upstream(
                &who, id, fields,
            )?))
        }
        "cargo" => {
            let fields: CargoUpstreamFields = toml::Value::Table(table)
                .try_into()
                .map_err(|error| format!("{who}: {error}"))?;
            Ok(Upstream::Cargo(cargo_upstream(
                &who,
                id,
                fields.base_url,
                fields.names_refresh.as_deref(),
            )?))
        }
        other => Err(format!(
            "{who}: kind {other:?} has no upstreams; `apt` and `cargo` do"
        )),
    }
}

/// The phase that brings each source kind (DESIGN §11.3).
fn phase_of(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "cargo" => "phase 2a",
        "rustup" | "uv" | "github-release" => "phase 3",
        "pypi" => "phase 4",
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
        let mut upstreams = BTreeMap::new();
        for (id, table) in file.upstream {
            let upstream = parse_upstream(&id, table)?;
            upstreams.insert(id, upstream);
        }
        let mut repositories = BTreeMap::new();
        let mut views = Vec::new();
        let order = file_order(&file.repository);
        for (id, table) in file.repository {
            let table = table.into_inner();
            if !agm_core::root::is_repository_id(&id) {
                return Err(format!("repository id {id:?} is not a valid key"));
            }
            if table.contains_key("from") {
                views.push((id, table));
                continue;
            }
            let kind = table
                .get("kind")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| format!("repository {id}: `kind` is missing"))?
                .to_string();
            let (upstream, repository) = match kind.as_str() {
                "http" => {
                    let fields: HttpFields = toml::Value::Table(table)
                        .try_into()
                        .map_err(|error| format!("repository {id}: {error}"))?;
                    for url in &fields.urls {
                        check_url(url).map_err(|error| format!("repository {id}: {error}"))?;
                    }
                    let repository = Repository::Http(HttpRepository {
                        id: id.clone(),
                        urls: fields.urls,
                    });
                    (None, repository)
                }
                "cargo" => {
                    let (upstream, view) = cargo_own(&id, table)?;
                    (Some(Upstream::Cargo(upstream)), Repository::Cargo(view))
                }
                "apt" => {
                    let (upstream, view) = apt_own(&id, table)?;
                    (Some(Upstream::Apt(upstream)), Repository::Apt(view))
                }
                _ => {
                    return Err(match phase_of(&kind) {
                        Some(phase) => format!(
                            "repository {id}: kind {kind:?} is not supported yet; it comes in {phase}"
                        ),
                        None => format!("repository {id}: unknown kind {kind:?}"),
                    });
                }
            };
            if let Some(upstream) = upstream {
                if upstreams.contains_key(&id) {
                    return Err(format!(
                        "repository {id} has no `from`, so it is its own upstream, and \
                         [upstream.{id}] exists too; rename one or add `from`"
                    ));
                }
                upstreams.insert(id.clone(), upstream);
            }
            repositories.insert(id, repository);
        }
        for (id, table) in views {
            let repository = view(&id, table, &upstreams)?;
            repositories.insert(id, repository);
        }
        for (name, channel) in &file.channel {
            if !agm_core::root::is_repository_id(name) {
                return Err(format!("channel name {name:?} is not a valid key"));
            }
            if channel.overlap == 0 {
                return Err(format!("channel {name}: `overlap` must be at least 1"));
            }
        }
        let history = HistoryConfig::parse(file.history)?;
        let fetch_concurrency = fetch_concurrency(file.sync.as_ref())?;
        Ok(Self {
            upstreams,
            repositories,
            order,
            fetch_concurrency,
            channels: file.channel,
            history,
        })
    }

    /// What `agm config show` prints: each upstream with its expanded
    /// archives and suites, then each repository with what it keeps.
    pub(crate) fn show(&self) -> String {
        use std::fmt::Write as _;
        let mut text = String::new();
        for (id, upstream) in &self.upstreams {
            let views: Vec<&str> = self
                .repositories
                .values()
                .filter(|repository| repository.upstream() == Some(id.as_str()))
                .map(Repository::id)
                .collect();
            let views = if views.is_empty() {
                "no views".to_string()
            } else {
                format!("views {}", views.join(" "))
            };
            match upstream {
                Upstream::Apt(apt) => {
                    let _ = writeln!(text, "upstream {id} (apt), {views}");
                    text.push_str(&crate::upstream::show_dist_sets(&apt.all, "  "));
                }
                Upstream::Cargo(cargo) => {
                    let _ = writeln!(
                        text,
                        "upstream {id} (cargo), {views}\n  {}, names every {:#}",
                        cargo.base_url, cargo.names_refresh.0
                    );
                }
            }
        }
        for (id, repository) in &self.repositories {
            match repository {
                Repository::Http(http) => {
                    let _ = writeln!(text, "repository {id} (http), {} URLs", http.urls.len());
                }
                Repository::Cargo(cargo) => {
                    let _ = writeln!(
                        text,
                        "repository {id} (cargo), from {}: {} pins, {} holds, {} lockfile globs",
                        cargo.upstream,
                        cargo.pins.len(),
                        cargo.hold.len(),
                        cargo.lockfiles.len()
                    );
                }
                Repository::Apt(apt) => {
                    let mode = match apt.mode {
                        AptMode::Full => "full".to_string(),
                        AptMode::Subset if apt.build_deps => format!(
                            "subset of {} pins, with their build dependencies",
                            apt.pins.len()
                        ),
                        AptMode::Subset => format!("subset of {} pins", apt.pins.len()),
                        AptMode::Newest(versions) => {
                            format!("newest {versions} versions of each package")
                        }
                    };
                    let _ = writeln!(text, "repository {id} (apt), from {}, {mode}", apt.upstream);
                    text.push_str(&crate::upstream::show_dist_sets(&apt.dist_sets, "  "));
                }
            }
        }
        text
    }

    /// `[history] retention`: how long snapshots stay in a history
    /// (default 180 days).
    pub(crate) fn retention(&self) -> jiff::Span {
        self.history.retention.0
    }

    /// `[history] metadata_retention`: how long the structural blobs of
    /// a snapshot that left its history stay (default 3 years).
    pub(crate) fn metadata_retention(&self) -> jiff::Span {
        self.history.metadata_retention.0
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

/// The instant `span` after `now`, counted in UTC calendar units.
///
/// # Errors
/// Returns a message when the result is out of range.
pub(crate) fn after(now: jiff::Timestamp, span: jiff::Span) -> Result<jiff::Timestamp, String> {
    let utc = jiff::tz::TimeZone::UTC;
    utc.to_datetime(now)
        .checked_add(span)
        .and_then(|civil| utc.to_timestamp(civil))
        .map_err(|error| format!("{span} after {now}: {error}"))
}

/// Check that `url` can be mirrored and served: `https://`, a host, a
/// path, and no query or fragment (protocol §3.2).
fn check_url(url: &str) -> Result<(), String> {
    let path = agm_core::url::served_path(url).map_err(|error| error.to_string())?;
    match path.split_once('/') {
        Some((_, file)) if !file.is_empty() => Ok(()),
        _ => Err(format!("{url}: name a file, not a bare host")),
    }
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
        for sub in ["fetch-index", "names", "releases", "selection", "tmp"] {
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

    /// The fetch index of `repository`, empty when there is none yet: for
    /// apt and cargo, of an upstream (decision 38); for `http`, of the
    /// repository.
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
        agm_core::fsio::write_atomic(&path, index.to_cjson().as_bytes())
            .map_err(|error| format!("writing {}: {error}", path.display()))
    }

    fn fetch_index_path(&self, repository: &str) -> PathBuf {
        self.dir
            .join("fetch-index")
            .join(format!("{repository}.json"))
    }

    /// The path of the names document of a cargo upstream (A7, decision 38).
    pub(crate) fn names_path(&self, upstream: &str) -> PathBuf {
        self.dir.join("names").join(format!("{upstream}.json"))
    }

    /// The path of the selection document of a `cargo` or `apt` repository
    /// (A5, B4): keyed by the view, not the upstream (decision 38).
    ///
    /// `agm plan` reads it to plan the snapshot (A6); it is online state,
    /// not something that crosses the gap.
    pub(crate) fn selection_path(&self, repository: &str) -> PathBuf {
        self.dir
            .join("selection")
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
        agm_core::fsio::write_atomic(&path, text.as_bytes())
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
        agm_core::fsio::write_atomic(&path, text.as_bytes())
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

    /// A cargo repository as phase 2a accepts it (DESIGN §10, without the
    /// phase 2c selection fields).
    const CARGO: &str = r#"
[repository.crates-top5000]
kind      = "cargo"
pins      = ["serde@=1.0.210", "tokio@1.40", "rustls@0.23"]
hold      = ["openssl-sys@=0.9.103"]
dev_deps  = true
drop      = ["windows-sys"]
lockfiles = ["inputs/**/Cargo.lock"]
base_url  = "https://static.crates.io"
"#;

    #[test]
    fn a_cargo_configuration_parses() {
        use agm_plan::{Cargo, Ecosystem};
        let config = Config::parse(CARGO).expect("parse");
        let cargo = config.repositories["crates-top5000"]
            .cargo()
            .expect("a cargo repository");
        assert_eq!(cargo.id, "crates-top5000");
        let names: Vec<&str> = cargo.pins.iter().map(|pin| pin.name.as_str()).collect();
        assert_eq!(names, ["serde", "tokio", "rustls"]);
        // `=1.0.210` is an exact pin; a bare `1.40` is a caret requirement,
        // so it matches 1.41 too and stops at 2.0 (Cargo's rule).
        assert_eq!(
            Cargo::exact_pin(&cargo.pins[0].req),
            Some(Cargo::parse_version("1.0.210").unwrap())
        );
        assert_eq!(Cargo::exact_pin(&cargo.pins[1].req), None);
        assert!(Cargo::req_matches(
            &cargo.pins[1].req,
            &Cargo::parse_version("1.40.5").unwrap()
        ));
        assert!(Cargo::req_matches(
            &cargo.pins[1].req,
            &Cargo::parse_version("1.41.0").unwrap()
        ));
        assert!(!Cargo::req_matches(
            &cargo.pins[1].req,
            &Cargo::parse_version("2.0.0").unwrap()
        ));
        assert_eq!(cargo.hold.len(), 1);
        assert_eq!(
            Cargo::exact_pin(&cargo.hold[0].req),
            Some(Cargo::parse_version("0.9.103").unwrap())
        );
        assert!(cargo.dev_deps);
        assert_eq!(cargo.drop, ["windows-sys"]);
        assert_eq!(cargo.lockfiles, ["inputs/**/Cargo.lock"]);
        assert_eq!(cargo.base_url, "https://static.crates.io");
    }

    #[test]
    fn a_cargo_repository_defaults_to_the_static_download_host() {
        let config = Config::parse("[repository.c]\nkind = \"cargo\"\n").expect("parse");
        let cargo = config.repositories["c"]
            .cargo()
            .expect("a cargo repository");
        assert!(cargo.pins.is_empty() && cargo.hold.is_empty() && cargo.drop.is_empty());
        assert!(!cargo.dev_deps, "dev_deps defaults to false");
        assert_eq!(cargo.base_url, agm_src_cargo::DEFAULT_BASE_URL);
    }

    #[test]
    fn every_phase_2c_field_is_refused_by_name() {
        for (field, value) in [
            ("roots", "[{ rank = \"recent\", top = 5000 }]"),
            ("budget", "\"150GiB\""),
            ("versions", "{ policy = \"cover-recent\" }"),
            ("stick", "\"26w\""),
            ("exclude", "[\"windows-*\"]"),
        ] {
            let text = format!("[repository.x]\nkind = \"cargo\"\n{field} = {value}\n");
            let error = Config::parse(&text).expect_err(field);
            assert!(
                error.contains(field) && error.contains("phase 2c"),
                "{field}: {error}"
            );
        }
    }

    /// The apt repository of DESIGN §10, as an operator writes it.
    const APT: &str = "[repository.debian]\nkind = \"apt\"\nmode = \"full\"\n\
        archives = [\n\
          { url = \"https://deb.debian.org/debian/\", suites = [\"trixie\", \"trixie-updates\"] },\n\
          { url = \"https://deb.debian.org/debian-security\", suites = [\"trixie-security\"],\n\
            also = [\"https://security.debian.org/debian-security\"] },\n\
        ]\ncomponents = [\"main\"]\narch = [\"amd64\"]\nindexes = [\"contents\"]\n\
        keyring = \"/usr/share/keyrings/debian-archive-keyring.pgp\"\n";

    #[test]
    fn an_apt_configuration_parses() {
        let config = Config::parse(APT).expect("parse");
        let apt = config.repositories["debian"]
            .apt()
            .expect("an apt repository");
        assert_eq!(apt.mode, AptMode::Full);
        assert_eq!(apt.upstream, "debian");
        assert_eq!(apt.dist_sets.len(), 1);
        let set = &apt.dist_sets[0];
        assert_eq!(set.release, None);
        assert_eq!(set.archives[0].url, "https://deb.debian.org/debian");
        assert_eq!(set.archives[0].suites, ["trixie", "trixie-updates"]);
        assert_eq!(
            set.archives[1].also,
            ["https://security.debian.org/debian-security"]
        );
        assert!(set.indexes.contents && !set.indexes.sources);
        assert!(matches!(config.upstreams["debian"], Upstream::Apt(_)));
        assert!(config.repositories["debian"].cargo().is_none());
        let newest = APT.replace("mode = \"full\"", "mode = \"newest\"\nversions = 3");
        let config = Config::parse(&newest).expect("parse");
        assert_eq!(
            config.repositories["debian"].apt().unwrap().mode,
            AptMode::Newest(3)
        );
        let build = APT
            .replace(
                "mode = \"full\"",
                "mode = \"subset\"\npins = [\"curl\"]\nbuild_deps = true",
            )
            .replace("indexes = [\"contents\"]", "indexes = [\"sources\"]");
        let config = Config::parse(&build).expect("parse");
        assert!(config.repositories["debian"].apt().unwrap().build_deps);
    }

    #[test]
    #[allow(clippy::too_many_lines, reason = "a table of cases, one per rule")]
    fn an_apt_configuration_is_checked() {
        for (from, to, expected) in [
            ("mode = \"full\"", "mode = \"newest\"", "needs `versions`"),
            (
                "mode = \"full\"",
                "mode = \"newest\"\nversions = 0",
                "at least 1",
            ),
            (
                "mode = \"full\"",
                "mode = \"newest\"\nversions = -1",
                "a count",
            ),
            (
                "mode = \"full\"",
                "mode = \"newest\"\nversions = \"3\"",
                "a count",
            ),
            (
                "mode = \"full\"",
                "mode = \"full\"\nversions = 3",
                "goes with mode \"newest\"",
            ),
            (
                "mode = \"full\"",
                "mode = \"newest\"\nversions = 3\npins = [\"code\"]",
                "select a subset",
            ),
            (
                "mode = \"full\"",
                "mode = \"full\"\nbuild_deps = true",
                "goes with mode \"subset\"",
            ),
            (
                "mode = \"full\"",
                "mode = \"subset\"\npins = [\"curl\"]\nbuild_deps = true",
                "add \"sources\"",
            ),
            (
                "mode = \"full\"",
                "mode = \"subset\"\nbuild_deps = 1",
                "true or false",
            ),
            (
                "mode = \"full\"",
                "mode = \"some\"",
                "not \"full\", \"subset\" or \"newest\"",
            ),
            (
                "https://deb.debian.org/debian/",
                "http://deb.debian.org/debian",
                "https://",
            ),
            (
                "https://deb.debian.org/debian/",
                "https://deb.debian.org/../x",
                "plain",
            ),
            ("\"trixie\", ", "\"../trixie\", ", "not a suite name"),
            (
                "indexes = [\"contents\"]",
                "indexes = [\"pdiffs\"]",
                "is not one of",
            ),
            ("arch = [\"amd64\"]", "arch = [\"all\"]", "always added"),
            ("arch = [\"amd64\"]", "arch = []", "at least one"),
            (
                "mode = \"full\"",
                "mode = \"full\"\npins = [\"curl\"]",
                "subset",
            ),
            (
                "mode = \"full\"",
                "mode = \"subset\"\npins = [\"curl=8.14\"]",
                "not a package name",
            ),
            (
                "mode = \"full\"",
                "mode = \"subset\"\npins = [\"curl\", \"curl\"]",
                "named twice",
            ),
            (
                "mode = \"full\"",
                "mode = \"full\"\nbudget = \"1GiB\"",
                "phase 2c",
            ),
            (
                "mode = \"full\"",
                "mode = \"full\"\nhosts = []",
                "unknown field",
            ),
            (
                "https://security.debian.org/debian-security",
                "https://deb.debian.org/debian",
                "named twice",
            ),
        ] {
            assert!(APT.contains(from), "{from}");
            let text = APT.replacen(from, to, 1);
            let error = Config::parse(&text).expect_err(to);
            assert!(error.contains(expected), "{to}: {error}");
        }
    }

    #[test]
    fn a_pin_is_name_at_requirement() {
        for (entries, expected) in [
            ("[\"tokio\"]", "name@requirement"),
            ("[\"tokio@\"]", "names no requirement"),
            ("[\"tokio@not a req\"]", "not a Cargo version requirement"),
            ("[\"bad/name@1.0\"]", "is not a crate name"),
            ("[\"serde@1\", \"serde@2\"]", "names \"serde\" twice"),
        ] {
            let text = format!("[repository.x]\nkind = \"cargo\"\npins = {entries}\n");
            let error = Config::parse(&text).expect_err(entries);
            assert!(error.contains(expected), "{entries}: {error}");
        }
    }

    #[test]
    fn a_crate_cannot_be_pinned_and_held() {
        let text = "[repository.x]\nkind = \"cargo\"\n\
                    pins = [\"serde@1\"]\nhold = [\"serde@=1.0.210\"]\n";
        let error = Config::parse(text).expect_err("pinned and held");
        assert!(error.contains("pinned and held"), "{error}");
    }

    #[test]
    fn a_lockfile_glob_stays_below_the_online_directory() {
        for bad in [
            "/etc/Cargo.lock",
            "../Cargo.lock",
            "inputs/../../Cargo.lock",
            "a b/Cargo.lock",
            "inputs/[ab/Cargo.lock",
            "inputs/ab]/Cargo.lock",
        ] {
            let text = format!("[repository.x]\nkind = \"cargo\"\nlockfiles = [{bad:?}]\n");
            let error = Config::parse(&text).expect_err(bad);
            assert!(error.contains("lockfiles"), "{bad}: {error}");
        }
        for good in [
            "Cargo.lock",
            "inputs/**/Cargo.lock",
            "inputs/[ab]/Cargo.lock",
        ] {
            let text = format!("[repository.x]\nkind = \"cargo\"\nlockfiles = [{good:?}]\n");
            Config::parse(&text).unwrap_or_else(|e| panic!("{good}: {e}"));
        }
    }

    #[test]
    fn a_cargo_base_url_must_be_https_with_a_plain_host() {
        for bad in [
            "http://static.crates.io",
            "https://static.crates.io:8080",
            "",
        ] {
            let text = format!("[repository.x]\nkind = \"cargo\"\nbase_url = {bad:?}\n");
            let error = Config::parse(&text).expect_err(bad);
            assert!(error.contains("base_url"), "{bad}: {error}");
        }
    }

    #[test]
    fn names_refresh_defaults_to_seven_days_and_takes_a_duration() {
        let config = Config::parse("[repository.c]\nkind = \"cargo\"\n").expect("parse");
        let cargo = config.repositories["c"].cargo().expect("cargo");
        assert_eq!(cargo.names_refresh, jiff::Span::new().days(7));
        let config = Config::parse("[repository.c]\nkind = \"cargo\"\nnames_refresh = \"14d\"\n")
            .expect("parse");
        assert_eq!(
            config.repositories["c"].cargo().unwrap().names_refresh,
            jiff::Span::new().days(14)
        );
        for bad in ["\"soon\"", "\"0d\"", "\"-3d\""] {
            let text = format!("[repository.c]\nkind = \"cargo\"\nnames_refresh = {bad}\n");
            let error = Config::parse(&text).expect_err(bad);
            assert!(error.contains("names_refresh"), "{bad}: {error}");
        }
    }

    #[test]
    fn dev_deps_is_a_bool() {
        let text = "[repository.x]\nkind = \"cargo\"\ndev_deps = \"yes\"\n";
        let error = Config::parse(text).expect_err("a string is not a bool");
        assert!(error.contains("dev_deps"), "{error}");
    }

    #[test]
    fn a_drop_entry_is_a_crate_name() {
        for (entries, expected) in [
            ("[\"windows-*\"]", "is not a crate name"),
            ("[\"serde\", \"serde\"]", "names \"serde\" twice"),
        ] {
            let text = format!("[repository.x]\nkind = \"cargo\"\ndrop = {entries}\n");
            let error = Config::parse(&text).expect_err(entries);
            assert!(error.contains(expected), "{entries}: {error}");
        }
    }

    /// The apt part of DESIGN §10's example, as written there: every
    /// `[upstream.*]`, and every repository with `from` less its `roots`
    /// line (phase 2c).
    fn design_example() -> String {
        let design = include_str!("../DESIGN.md");
        let start = design.find("## 10. Configuration").expect("§10");
        let block = &design[start..];
        let block = &block[block.find("```toml\n").expect("a toml block") + 8..];
        let block = &block[..block.find("```").expect("its end")];
        let mut sections: Vec<String> = Vec::new();
        for line in block.lines() {
            if line.starts_with('[') || sections.is_empty() {
                sections.push(String::new());
            }
            let section = sections.last_mut().expect("one");
            section.push_str(line);
            section.push('\n');
        }
        sections
            .into_iter()
            .filter(|section| {
                section.starts_with("[upstream.")
                    || (section.starts_with("[repository.") && section.contains("\nfrom "))
            })
            .map(|section| {
                let mut kept = String::new();
                for line in section.lines().filter(|line| !line.starts_with("roots ")) {
                    kept.push_str(line);
                    kept.push('\n');
                }
                kept
            })
            .collect()
    }

    #[test]
    fn fetch_concurrency_is_8_unless_set_within_1_to_64() {
        let http = "[repository.tools]\nkind = \"http\"\nurls = [\"https://example.org/x\"]\n";
        assert_eq!(Config::parse(http).unwrap().fetch_concurrency, 8);
        let with =
            |value: &str| Config::parse(&format!("[sync]\nfetch_concurrency = {value}\n{http}"));
        assert_eq!(with("1").unwrap().fetch_concurrency, 1);
        assert_eq!(with("64").unwrap().fetch_concurrency, 64);
        for bad in ["0", "65"] {
            let error = with(bad).expect_err(bad);
            assert!(error.contains("must be 1 to 64"), "{error}");
        }
        let error = Config::parse(&format!("[sync]\nparallel = 2\n{http}")).expect_err("unknown");
        assert!(error.contains("unknown field"), "{error}");
    }

    #[test]
    fn two_upstreams_may_carry_one_suite() {
        // A site serves a suite from one repository, whoever downloaded it:
        // the import refuses the second (B24), not the configuration.
        let text = format!(
            "{}\n[upstream.security]\nkind = \"apt\"\narchives = [{{ url = \
             \"https://security.debian.org/debian-security\", suites = [\"trixie-security\"] }}]\n\
             components = [\"main\"]\narch = [\"amd64\"]\nkeyring = \"k\"\n",
            design_example()
        );
        let config = Config::parse(&text).expect("parse");
        assert!(config.upstreams.contains_key("security"));
    }

    #[test]
    fn the_design_example_parses_and_prints_its_suites() {
        let config = Config::parse(&design_example()).expect("parse");
        assert_eq!(
            config.upstreams.keys().collect::<Vec<_>>(),
            ["debian", "ubuntu", "vscode"]
        );
        let shown = config.show();
        for line in [
            "upstream debian (apt), views debian-13 debian-13-dev",
            "  bookworm: arch amd64 arm64; components main contrib non-free-firmware; \
             languages all; indexes sources",
            "    https://deb.debian.org/debian: bookworm bookworm-updates bookworm-backports",
            "    https://deb.debian.org/debian-security (also \
             https://security.debian.org/debian-security): trixie-security",
            "  trixie: arch amd64; components main contrib non-free-firmware; languages all; \
             indexes sources",
            "    https://deb.debian.org/debian: trixie trixie-updates",
            "    https://ports.ubuntu.com/ubuntu-ports: noble noble-updates noble-security",
            "  (no release): arch amd64; components main; languages all",
            "    https://packages.microsoft.com/repos/code: stable",
            "repository debian-13-dev (apt), from debian, subset of 3 pins",
        ] {
            assert!(shown.contains(&format!("{line}\n")), "{line}\n{shown}");
        }
        let dev = config.repositories["debian-13-dev"].apt().expect("apt");
        assert_eq!(dev.dist_sets.len(), 1);
        assert_eq!(dev.dist_sets[0].release.as_deref(), Some("trixie"));
        assert_eq!(
            dev.keyring,
            PathBuf::from("/usr/share/keyrings/debian-archive-keyring.pgp")
        );
        let lts = config.repositories["ubuntu-lts"].apt().expect("apt");
        assert_eq!(lts.dist_sets.len(), 2);
        assert_eq!(lts.dist_sets[1].archives.len(), 3);
    }

    #[test]
    fn a_view_only_narrows_its_upstream() {
        let base = design_example();
        for (from, to, expected) in [
            (
                "releases = [\"trixie\"]\n",
                "releases = [\"sid\"]\n",
                "release \"sid\" is not in upstream debian",
            ),
            (
                "releases = [\"trixie\"]\n",
                "releases = [\"trixie\"]\narch = [\"s390x\"]\n",
                "architecture \"s390x\" is not in upstream debian",
            ),
            (
                "releases = [\"trixie\"]\n",
                "releases = [\"trixie\"]\ncomponents = [\"non-free\"]\n",
                "component \"non-free\" is not in upstream debian",
            ),
            (
                "releases = [\"trixie\"]\n",
                "releases = [\"trixie\"]\nindexes = [\"icons\"]\n",
                "index kind \"icons\" is not in upstream debian",
            ),
            (
                "releases = [\"trixie\"]\n",
                "releases = [\"trixie\"]\nsuites = [\"{release}-proposed\"]\n",
                "suite \"{release}-proposed\" is not in upstream debian",
            ),
            (
                "releases = [\"trixie\"]\n",
                "releases = [\"trixie\"]\narch = [\"arm64\"]\n",
                "release trixie keeps no architecture",
            ),
            (
                "releases = [\"trixie\"]\n",
                "releases = [\"trixie\"]\nhosts = []\n",
                "unknown field",
            ),
            (
                "from     = \"vscode\"",
                "from = \"vscodium\"",
                "names no upstream",
            ),
            (
                "from     = \"vscode\"",
                "from = \"vscode\"\nkind = \"cargo\"",
                "is not that of upstream vscode",
            ),
            (
                "from     = \"vscode\"",
                "from = \"ubuntu\"\nreleases = [\"noble\"]\nbudget = \"1GiB\"",
                "phase 2c",
            ),
        ] {
            assert_eq!(base.matches(from).count().min(1), 1, "{from}");
            let text = base.replacen(from, to, 1);
            let error = Config::parse(&text).expect_err(to);
            assert!(error.contains(expected), "{to}: {error}");
        }
        // A repository without `from` is its own upstream: the names collide.
        let text = format!("{base}\n{APT}").replace("[repository.debian]", "[repository.ubuntu]");
        let error = Config::parse(&text).expect_err("collision");
        assert!(error.contains("[upstream.ubuntu] exists too"), "{error}");
        let error = Config::parse("[upstream.x]\nkind = \"http\"\n").expect_err("http");
        assert!(error.contains("`apt` and `cargo` do"), "{error}");
    }

    #[test]
    fn cargo_views_share_their_upstream() {
        let config = Config::parse(
            "[upstream.crates-io]\nkind = \"cargo\"\nnames_refresh = \"1d\"\n\
             [repository.a]\nfrom = \"crates-io\"\npins = [\"serde@1\"]\n\
             [repository.b]\nfrom = \"crates-io\"\nkind = \"cargo\"\ndev_deps = true\n\
             [repository.own]\nkind = \"cargo\"\n",
        )
        .expect("parse");
        let a = config.repositories["a"].cargo().expect("cargo");
        let b = config.repositories["b"].cargo().expect("cargo");
        assert_eq!(
            (a.upstream.as_str(), b.upstream.as_str()),
            ("crates-io", "crates-io")
        );
        assert_eq!(a.names_refresh, jiff::Span::new().days(1));
        assert!(b.dev_deps && !a.dev_deps);
        assert_eq!(config.repositories["own"].upstream(), Some("own"));
        let shown = config.show();
        assert!(shown.contains("names every 1d\n"), "{shown}");
        let error = Config::parse(
            "[upstream.crates-io]\nkind = \"cargo\"\n\
             [repository.a]\nfrom = \"crates-io\"\nbase_url = \"https://x.org\"\n",
        )
        .expect_err("base_url is the upstream's");
        assert!(error.contains("unknown field `base_url`"), "{error}");
    }

    #[test]
    fn the_http_and_cargo_kinds_stay_apart() {
        let text = format!(
            "{CARGO}\n[repository.misc]\nkind = \"http\"\nurls = [\"https://example.org/a\"]\n"
        );
        let config = Config::parse(&text).expect("parse");
        let mut ids: Vec<&str> = config.repositories.keys().map(String::as_str).collect();
        assert_eq!(ids, ["crates-top5000", "misc"]);
        ids.clear();
        assert!(config.repositories["misc"].cargo().is_none());
        assert!(config.repositories["crates-top5000"].http().is_none());
    }

    #[test]
    fn an_http_configuration_parses() {
        let config = Config::parse(CONFIG).expect("parse");
        assert_eq!(
            config.repositories["misc"].http().unwrap().urls,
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
    }

    #[test]
    fn other_kinds_name_their_phase() {
        // cargo (A2) and apt (B4) parse now; the kinds after them name
        // their phase. An apt table without its fields names the first.
        let error = Config::parse("[repository.c]\nkind = \"rustup\"\n").expect_err("rustup");
        assert!(error.contains("phase 3"), "{error}");
        let error = Config::parse("[repository.c]\nkind = \"apt\"\n").expect_err("apt");
        assert!(error.contains("missing field"), "{error}");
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
