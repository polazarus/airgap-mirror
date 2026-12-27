//! The online directory: its configuration, store, fetch indexes and
//! channel release lists (DESIGN §11.3, "The phase 1a commands").

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use agm_plan::{Cargo, DEFAULT_STICK, DEFAULT_TOP, Dep, VersionPolicy};
use serde::Deserialize;

use crate::Error;
use crate::git_lfs::LfsPolicy;
use crate::upstream::{AptUpstream, CargoUpstream, Upstream};

/// The online directory when `--online` is not given.
pub const DEFAULT_ONLINE: &str = "./agm-online";

/// The configuration file in the online directory (DESIGN §10).
pub const CONFIG_FILE: &str = "agm.toml";

/// One `[repository.<id>]` the phase 1a commands can mirror.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRepository {
    /// The repository id.
    pub id: String,
    /// The URLs to mirror, each `https://`.
    pub urls: Vec<String>,
}

/// One `[repository.<id>]` of kind `git` (G2): a group of git repos that
/// update together (protocol §3.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitRepository {
    /// The repository id.
    pub id: String,
    /// The repos, sorted and distinct: `<host>/<path>`, without scheme and
    /// without `.git`.
    pub repos: Vec<String>,
    /// Which Git LFS objects are mirrored with them.
    pub lfs: LfsPolicies,
}

/// The `lfs` of a `git` repository (G8).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LfsPolicies {
    /// For the repos not named below.
    pub default: LfsPolicy,
    /// For these repos, by the name in `repos`.
    pub repos: BTreeMap<String, LfsPolicy>,
    /// The hosts of other LFS servers that a repo may name (G11).
    pub servers: BTreeSet<String>,
}

impl LfsPolicies {
    /// The policy of `repo`.
    #[must_use]
    pub fn of(&self, repo: &str) -> LfsPolicy {
        self.repos.get(repo).copied().unwrap_or(self.default)
    }
}

/// The one `[repository.<id>]` of kind `uv` (H8, DESIGN §9.3): uv's
/// releases for some triples, and the Python builds each knows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UvRepository {
    /// The repository id.
    pub id: String,
    /// uv's releases, chosen as a `github-release` repository's tags.
    pub versions: Vec<TagSelector>,
    /// The Pythons whose builds are mirrored.
    pub pythons: Vec<agm_src_uv::PythonSpec>,
    /// The platforms, sorted and unique.
    pub triples: Vec<String>,
}

/// The one `[repository.<id>]` of kind `pypi` (H4): exact inputs for a
/// target matrix (DESIGN §7.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PypiRepository {
    /// The repository id.
    pub id: String,
    /// The targets: each `CPython` version on each platform of an entry.
    pub targets: Vec<agm_src_pypi::Target>,
    /// Globs of the operator's `uv.lock`, `pylock.toml` and requirement
    /// files, relative to the online directory.
    pub requirements: Vec<String>,
    /// Requirements closed over their dependencies (H5).
    pub pins: Vec<agm_src_pypi::Requirement>,
    /// The extras a closure follows.
    pub extras: agm_src_pypi::ExtrasPolicy,
    /// The popularity roots, when the view has any (H10, DESIGN §6).
    pub popularity: Option<PypiPopularity>,
    /// The size of one snapshot at most, in bytes (DESIGN §6.2); `None`
    /// for no budget. Only with `popularity`.
    pub budget: Option<u64>,
    /// How many new snapshots a version stays after it is last chosen
    /// (decision 40, H16).
    pub stick: u32,
    /// Projects never selected, by normalized name (DESIGN §6.3, H16).
    pub drop: Vec<String>,
}

/// The popularity part of a `pypi` view (H10, DESIGN §6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PypiPopularity {
    /// How many of the list's projects, from the top.
    pub top: u32,
    /// The versions each root keeps: `latest`, `latest-n` or
    /// `latest-per-major`, [`VersionPolicy::NAMED`] by default.
    pub versions: VersionPolicy,
    /// Name patterns that are never a root; a project they match still
    /// comes in as a dependency.
    pub exclude: Vec<String>,
}

/// One independent `[repository.<id>]` of kind `rustup` (F3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RustupRepository {
    /// The repository id.
    pub id: String,
    /// The explicit, dated, tracking, and latest-N toolchain selectors.
    pub toolchains: Vec<agm_src_rustup::Toolchain>,
    /// Host triples whose profile components and installers are mirrored.
    pub hosts: Vec<String>,
    /// Cross targets whose `rust-std` archives are mirrored.
    pub targets: Vec<String>,
    /// The profile resolved independently for every host.
    pub profile: agm_src_rustup::Profile,
    /// Extra rustup component names, with manifest renames applied at sync.
    pub components: Vec<String>,
    /// The compression forms the operator permits.
    pub formats: Vec<agm_src_rustup::Format>,
}

impl RustupRepository {
    /// The typed component dimensions shared by every selected manifest.
    ///
    /// # Errors
    /// Returns an error if a hand-built repository violates the selector's
    /// invariants. [`Config::parse`] has already checked these fields.
    pub fn component_selection(&self) -> Result<agm_src_rustup::ComponentSelection, String> {
        agm_src_rustup::ComponentSelection::new(
            self.hosts.clone(),
            self.targets.clone(),
            self.profile,
            self.components.clone(),
            self.formats.iter().copied().collect(),
        )
        .map_err(|error| error.to_string())
    }
}

/// One `[repository.<id>]` of kind `github-release` (F2, DESIGN §9.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GithubReleaseRepository {
    /// The repository id.
    pub id: String,
    /// The GitHub repositories whose release assets this view carries.
    pub assets: BTreeMap<String, GithubAssets>,
}

/// The selectors for one `owner/repository` in a `github-release` view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GithubAssets {
    /// The parsed owner and repository name.
    pub repo: agm_src_ghrel::Repo,
    /// The release selectors, in configuration order.
    pub tags: Vec<TagSelector>,
    /// Asset-name globs; every pattern must select at least one asset.
    pub files: Vec<String>,
}

/// One release selector (decision 45).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TagSelector {
    /// GitHub's latest non-draft, non-prerelease release; one API call.
    Latest,
    /// The first N non-draft, non-prerelease releases in list order.
    LatestN(u32),
    /// An explicit tag, which may name a prerelease. Draft visibility is
    /// exactly what GitHub's get-by-tag endpoint returns.
    Exact(String),
    /// A tag glob over non-draft, non-prerelease releases.
    Glob(String),
}

/// One `[repository.<id>]` of kind `cargo` (DESIGN §7.3, §10; phase 2a).
///
/// An explicit selection: `pins` are forced in with their closure, `hold`
/// allows exactly one version of a crate, `lockfiles` name the operator's
/// `Cargo.lock` files, `drop` removes crates at once, and `dev_deps`
/// decides whether development dependencies are followed. A popularity
/// view adds `roots`, `versions` and `exclude` (E5), a full view sets
/// `mode = "full"` (E7), and a selecting view may set `budget` and `stick`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CargoRepository {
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
    /// The popularity roots, when the view has any (DESIGN §6.1, E5).
    pub popularity: Option<PopularityView>,
    /// The size of one snapshot at most, in bytes (DESIGN §6.2); `None`
    /// for no budget.
    pub budget: Option<u64>,
    /// How many new snapshots a version stays after it is last chosen
    /// (DESIGN §6.3, decision 40); [`agm_plan::DEFAULT_STICK`] by default.
    pub stick: u32,
    /// `mode = "full"`: every version upstream lists, yanked ones included,
    /// rather than a selection (decision 36, E7).
    pub full: bool,
}

/// The popularity part of a cargo view (DESIGN §6.1, §10; E5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PopularityView {
    /// The ranked lists the roots are taken from, each its top N.
    pub roots: Vec<RootsFrom>,
    /// The versions each root keeps; [`VersionPolicy::POPULAR`] by default
    /// (decision 42).
    pub versions: VersionPolicy,
    /// Name patterns that are never a root (`*`, `?`, `[...]`); a crate
    /// they match still comes in as a dependency.
    pub exclude: Vec<String>,
}

/// One `roots` entry: the top N of a ranking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootsFrom {
    /// Which download count ranks the crates.
    pub rank: Rank,
    /// How many of them, from the top; [`agm_plan::DEFAULT_TOP`] by
    /// default.
    pub top: u32,
}

/// A ranking of crates by downloads, from the popularity list (E1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rank {
    /// The last 90 days' downloads (`rank = "recent"`).
    Recent,
    /// All-time downloads (`rank = "all-time"`).
    AllTime,
}

/// One `[repository.<id>]` of kind `apt`, resolved against its upstream
/// (DESIGN §7.3, §10; `docs/refs/apt.md` §4; decision 38).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AptRepository {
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
pub enum AptMode {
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
pub struct AptArchive {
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
pub enum Repository {
    /// An `http` repository: explicit URLs.
    Http(HttpRepository),
    /// A `cargo` repository: crates.io, from explicit lists.
    Cargo(CargoRepository),
    /// An `apt` repository: a Debian or Ubuntu dist set, or a vendor's.
    Apt(AptRepository),
    /// A `github-release` repository: selected assets of several repos.
    GithubRelease(GithubReleaseRepository),
    /// A `rustup` repository: one independent toolchain selection.
    Rustup(RustupRepository),
    /// A `pypi` repository: projects of `PyPI` for a target matrix.
    Pypi(PypiRepository),
    /// A `uv` repository: uv's releases and the Python builds they know.
    Uv(UvRepository),
    /// A `git` repository: a group of git repos.
    Git(GitRepository),
}

impl Repository {
    /// The repository id.
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Http(repository) => &repository.id,
            Self::Cargo(repository) => &repository.id,
            Self::Apt(repository) => &repository.id,
            Self::GithubRelease(repository) => &repository.id,
            Self::Rustup(repository) => &repository.id,
            Self::Pypi(repository) => &repository.id,
            Self::Uv(repository) => &repository.id,
            Self::Git(repository) => &repository.id,
        }
    }

    /// Whether the repository is a subset of its upstream, whose data
    /// phase comes before the full ones' (B23): an apt subset, and a cargo
    /// repository without `mode = "full"`.
    #[must_use]
    pub fn is_subset(&self) -> bool {
        match self {
            Self::Http(_)
            | Self::GithubRelease(_)
            | Self::Rustup(_)
            | Self::Pypi(_)
            | Self::Uv(_)
            | Self::Git(_) => false,
            Self::Cargo(repository) => !repository.full,
            Self::Apt(repository) => repository.mode == AptMode::Subset,
        }
    }

    /// The upstream an apt or cargo repository is a view of.
    #[must_use]
    pub fn upstream(&self) -> Option<&str> {
        match self {
            Self::Http(_)
            | Self::GithubRelease(_)
            | Self::Rustup(_)
            | Self::Pypi(_)
            | Self::Uv(_)
            | Self::Git(_) => None,
            Self::Cargo(repository) => Some(&repository.upstream),
            Self::Apt(repository) => Some(&repository.upstream),
        }
    }

    /// The source kind, as the configuration's `kind` spells it.
    #[must_use]
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Http(_) => "http",
            Self::Cargo(_) => "cargo",
            Self::Apt(_) => "apt",
            Self::GithubRelease(_) => "github-release",
            Self::Rustup(_) => "rustup",
            Self::Pypi(_) => "pypi",
            Self::Uv(_) => "uv",
            Self::Git(_) => "git",
        }
    }

    /// The `http` repository, when this is one.
    #[must_use]
    pub fn http(&self) -> Option<&HttpRepository> {
        match self {
            Self::Http(repository) => Some(repository),
            Self::Cargo(_)
            | Self::Apt(_)
            | Self::GithubRelease(_)
            | Self::Rustup(_)
            | Self::Pypi(_)
            | Self::Uv(_)
            | Self::Git(_) => None,
        }
    }

    /// The `apt` repository, when this is one.
    #[must_use]
    pub fn apt(&self) -> Option<&AptRepository> {
        match self {
            Self::Apt(repository) => Some(repository),
            Self::Http(_)
            | Self::Cargo(_)
            | Self::GithubRelease(_)
            | Self::Rustup(_)
            | Self::Pypi(_)
            | Self::Uv(_)
            | Self::Git(_) => None,
        }
    }

    /// The `cargo` repository, when this is one.
    ///
    /// A2 only parses the selection; A4's closure and A5's sync read it.
    #[must_use]
    pub fn cargo(&self) -> Option<&CargoRepository> {
        match self {
            Self::Cargo(repository) => Some(repository),
            Self::Http(_)
            | Self::Apt(_)
            | Self::GithubRelease(_)
            | Self::Rustup(_)
            | Self::Pypi(_)
            | Self::Uv(_)
            | Self::Git(_) => None,
        }
    }

    /// The `github-release` repository, when this is one.
    #[must_use]
    pub fn github_release(&self) -> Option<&GithubReleaseRepository> {
        match self {
            Self::GithubRelease(repository) => Some(repository),
            Self::Http(_)
            | Self::Cargo(_)
            | Self::Apt(_)
            | Self::Rustup(_)
            | Self::Pypi(_)
            | Self::Uv(_)
            | Self::Git(_) => None,
        }
    }

    /// The `rustup` repository, when this is one.
    #[must_use]
    pub fn rustup(&self) -> Option<&RustupRepository> {
        match self {
            Self::Rustup(repository) => Some(repository),
            Self::Http(_)
            | Self::Cargo(_)
            | Self::Apt(_)
            | Self::GithubRelease(_)
            | Self::Pypi(_)
            | Self::Uv(_)
            | Self::Git(_) => None,
        }
    }

    /// The `pypi` repository, when this is one.
    #[must_use]
    pub fn pypi(&self) -> Option<&PypiRepository> {
        match self {
            Self::Pypi(repository) => Some(repository),
            Self::Http(_)
            | Self::Cargo(_)
            | Self::Apt(_)
            | Self::GithubRelease(_)
            | Self::Rustup(_)
            | Self::Git(_)
            | Self::Uv(_) => None,
        }
    }

    /// The `uv` repository, when this is one.
    #[must_use]
    pub fn uv(&self) -> Option<&UvRepository> {
        match self {
            Self::Uv(repository) => Some(repository),
            Self::Http(_)
            | Self::Cargo(_)
            | Self::Apt(_)
            | Self::GithubRelease(_)
            | Self::Rustup(_)
            | Self::Git(_)
            | Self::Pypi(_) => None,
        }
    }

    /// The `git` repository, when this is one.
    #[must_use]
    pub fn git(&self) -> Option<&GitRepository> {
        match self {
            Self::Git(repository) => Some(repository),
            Self::Http(_)
            | Self::Cargo(_)
            | Self::Apt(_)
            | Self::GithubRelease(_)
            | Self::Rustup(_)
            | Self::Pypi(_)
            | Self::Uv(_) => None,
        }
    }
}

/// One `[channel.<c>]` (protocol §5.6).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Channel {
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
pub struct HistoryConfig {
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
pub struct Config {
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
    /// The most files repair lines may ask for in one run (`[feedback]
    /// max_repair`, protocol §4.5).
    pub max_repair: u64,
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
    feedback: Option<FeedbackFields>,
}

/// `[feedback]`: what one site's input may ask for (protocol §4.5).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FeedbackFields {
    /// The most files repair lines may ask for in one run, 1 to
    /// [`MAX_REPAIR`].
    max_repair: Option<u64>,
}

/// The default of `[feedback] max_repair`: what one sheet of paper holds
/// (protocol §4.2.2).
pub const DEFAULT_MAX_REPAIR: u64 = agm_core::lines::MAX_INDICES;

/// The largest `[feedback] max_repair`: a report's bound (protocol §4.3).
pub const MAX_REPAIR: u64 = 10_000;

/// `[feedback] max_repair`, or its default; within its bounds.
fn max_repair(feedback: Option<&FeedbackFields>) -> Result<u64, String> {
    let value = feedback
        .and_then(|feedback| feedback.max_repair)
        .unwrap_or(DEFAULT_MAX_REPAIR);
    if (1..=MAX_REPAIR).contains(&value) {
        Ok(value)
    } else {
        Err(format!(
            "feedback.max_repair must be 1 to {MAX_REPAIR}, not {value}"
        ))
    }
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

/// The fields of a `pypi` repository (H4).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PypiFields {
    #[allow(
        dead_code,
        reason = "read to be refused when unknown, and checked by the caller"
    )]
    kind: String,
    targets: Vec<PypiTargetFields>,
    #[serde(default)]
    requirements: Vec<String>,
    #[serde(default)]
    pins: Vec<String>,
    #[serde(default)]
    extras: Option<PypiExtrasFields>,
    #[serde(default)]
    drop: Vec<String>,
}

/// The fields of a `uv` repository (H8).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UvFields {
    #[allow(dead_code, reason = "the dispatch has read it")]
    kind: String,
    #[serde(default)]
    versions: Option<TagsInput>,
    pythons: Vec<String>,
    triples: Vec<String>,
}

/// The `extras` of a `pypi` repository.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PypiExtrasFields {
    #[serde(default)]
    default: Option<String>,
    #[serde(default)]
    deny: Option<Vec<String>>,
}

/// One entry of `targets`: every version on every platform.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PypiTargetFields {
    python: Vec<String>,
    platform: Vec<String>,
}

/// The most targets a `pypi` repository may have.
const MAX_PYPI_TARGETS: usize = 256;

/// The fields of an independent `rustup` repository (F3).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RustupFields {
    #[allow(
        dead_code,
        reason = "read to be refused when unknown, and checked by the caller"
    )]
    kind: String,
    toolchains: Vec<RustupToolchainField>,
    hosts: Vec<String>,
    #[serde(default)]
    targets: Option<Vec<String>>,
    #[serde(default)]
    components: Option<Vec<String>>,
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    formats: Option<Vec<String>>,
}

/// A string toolchain selector or one inline latest-N channel table.
#[derive(Deserialize)]
#[serde(untagged)]
enum RustupToolchainField {
    Name(String),
    LatestN(toml::Table),
}

/// The most selectors or names in one rustup dimension.
const MAX_RUSTUP_NAMES: usize = 1024;
/// The most releases one inline latest-N selector may request.
const MAX_RUSTUP_LATEST_N: i64 = 1024;

/// The fields of a `git` repository (G2).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GitFields {
    #[allow(
        dead_code,
        reason = "read to be refused when unknown, and checked by the caller"
    )]
    kind: String,
    repos: Vec<String>,
    #[serde(default)]
    lfs: LfsField,
    #[serde(default)]
    lfs_servers: Vec<String>,
}

/// `lfs = "tags"`, or `lfs = { default = "tips", "<repo>" = "all" }`.
#[derive(Deserialize)]
#[serde(untagged)]
enum LfsField {
    One(LfsPolicy),
    Each(BTreeMap<String, LfsPolicy>),
}

impl Default for LfsField {
    fn default() -> Self {
        Self::One(LfsPolicy::default())
    }
}

/// The most other LFS servers one `git` repository allows.
const MAX_LFS_SERVERS: usize = 64;

/// The most repos one `git` repository groups.
const MAX_GIT_REPOS: usize = 1024;

/// The fields of a `github-release` repository (F2).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GithubReleaseFields {
    #[allow(
        dead_code,
        reason = "read to be refused when unknown, and checked by the caller"
    )]
    kind: String,
    assets: BTreeMap<String, GithubAssetFields>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GithubAssetFields {
    tags: Option<TagsInput>,
    #[serde(default)]
    files: Option<Vec<String>>,
    n: Option<u32>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TagsInput {
    One(String),
    Many(Vec<String>),
}

/// The fields of a `cargo` repository (phase 2a; DESIGN §7.3, §10).
///
/// The popularity and full-mode fields are taken out before this is read,
/// so the rest is parsed strictly.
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
/// integer, for mode `newest` (B16). Cargo's `versions`, a policy, is
/// parsed by [`popularity_fields`].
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

/// Refuse the selection fields a popularity view brings by name.
fn refuse_apt_selection(id: &str, table: &toml::Table, what: &str) -> Result<(), String> {
    match APT_SELECTION_FIELDS
        .iter()
        .find(|field| table.contains_key(**field))
    {
        Some(field) => Err(format!(
            "repository {id}: `{field}` is not supported for apt yet; {what}"
        )),
        None => Ok(()),
    }
}

/// The message for an apt repository's unsupported selection field.
const APT_SELECTION_WHAT: &str = "phase 2b mirrors suites in full or from pins";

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
    refuse_apt_selection(id, &table, APT_SELECTION_WHAT)?;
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
    refuse_apt_selection(id, &table, APT_SELECTION_WHAT)?;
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
///
/// # Errors
/// Returns the message when `url` is not an `https://` URL with a host
/// and a path.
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
#[must_use]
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

/// The selection fields a popularity view brings, refused by name in an
/// apt repository (DESIGN §11.3); a cargo repository takes them.
const APT_SELECTION_FIELDS: [&str; 5] = ["roots", "budget", "versions", "stick", "exclude"];

/// A `cargo` repository without `from` (phase 2a; DESIGN §7.3, §10): its
/// own upstream, and a view of it.
///
/// The popularity and full-mode fields are taken out first, so the rest is
/// parsed strictly.
fn cargo_own(id: &str, mut table: toml::Table) -> Result<(CargoUpstream, CargoRepository), String> {
    let popularity = popularity_fields(id, &mut table)?;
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
        popularity,
    )?;
    Ok((upstream, view))
}

/// A `cargo` repository with `from`: a view of `upstream`.
fn cargo_from(
    id: &str,
    upstream: &CargoUpstream,
    mut table: toml::Table,
) -> Result<CargoRepository, String> {
    let popularity = popularity_fields(id, &mut table)?;
    let fields: CargoViewFields = toml::Value::Table(table)
        .try_into()
        .map_err(|error| format!("repository {id}: {error}"))?;
    cargo_view(id, upstream, &fields, popularity)
}

/// The popularity roots, budget and stickiness of a cargo view, for
/// `agm config show`: one indented line each, the defaults spelled out.
fn show_popularity(cargo: &CargoRepository) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    if let Some(view) = &cargo.popularity {
        let roots: Vec<String> = view
            .roots
            .iter()
            .map(|from| {
                let rank = match from.rank {
                    Rank::Recent => "recent",
                    Rank::AllTime => "all-time",
                };
                format!("top {} by {rank} downloads", from.top)
            })
            .collect();
        let _ = writeln!(text, "  roots: {}", roots.join(", "));
        let _ = writeln!(text, "  versions: {}", show_policy(view.versions));
        if !view.exclude.is_empty() {
            let _ = writeln!(text, "  never a root: {}", view.exclude.join(", "));
        }
    }
    let budget = cargo
        .budget
        .map_or("none".to_string(), |bytes| format!("{bytes} bytes"));
    let _ = writeln!(
        text,
        "  budget: {budget}; stick: {} new snapshots",
        cargo.stick
    );
    text
}

/// A version policy, for `agm config show`.
fn show_policy(policy: VersionPolicy) -> String {
    match policy {
        VersionPolicy::Latest => "latest".to_string(),
        VersionPolicy::LatestPerMajor { max } => format!(
            "latest-per-major, {}",
            max.map_or("every line".to_string(), |max| format!("max {max}"))
        ),
        VersionPolicy::LatestN(n) => format!("latest-n, n {n}"),
        VersionPolicy::CoverRecent {
            numerator,
            denominator,
            max,
        } => format!(
            "cover-recent {}‰ of recent downloads, {}",
            numerator * 1000 / denominator.max(1),
            max.map_or("no max".to_string(), |max| format!("max {max}"))
        ),
    }
}

/// The popularity and full-mode fields of a cargo view, as parsed (E5, E7).
struct PopularityFields {
    view: Option<PopularityView>,
    budget: Option<u64>,
    stick: u32,
    full: bool,
}

/// The fields that select, which a full cargo view refuses: it has
/// everything (E7).
const SELECTING_FIELDS: [&str; 9] = [
    "pins",
    "hold",
    "lockfiles",
    "dev_deps",
    "roots",
    "versions",
    "exclude",
    "budget",
    "stick",
];

/// The most roots one ranking may name.
const MAX_TOP: u32 = 1_000_000;

/// The most new snapshots `stick` may count.
const MAX_STICK: u32 = 10_000;

/// Take the popularity and full-mode fields out of a cargo view's `table`
/// and check them (DESIGN §6, §10; E5, E7): `mode`, `roots`, `versions`,
/// `exclude`, `budget` and `stick`. `versions` and `exclude` act on roots,
/// so they need `roots`.
fn popularity_fields(id: &str, table: &mut toml::Table) -> Result<PopularityFields, String> {
    let full = match table.remove("mode") {
        None => false,
        Some(toml::Value::String(mode)) if mode == "subset" => false,
        Some(toml::Value::String(mode)) if mode == "full" => true,
        Some(_) => {
            return Err(format!(
                "repository {id}: a cargo `mode` is \"subset\" (the default) or \"full\""
            ));
        }
    };
    if full
        && let Some(field) = SELECTING_FIELDS
            .iter()
            .find(|field| table.contains_key(**field))
    {
        return Err(format!(
            "repository {id}: mode \"full\" mirrors every version; `{field}` selects, so it does \
             not go with it"
        ));
    }
    let roots = table
        .remove("roots")
        .map(|value| roots(id, value))
        .transpose()?;
    let versions = table
        .remove("versions")
        .map(|value| versions(id, value))
        .transpose()?;
    let exclude = table
        .remove("exclude")
        .map(|value| exclude(id, value))
        .transpose()?;
    let budget = match table.remove("budget") {
        None => None,
        Some(toml::Value::String(text)) => {
            Some(size(&text).map_err(|error| format!("repository {id}: budget: {error}"))?)
        }
        Some(_) => {
            return Err(format!(
                "repository {id}: `budget` is a size, such as \"150GiB\""
            ));
        }
    };
    let stick = stick(id, table)?;
    let view = match roots {
        Some(roots) => Some(PopularityView {
            roots,
            versions: versions.unwrap_or(VersionPolicy::POPULAR),
            exclude: exclude.unwrap_or_default(),
        }),
        None if versions.is_some() => {
            return Err(format!(
                "repository {id}: `versions` is the policy of popularity roots, and there is no \
                 `roots`"
            ));
        }
        None if exclude.is_some() => {
            return Err(format!(
                "repository {id}: `exclude` filters popularity roots, and there is no `roots`"
            ));
        }
        None => None,
    };
    Ok(PopularityFields {
        view,
        budget,
        stick,
        full,
    })
}

/// `stick`, taken out of `table`: a count of new snapshots (decision 40),
/// [`DEFAULT_STICK`] when absent.
fn stick(id: &str, table: &mut toml::Table) -> Result<u32, String> {
    match table.remove("stick") {
        None => Ok(DEFAULT_STICK),
        Some(toml::Value::Integer(count)) => u32::try_from(count)
            .ok()
            .filter(|count| *count <= MAX_STICK)
            .ok_or_else(|| {
                format!("repository {id}: `stick` is a count of new snapshots, 0 to {MAX_STICK}")
            }),
        Some(_) => Err(format!(
            "repository {id}: `stick` is a count of new snapshots, such as 26"
        )),
    }
}

/// `roots`: an array of `{ rank, top }`, each ranking at most once.
fn roots(id: &str, value: toml::Value) -> Result<Vec<RootsFrom>, String> {
    let toml::Value::Array(entries) = value else {
        return Err(format!(
            "repository {id}: `roots` is a list, such as [{{ rank = \"recent\", top = 5000 }}]"
        ));
    };
    if entries.is_empty() {
        return Err(format!(
            "repository {id}: `roots` is empty; leave it out for a view without popularity roots"
        ));
    }
    let mut roots: Vec<RootsFrom> = Vec::with_capacity(entries.len());
    for entry in entries {
        let toml::Value::Table(mut entry) = entry else {
            return Err(format!(
                "repository {id}: a `roots` entry is a table, such as {{ rank = \"recent\" }}"
            ));
        };
        let rank = match entry.remove("rank") {
            Some(toml::Value::String(rank)) if rank == "recent" => Rank::Recent,
            Some(toml::Value::String(rank)) if rank == "all-time" => Rank::AllTime,
            _ => {
                return Err(format!(
                    "repository {id}: a `roots` entry's `rank` is \"recent\" or \"all-time\""
                ));
            }
        };
        let top = match entry.remove("top") {
            None => DEFAULT_TOP,
            Some(toml::Value::Integer(top)) => u32::try_from(top)
                .ok()
                .filter(|top| (1..=MAX_TOP).contains(top))
                .ok_or_else(|| {
                    format!("repository {id}: `roots`: `top` is a count, 1 to {MAX_TOP}")
                })?,
            Some(_) => return Err(format!("repository {id}: `roots`: `top` is a count")),
        };
        if let Some(key) = entry.keys().next() {
            return Err(format!(
                "repository {id}: `roots`: unknown field {key:?}; an entry takes `rank` and `top`"
            ));
        }
        if roots.iter().any(|seen| seen.rank == rank) {
            return Err(format!("repository {id}: `roots` names one ranking twice"));
        }
        roots.push(RootsFrom { rank, top });
    }
    Ok(roots)
}

/// `versions`: `{ policy, max, n, threshold }`, each field only with the
/// policy that takes it (DESIGN §6.1).
fn versions(id: &str, value: toml::Value) -> Result<VersionPolicy, String> {
    let toml::Value::Table(mut table) = value else {
        return Err(format!(
            "repository {id}: `versions` is a table, such as {{ policy = \"cover-recent\" }}"
        ));
    };
    let count = |table: &mut toml::Table, field: &str| -> Result<Option<u32>, String> {
        match table.remove(field) {
            None => Ok(None),
            Some(toml::Value::Integer(count)) => u32::try_from(count)
                .ok()
                .filter(|count| *count >= 1)
                .map(Some)
                .ok_or_else(|| format!("repository {id}: versions: `{field}` is 1 or more")),
            Some(_) => Err(format!("repository {id}: versions: `{field}` is a count")),
        }
    };
    let Some(toml::Value::String(policy)) = table.remove("policy") else {
        return Err(format!(
            "repository {id}: versions: `policy` is one of \"latest\", \"latest-per-major\", \
                 \"latest-n\", \"cover-recent\""
        ));
    };
    let policy = match policy.as_str() {
        "latest" => VersionPolicy::Latest,
        "latest-per-major" => VersionPolicy::LatestPerMajor {
            max: count(&mut table, "max")?,
        },
        "latest-n" => VersionPolicy::LatestN(count(&mut table, "n")?.ok_or_else(|| {
            format!("repository {id}: versions: \"latest-n\" takes `n`, how many")
        })?),
        "cover-recent" => {
            let per_mille = match table.remove("threshold") {
                None => 800,
                Some(value) => threshold(id, &value)?,
            };
            VersionPolicy::CoverRecent {
                numerator: per_mille,
                denominator: 1000,
                max: count(&mut table, "max")?,
            }
        }
        other => {
            return Err(format!(
                "repository {id}: versions: unknown policy {other:?}; one of \"latest\", \
                 \"latest-per-major\", \"latest-n\", \"cover-recent\""
            ));
        }
    };
    if let Some(key) = table.keys().next() {
        return Err(format!(
            "repository {id}: versions: {key:?} does not go with policy {policy:?}",
            policy = policy_name(policy)
        ));
    }
    Ok(policy)
}

/// A policy's name in `agm.toml`.
fn policy_name(policy: VersionPolicy) -> &'static str {
    match policy {
        VersionPolicy::Latest => "latest",
        VersionPolicy::LatestPerMajor { .. } => "latest-per-major",
        VersionPolicy::LatestN(_) => "latest-n",
        VersionPolicy::CoverRecent { .. } => "cover-recent",
    }
}

/// A `cover-recent` threshold: a share above 0 and at most 1, with at most
/// three decimals, in thousandths.
fn threshold(id: &str, value: &toml::Value) -> Result<u64, String> {
    let wrong = || {
        format!(
            "repository {id}: versions: `threshold` is a share above 0 and at most 1, with at \
             most three decimals, such as 0.8"
        )
    };
    let share = match value {
        toml::Value::Float(share) => *share,
        toml::Value::Integer(1) => 1.0,
        _ => return Err(wrong()),
    };
    if !(share > 0.0 && share <= 1.0) {
        return Err(wrong());
    }
    let thousandths = (share * 1000.0).round();
    if (share * 1000.0 - thousandths).abs() > 1e-6 {
        return Err(wrong());
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a whole number from 1 to 1000, checked above"
    )]
    Ok(thousandths as u64)
}

/// `exclude`: crate name patterns, with `*`, `?` and `[...]`.
fn exclude(id: &str, value: toml::Value) -> Result<Vec<String>, String> {
    let toml::Value::Array(entries) = value else {
        return Err(format!(
            "repository {id}: `exclude` is a list of name patterns, such as [\"windows-*\"]"
        ));
    };
    let mut patterns = Vec::with_capacity(entries.len());
    for entry in entries {
        let toml::Value::String(pattern) = entry else {
            return Err(format!(
                "repository {id}: an `exclude` entry is a name pattern"
            ));
        };
        let plain = !pattern.is_empty()
            && pattern
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_*?[]!".contains(&byte));
        let closed = pattern.matches('[').count() == pattern.matches(']').count()
            && pattern.split('[').skip(1).all(|after| after.contains(']'));
        if !plain || !closed {
            return Err(format!(
                "repository {id}: exclude entry {pattern:?} is not a name pattern (letters, \
                 digits, -, _, *, ?, [...])"
            ));
        }
        patterns.push(pattern);
    }
    Ok(patterns)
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
    popularity: PopularityFields,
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
        .map(|glob| lockfile_glob(id, "lockfiles", glob))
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
        popularity: popularity.view,
        budget: popularity.budget,
        stick: popularity.stick,
        full: popularity.full,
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

/// A `lockfiles` entry of a `cargo` repository, or a `requirements` entry
/// of a `pypi` one (`field`): a glob relative to the online directory.
///
/// The operator's lockfiles are files placed in the online directory by
/// hand (DESIGN §10), so an absolute path or one that leaves the directory
/// is refused. The syntax is a plain glob: `*`, `?` and `[...]`, with `/`
/// between segments, which is all the expansion needs.
fn lockfile_glob(id: &str, field: &str, glob: &str) -> Result<String, String> {
    if glob.is_empty() {
        return Err(format!("repository {id}: a {field} entry is empty"));
    }
    if glob.starts_with('/') {
        return Err(format!(
            "repository {id}: {field} entry {glob:?} is absolute; {field} are relative to the \
             online directory"
        ));
    }
    if glob.split('/').any(|component| component == "..") {
        return Err(format!(
            "repository {id}: {field} entry {glob:?} leaves the online directory"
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
            "repository {id}: {field} entry {glob:?} is not a plain glob (*, ?, [...], /)"
        ));
    }
    // A `[...]` set must be closed, so a typo is refused here rather than
    // matching nothing when the glob is expanded (A5).
    let mut open = false;
    for byte in glob.bytes() {
        match byte {
            b'[' if open => {
                return Err(format!(
                    "repository {id}: {field} entry {glob:?} nests a character set"
                ));
            }
            b'[' => open = true,
            b']' if !open => {
                return Err(format!(
                    "repository {id}: {field} entry {glob:?} closes a set that never opened"
                ));
            }
            b']' => open = false,
            _ => {}
        }
    }
    if open {
        return Err(format!(
            "repository {id}: {field} entry {glob:?} has an unterminated set"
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

/// Whether a tag or asset glob is bounded, closed and cannot name a path
/// segment the snapshot format refuses. Matching itself is `crate::glob`.
fn release_glob(id: &str, pattern: &str, what: &str) -> Result<(), String> {
    let closed = {
        let mut open = false;
        let mut valid = true;
        for byte in pattern.bytes() {
            match byte {
                b'[' if open => valid = false,
                b'[' => open = true,
                b']' if !open => valid = false,
                b']' => open = false,
                _ => {}
            }
        }
        valid && !open
    };
    let plain = !pattern.is_empty()
        && pattern.is_ascii()
        && !pattern.starts_with(".agm-")
        && !pattern.contains(['/', '%', '#', ' '])
        && !pattern.bytes().any(|byte| byte.is_ascii_control());
    if !plain || !closed {
        return Err(format!(
            "repository {id}: {what} {pattern:?} is not a safe, closed glob"
        ));
    }
    Ok(())
}

/// One tag selector, with `latest-n` taking either `:N` or the sibling `n`.
fn tag_selector(id: &str, text: &str, n: Option<u32>) -> Result<TagSelector, String> {
    let count = |value: u32| {
        (value > 0)
            .then_some(value)
            .ok_or_else(|| format!("repository {id}: `latest-n` needs a count of at least 1"))
    };
    if text == "latest" {
        if n.is_some() {
            return Err(format!("repository {id}: `n` goes only with `latest-n`"));
        }
        return Ok(TagSelector::Latest);
    }
    if text == "latest-n" {
        return Ok(TagSelector::LatestN(count(n.ok_or_else(|| {
            format!("repository {id}: `latest-n` needs `n` or the form `latest-n:N`")
        })?)?));
    }
    if let Some(value) = text.strip_prefix("latest-n:") {
        if n.is_some() {
            return Err(format!(
                "repository {id}: use either `latest-n:N` or `n`, not both"
            ));
        }
        let value = value
            .parse::<u32>()
            .map_err(|_| format!("repository {id}: `latest-n:N` needs a positive integer"))?;
        return Ok(TagSelector::LatestN(count(value)?));
    }
    if n.is_some() {
        return Err(format!("repository {id}: `n` goes only with `latest-n`"));
    }
    if text.contains(['*', '?', '[', ']']) {
        release_glob(id, text, "tag glob")?;
        return Ok(TagSelector::Glob(text.to_string()));
    }
    if !agm_src_ghrel::is_valid_tag(text) {
        return Err(format!(
            "repository {id}: explicit tag {text:?} is not a safe snapshot path segment"
        ));
    }
    Ok(TagSelector::Exact(text.to_string()))
}

/// Parse a `github-release` repository and apply its defaults (F2).
fn github_release(id: &str, table: toml::Table) -> Result<GithubReleaseRepository, String> {
    let fields: GithubReleaseFields = toml::Value::Table(table)
        .try_into()
        .map_err(|error| format!("repository {id}: {error}"))?;
    if fields.assets.is_empty() {
        return Err(format!("repository {id}: `assets` names no repositories"));
    }
    let mut assets = BTreeMap::new();
    for (name, fields) in fields.assets {
        let repo = agm_src_ghrel::parse_repo(&name)
            .map_err(|error| format!("repository {id}: assets.{name}: {error}"))?;
        let tags = match fields.tags {
            None => vec![TagSelector::Latest],
            Some(TagsInput::One(tag)) => {
                vec![tag_selector(id, &tag, fields.n)?]
            }
            Some(TagsInput::Many(tags)) => {
                if tags.is_empty() {
                    return Err(format!("repository {id}: assets.{name}.tags is empty"));
                }
                if fields.n.is_some() && tags.len() != 1 {
                    return Err(format!(
                        "repository {id}: assets.{name}.n needs one `latest-n` selector"
                    ));
                }
                tags.iter()
                    .map(|tag| tag_selector(id, tag, fields.n))
                    .collect::<Result<Vec<_>, _>>()?
            }
        };
        let files = fields.files.unwrap_or_else(|| vec!["*".to_string()]);
        if files.is_empty() {
            return Err(format!("repository {id}: assets.{name}.files is empty"));
        }
        for pattern in &files {
            release_glob(id, pattern, "asset glob")?;
        }
        let key = format!("{}/{}", repo.owner, repo.name);
        if assets.contains_key(&key) {
            return Err(format!(
                "repository {id}: asset key {name:?} duplicates normalized repository {key:?}"
            ));
        }
        assets.insert(key, GithubAssets { repo, tags, files });
    }
    Ok(GithubReleaseRepository {
        id: id.to_string(),
        assets,
    })
}

/// The most Pythons and triples a `uv` repository names.
const MAX_UV_ITEMS: usize = 64;

/// Parse a `uv` repository (H8).
fn uv(id: &str, table: toml::Table) -> Result<UvRepository, String> {
    let fields: UvFields = toml::Value::Table(table)
        .try_into()
        .map_err(|error| format!("repository {id}: {error}"))?;
    let versions = match fields.versions {
        None => vec![TagSelector::Latest],
        Some(TagsInput::One(tag)) => vec![tag_selector(id, &tag, None)?],
        Some(TagsInput::Many(tags)) if tags.is_empty() => {
            return Err(format!("repository {id}: `versions` is empty"));
        }
        Some(TagsInput::Many(tags)) => tags
            .iter()
            .map(|tag| tag_selector(id, tag, None))
            .collect::<Result<Vec<_>, _>>()?,
    };
    if fields.pythons.is_empty() || fields.triples.is_empty() {
        return Err(format!(
            "repository {id}: `pythons` and `triples` name at least one each"
        ));
    }
    if fields.pythons.len() > MAX_UV_ITEMS || fields.triples.len() > MAX_UV_ITEMS {
        return Err(format!(
            "repository {id}: at most {MAX_UV_ITEMS} pythons and {MAX_UV_ITEMS} triples"
        ));
    }
    let mut pythons = fields
        .pythons
        .iter()
        .map(|text| {
            text.parse()
                .map_err(|error| format!("repository {id}: pythons: {error}"))
        })
        .collect::<Result<Vec<agm_src_uv::PythonSpec>, _>>()?;
    pythons.sort();
    pythons.dedup();
    let mut triples = BTreeSet::new();
    for triple in fields.triples {
        if !agm_src_uv::is_known_triple(&triple) {
            return Err(format!(
                "repository {id}: triples: {triple:?} is not one uv's Python builds are mirrored for"
            ));
        }
        triples.insert(triple);
    }
    Ok(UvRepository {
        id: id.to_string(),
        versions,
        pythons,
        triples: triples.into_iter().collect(),
    })
}

/// Parse an `http` repository.
fn http(id: &str, table: toml::Table) -> Result<HttpRepository, String> {
    let fields: HttpFields = toml::Value::Table(table)
        .try_into()
        .map_err(|error| format!("repository {id}: {error}"))?;
    for url in &fields.urls {
        check_url(url).map_err(|error| format!("repository {id}: {error}"))?;
    }
    Ok(HttpRepository {
        id: id.to_string(),
        urls: fields.urls,
    })
}

/// Parse a `git` repository (G2).
fn git(id: &str, table: toml::Table) -> Result<GitRepository, String> {
    let fields: GitFields = toml::Value::Table(table)
        .try_into()
        .map_err(|error| format!("repository {id}: {error}"))?;
    if fields.repos.is_empty() || fields.repos.len() > MAX_GIT_REPOS {
        return Err(format!(
            "repository {id}: `repos` must contain 1 to {MAX_GIT_REPOS} git repos"
        ));
    }
    // The forges ignore case, and so would a case-insensitive disk.
    let mut seen = BTreeSet::new();
    for repo in &fields.repos {
        if !agm_core::refs::is_repo(repo) {
            return Err(format!(
                "repository {id}: {repo:?} is not a git repo: write `github.com/owner/name`, \
                 without `https://` and without `.git`"
            ));
        }
        if !seen.insert(repo.to_ascii_lowercase()) {
            return Err(format!("repository {id}: {repo:?} is named twice"));
        }
    }
    let mut repos = fields.repos;
    repos.sort();
    let servers: BTreeSet<String> = fields.lfs_servers.iter().cloned().collect();
    if servers.len() < fields.lfs_servers.len() || servers.len() > MAX_LFS_SERVERS {
        return Err(format!(
            "repository {id}: `lfs_servers` must contain at most {MAX_LFS_SERVERS} distinct hosts"
        ));
    }
    if let Some(host) = servers.iter().find(|host| !agm_src_git::lfs::is_host(host)) {
        return Err(format!(
            "repository {id}: {host:?} in `lfs_servers` is not a host name, such as `lfs.example.org`"
        ));
    }
    let lfs = match fields.lfs {
        LfsField::One(default) => LfsPolicies {
            default,
            repos: BTreeMap::new(),
            servers,
        },
        LfsField::Each(mut each) => {
            let default = each.remove("default").unwrap_or_default();
            if let Some(repo) = each.keys().find(|repo| !repos.contains(repo)) {
                return Err(format!(
                    "repository {id}: `lfs` names {repo:?}, which is not in `repos`"
                ));
            }
            LfsPolicies {
                default,
                repos: each,
                servers,
            }
        }
    };
    Ok(GitRepository {
        id: id.to_string(),
        repos,
        lfs,
    })
}

/// The kinds a configuration has at most one repository of: rustup and
/// pypi, whose roots always overlap.
fn single_repositories(repositories: &BTreeMap<String, Repository>) -> Result<(), String> {
    let rustups: Vec<&str> = repositories
        .values()
        .filter_map(Repository::rustup)
        .map(|repository| repository.id.as_str())
        .collect();
    if rustups.len() > 1 {
        return Err(format!(
            "exactly one online rustup repository is allowed; found {}",
            rustups.join(", ")
        ));
    }
    let pypis: Vec<&str> = repositories
        .values()
        .filter_map(Repository::pypi)
        .map(|repository| repository.id.as_str())
        .collect();
    if pypis.len() > 1 {
        return Err(format!(
            "at most one pypi repository is allowed; found {}",
            pypis.join(", ")
        ));
    }
    // One installer at `astral.sh/uv/install.sh`.
    let uvs: Vec<&str> = repositories
        .values()
        .filter_map(Repository::uv)
        .map(|repository| repository.id.as_str())
        .collect();
    if uvs.len() > 1 {
        return Err(format!(
            "at most one uv repository is allowed; found {}",
            uvs.join(", ")
        ));
    }
    Ok(())
}

/// The `extras` of a `pypi` repository: `default` is `"all"` (the
/// default) or `"none"`; `deny` replaces the default deny-list.
fn pypi_extras(
    id: &str,
    fields: Option<PypiExtrasFields>,
) -> Result<agm_src_pypi::ExtrasPolicy, String> {
    let mut policy = agm_src_pypi::ExtrasPolicy::default();
    let Some(fields) = fields else {
        return Ok(policy);
    };
    match fields.default.as_deref() {
        None | Some("all") => {}
        Some("none") => policy.all = false,
        Some(other) => {
            return Err(format!(
                "repository {id}: extras default {other:?} is not \"all\" or \"none\""
            ));
        }
    }
    if let Some(deny) = fields.deny {
        policy.deny = deny
            .iter()
            .map(|extra| {
                agm_src_pypi::normalize_name(extra)
                    .map_err(|error| format!("repository {id}: extras deny {error}"))
            })
            .collect::<Result<_, _>>()?;
    }
    Ok(policy)
}

/// Parse a `pypi` repository (H4).
fn pypi(id: &str, mut table: toml::Table) -> Result<PypiRepository, String> {
    let (popularity, budget) = pypi_popularity(id, &mut table)?;
    let stick = stick(id, &mut table)?;
    let fields: PypiFields = toml::Value::Table(table)
        .try_into()
        .map_err(|error| format!("repository {id}: {error}"))?;
    let mut targets = BTreeSet::new();
    for entry in &fields.targets {
        if entry.python.is_empty() || entry.platform.is_empty() {
            return Err(format!(
                "repository {id}: each of `targets` needs a `python` and a `platform`"
            ));
        }
        for platform in &entry.platform {
            let platform: agm_src_pypi::Platform = platform
                .parse()
                .map_err(|error| format!("repository {id}: {error}"))?;
            for python in &entry.python {
                let target = agm_src_pypi::Target::new(python, platform)
                    .map_err(|error| format!("repository {id}: {error}"))?;
                if !targets.insert(target) {
                    return Err(format!(
                        "repository {id}: `targets` names Python {python} on a platform twice"
                    ));
                }
            }
        }
    }
    if targets.is_empty() || targets.len() > MAX_PYPI_TARGETS {
        return Err(format!(
            "repository {id}: `targets` must give 1 to {MAX_PYPI_TARGETS} targets"
        ));
    }
    if fields.requirements.is_empty() && fields.pins.is_empty() && popularity.is_none() {
        return Err(format!(
            "repository {id}: give `requirements`, `pins` or `roots`"
        ));
    }
    let requirements = fields
        .requirements
        .iter()
        .map(|glob| lockfile_glob(id, "requirements", glob))
        .collect::<Result<Vec<_>, _>>()?;
    let mut pins = Vec::with_capacity(fields.pins.len());
    for pin in &fields.pins {
        let requirement: agm_src_pypi::Requirement = pin
            .parse()
            .map_err(|error| format!("repository {id}: pin {error}"))?;
        if matches!(
            requirement.version_or_url,
            agm_src_pypi::VersionOrUrl::Url(_)
        ) {
            return Err(format!(
                "repository {id}: pin {pin:?} is a URL, which is not mirrored"
            ));
        }
        pins.push(requirement);
    }
    Ok(PypiRepository {
        id: id.to_string(),
        targets: targets.into_iter().collect(),
        requirements,
        pins,
        extras: pypi_extras(id, fields.extras)?,
        popularity,
        budget,
        stick,
        drop: pypi_dropped(id, &fields.drop)?,
    })
}

/// The `drop` list of a `pypi` repository: project names, normalized,
/// each once.
fn pypi_dropped(id: &str, names: &[String]) -> Result<Vec<String>, String> {
    let mut seen = BTreeSet::new();
    for name in names {
        let normalized = agm_src_pypi::normalize_name(name)
            .map_err(|_| format!("repository {id}: drop entry {name:?} is not a project name"))?;
        if !seen.insert(normalized) {
            return Err(format!("repository {id}: drop names {name:?} twice"));
        }
    }
    Ok(seen.into_iter().collect())
}

/// The popularity fields of a `pypi` repository (H10): `roots`, one entry
/// of rank `recent`, the list's 30 days; `versions` without
/// `cover-recent`, as the list has no per-version downloads; `exclude`;
/// and `budget`, which bounds popularity roots.
fn pypi_popularity(
    id: &str,
    table: &mut toml::Table,
) -> Result<(Option<PypiPopularity>, Option<u64>), String> {
    let roots = table
        .remove("roots")
        .map(|value| roots(id, value))
        .transpose()?;
    let versions = table
        .remove("versions")
        .map(|value| versions(id, value))
        .transpose()?;
    let exclude = table
        .remove("exclude")
        .map(|value| exclude(id, value))
        .transpose()?;
    let budget = match table.remove("budget") {
        None => None,
        Some(toml::Value::String(text)) => {
            Some(size(&text).map_err(|error| format!("repository {id}: budget: {error}"))?)
        }
        Some(_) => {
            return Err(format!(
                "repository {id}: `budget` is a size, such as \"200GiB\""
            ));
        }
    };
    let Some(roots) = roots else {
        if versions.is_some() || exclude.is_some() || budget.is_some() {
            return Err(format!(
                "repository {id}: `versions`, `exclude` and `budget` go with popularity \
                 `roots`, and there is none"
            ));
        }
        return Ok((None, None));
    };
    let top = match roots.as_slice() {
        [
            RootsFrom {
                rank: Rank::Recent,
                top,
            },
        ] => *top,
        _ => {
            return Err(format!(
                "repository {id}: PyPI's list ranks by 30-day downloads alone: `roots` is \
                 [{{ rank = \"recent\", top = N }}]"
            ));
        }
    };
    let versions = versions.unwrap_or(VersionPolicy::NAMED);
    if matches!(versions, VersionPolicy::CoverRecent { .. }) {
        return Err(format!(
            "repository {id}: versions: \"cover-recent\" needs per-version downloads, which \
             PyPI's list does not give; use \"latest\", \"latest-n\" or \"latest-per-major\""
        ));
    }
    Ok((
        Some(PypiPopularity {
            top,
            versions,
            exclude: exclude.unwrap_or_default(),
        }),
        budget,
    ))
}

/// Check a configured list's bound and distinctness before typed parsing.
fn rustup_names(id: &str, field: &str, names: &[String], required: bool) -> Result<(), String> {
    if names.len() > MAX_RUSTUP_NAMES || (required && names.is_empty()) {
        let expected = if required {
            format!("1 to {MAX_RUSTUP_NAMES}")
        } else {
            format!("at most {MAX_RUSTUP_NAMES}")
        };
        return Err(format!(
            "repository {id}: `{field}` must contain {expected} names"
        ));
    }
    let distinct: BTreeSet<&str> = names.iter().map(String::as_str).collect();
    if distinct.len() != names.len() {
        return Err(format!(
            "repository {id}: `{field}` contains a duplicate name"
        ));
    }
    Ok(())
}

/// Parse one string or inline latest-N toolchain selector.
fn rustup_toolchain(
    id: &str,
    input: RustupToolchainField,
) -> Result<agm_src_rustup::Toolchain, String> {
    match input {
        RustupToolchainField::Name(name) => agm_src_rustup::parse_toolchain(&name)
            .map_err(|error| format!("repository {id}: toolchain {name:?}: {error}")),
        RustupToolchainField::LatestN(mut table) => {
            let invalid = || {
                format!(
                    "repository {id}: an inline toolchain needs exactly one stable, beta or nightly channel set to \"latest-n\", plus positive `n`"
                )
            };
            if table.len() != 2 {
                return Err(invalid());
            }
            let n = table
                .remove("n")
                .and_then(|value| value.as_integer())
                .filter(|n| *n > 0 && *n <= MAX_RUSTUP_LATEST_N)
                .ok_or_else(invalid)?;
            let channels: Vec<&str> = table.keys().map(String::as_str).collect();
            if channels.len() != 1
                || !matches!(channels[0], "stable" | "beta" | "nightly")
                || table[channels[0]].as_str() != Some("latest-n")
            {
                return Err(invalid());
            }
            let channel = channels[0].parse().map_err(|_| invalid())?;
            let n = usize::try_from(n).map_err(|_| invalid())?;
            agm_src_rustup::Toolchain::latest_n(channel, n)
                .map_err(|error| format!("repository {id}: {error}"))
        }
    }
}

/// Parse an independent `rustup` repository and apply its defaults (F3).
fn rustup(id: &str, table: toml::Table) -> Result<RustupRepository, String> {
    let fields: RustupFields = toml::Value::Table(table)
        .try_into()
        .map_err(|error| format!("repository {id}: {error}"))?;
    if fields.toolchains.is_empty() || fields.toolchains.len() > MAX_RUSTUP_NAMES {
        return Err(format!(
            "repository {id}: `toolchains` must contain 1 to {MAX_RUSTUP_NAMES} selectors"
        ));
    }
    let mut toolchains = Vec::with_capacity(fields.toolchains.len());
    for input in fields.toolchains {
        let toolchain = rustup_toolchain(id, input)?;
        if toolchains.contains(&toolchain) {
            return Err(format!(
                "repository {id}: `toolchains` contains a duplicate selector"
            ));
        }
        toolchains.push(toolchain);
    }
    rustup_names(id, "hosts", &fields.hosts, true)?;
    let targets = fields.targets.unwrap_or_default();
    let components = fields.components.unwrap_or_default();
    rustup_names(id, "targets", &targets, false)?;
    rustup_names(id, "components", &components, false)?;
    let profile = fields
        .profile
        .as_deref()
        .unwrap_or("default")
        .parse()
        .map_err(|error: agm_src_rustup::Error| format!("repository {id}: {error}"))?;
    let format_names = fields.formats.unwrap_or_else(|| vec!["xz".to_string()]);
    if format_names.is_empty() || format_names.len() > 2 {
        return Err(format!(
            "repository {id}: `formats` must contain xz, gz, or both"
        ));
    }
    let mut formats = Vec::with_capacity(format_names.len());
    for name in format_names {
        let format = name
            .parse()
            .map_err(|error: agm_src_rustup::Error| format!("repository {id}: {error}"))?;
        if formats.contains(&format) {
            return Err(format!(
                "repository {id}: `formats` contains duplicate {name:?}"
            ));
        }
        formats.push(format);
    }
    let repository = RustupRepository {
        id: id.to_string(),
        toolchains,
        hosts: fields.hosts,
        targets,
        profile,
        components,
        formats,
    };
    repository
        .component_selection()
        .map_err(|error| format!("repository {id}: {error}"))?;
    Ok(repository)
}

/// The configuration spelling of one toolchain selector, for `config show`.
fn show_rustup_toolchain(toolchain: &agm_src_rustup::Toolchain) -> String {
    use agm_src_rustup::Toolchain;
    match toolchain {
        Toolchain::ExplicitVersion(version) => version.clone(),
        Toolchain::Dated(dated) => format!("{}-{}", dated.channel, dated.date),
        Toolchain::Tracking(channel) => channel.to_string(),
        Toolchain::LatestN(latest) => {
            format!("{{ {} = \"latest-n\", n = {} }}", latest.channel, latest.n)
        }
    }
}

/// The `config show` line of the pypi repository.
fn show_pypi(repository: &PypiRepository) -> String {
    use std::fmt::Write as _;
    let mut text = format!(
        "repository {} (pypi), {} targets, requirements [{}], pins [{}]\n",
        repository.id,
        repository.targets.len(),
        repository.requirements.join(", "),
        repository
            .pins
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    );
    if let Some(view) = &repository.popularity {
        let _ = writeln!(text, "  roots: top {} by 30-day downloads", view.top);
        let _ = writeln!(text, "  versions: {}", show_policy(view.versions));
        if !view.exclude.is_empty() {
            let _ = writeln!(text, "  never a root: {}", view.exclude.join(", "));
        }
        let budget = repository
            .budget
            .map_or("none".to_string(), |bytes| format!("{bytes} bytes"));
        let _ = writeln!(text, "  budget: {budget}");
    }
    let _ = writeln!(text, "  stick: {} new snapshots", repository.stick);
    if !repository.drop.is_empty() {
        let _ = writeln!(text, "  never selected: {}", repository.drop.join(", "));
    }
    text
}

/// What `agm config show` prints of a `uv` repository.
fn show_uv(repository: &UvRepository) -> String {
    let versions: Vec<String> = repository
        .versions
        .iter()
        .map(|tag| match tag {
            TagSelector::Latest => "latest".to_string(),
            TagSelector::LatestN(n) => format!("latest-n:{n}"),
            TagSelector::Exact(text) | TagSelector::Glob(text) => text.clone(),
        })
        .collect();
    let pythons: Vec<String> = repository.pythons.iter().map(ToString::to_string).collect();
    format!(
        "repository {} (uv), versions [{}], pythons [{}], triples [{}]\n",
        repository.id,
        versions.join(", "),
        pythons.join(", "),
        repository.triples.join(", ")
    )
}

/// What `agm config show` prints of a rustup repository.
fn show_rustup(repository: &RustupRepository) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    let toolchains = repository
        .toolchains
        .iter()
        .map(show_rustup_toolchain)
        .collect::<Vec<_>>()
        .join(", ");
    let formats = repository
        .formats
        .iter()
        .map(|format| format.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let _ = writeln!(
        text,
        "repository {} (rustup), toolchains [{toolchains}]",
        repository.id
    );
    let _ = writeln!(
        text,
        "  hosts [{}]; targets [{}]; profile {}; components [{}]; formats [{formats}]",
        repository.hosts.join(", "),
        repository.targets.join(", "),
        repository.profile.as_str(),
        repository.components.join(", ")
    );
    text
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
        _ => return None,
    })
}

impl Config {
    /// Parse `agm.toml`.
    ///
    /// # Errors
    /// Returns [`Error::Config`] when the text is not valid TOML, has an
    /// unknown field, names a kind this build cannot mirror yet, or has an
    /// invalid repository id, URL or channel.
    pub fn parse(text: &str) -> Result<Self, Error> {
        Self::parse_text(text).map_err(Error::Config)
    }

    /// [`Config::parse`], with the message.
    fn parse_text(text: &str) -> Result<Self, String> {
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
                "http" => (None, Repository::Http(http(&id, table)?)),
                "cargo" => {
                    let (upstream, view) = cargo_own(&id, table)?;
                    (Some(Upstream::Cargo(upstream)), Repository::Cargo(view))
                }
                "apt" => {
                    let (upstream, view) = apt_own(&id, table)?;
                    (Some(Upstream::Apt(upstream)), Repository::Apt(view))
                }
                "github-release" => (None, Repository::GithubRelease(github_release(&id, table)?)),
                "rustup" => (None, Repository::Rustup(rustup(&id, table)?)),
                "pypi" => (None, Repository::Pypi(pypi(&id, table)?)),
                "uv" => (None, Repository::Uv(uv(&id, table)?)),
                "git" => (None, Repository::Git(git(&id, table)?)),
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
        single_repositories(&repositories)?;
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
        let max_repair = max_repair(file.feedback.as_ref())?;
        Ok(Self {
            upstreams,
            repositories,
            order,
            fetch_concurrency,
            channels: file.channel,
            history,
            max_repair,
        })
    }

    /// What `agm config show` prints: each upstream with its expanded
    /// archives and suites, then each repository with what it keeps.
    pub fn show(&self) -> String {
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
                    if cargo.full {
                        text.push_str("  mode full: every version upstream lists\n");
                    } else {
                        text.push_str(&show_popularity(cargo));
                    }
                }
                Repository::GithubRelease(github) => {
                    let _ = writeln!(
                        text,
                        "repository {id} (github-release), {} repositories",
                        github.assets.len()
                    );
                    for (name, assets) in &github.assets {
                        let _ = writeln!(
                            text,
                            "  {name}: {} tag selectors, files [{}]",
                            assets.tags.len(),
                            assets.files.join(", ")
                        );
                    }
                }
                Repository::Rustup(rustup) => {
                    text.push_str(&show_rustup(rustup));
                }
                Repository::Pypi(pypi) => text.push_str(&show_pypi(pypi)),
                Repository::Uv(uv) => text.push_str(&show_uv(uv)),
                Repository::Git(git) => {
                    let _ = writeln!(
                        text,
                        "repository {id} (git), {} repos: branches and tags",
                        git.repos.len()
                    );
                    for repo in &git.repos {
                        let _ = writeln!(text, "  {repo} (lfs: {})", git.lfs.of(repo).as_str());
                    }
                    for host in &git.lfs.servers {
                        let _ = writeln!(text, "  LFS server allowed: {host}");
                    }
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
    #[must_use]
    pub fn retention(&self) -> jiff::Span {
        self.history.retention.0
    }

    /// `[history] metadata_retention`: how long the structural blobs of
    /// a snapshot that left its history stay (default 3 years).
    #[must_use]
    pub fn metadata_retention(&self) -> jiff::Span {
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
/// Returns [`Error::Config`] when the result is out of range.
pub fn before(now: jiff::Timestamp, span: jiff::Span) -> Result<jiff::Timestamp, Error> {
    let utc = jiff::tz::TimeZone::UTC;
    utc.to_datetime(now)
        .checked_sub(span)
        .and_then(|civil| utc.to_timestamp(civil))
        .map_err(|error| Error::Config(format!("{span} before {now}: {error}")))
}

/// The instant `span` after `now`, counted in UTC calendar units.
///
/// # Errors
/// Returns [`Error::Config`] when the result is out of range.
pub fn after(now: jiff::Timestamp, span: jiff::Span) -> Result<jiff::Timestamp, Error> {
    let utc = jiff::tz::TimeZone::UTC;
    utc.to_datetime(now)
        .checked_add(span)
        .and_then(|civil| utc.to_timestamp(civil))
        .map_err(|error| Error::Config(format!("{span} after {now}: {error}")))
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

/// A byte count such as `700MiB`, `4.7GB` or `1048576`: decimal units
/// (`kB`, `MB`, `GB`, `TB`) count in powers of 1000, binary ones (`KiB`,
/// `MiB`, `GiB`, `TiB`) in powers of 1024. Media capacities are sold in
/// decimal units, so `4.7GB` is a DVD.
///
/// # Errors
/// Returns [`Error::Config`] when the text is not a positive size.
pub fn parse_size(text: &str) -> Result<u64, Error> {
    size(text).map_err(Error::Config)
}

/// [`parse_size`], with the message.
fn size(text: &str) -> Result<u64, String> {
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
        assert_eq!(size("1048576"), Ok(1_048_576));
        assert_eq!(size("700MiB"), Ok(700 << 20));
        assert_eq!(size("4.7GB"), Ok(4_700_000_000));
        assert_eq!(size("25 GB"), Ok(25_000_000_000));
        assert_eq!(size("1.5KiB"), Ok(1536));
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
    /// popularity fields).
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
        let config = Config::parse_text(CARGO).expect("parse");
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
        let config = Config::parse_text("[repository.c]\nkind = \"cargo\"\n").expect("parse");
        let cargo = config.repositories["c"]
            .cargo()
            .expect("a cargo repository");
        assert!(cargo.pins.is_empty() && cargo.hold.is_empty() && cargo.drop.is_empty());
        assert!(!cargo.dev_deps, "dev_deps defaults to false");
        assert_eq!(cargo.base_url, agm_src_cargo::DEFAULT_BASE_URL);
    }

    /// The cargo view of `fields`, parsed.
    fn cargo_view_of(fields: &str) -> Result<CargoRepository, String> {
        let text = format!("[repository.x]\nkind = \"cargo\"\n{fields}\n");
        Config::parse_text(&text).map(|config| {
            config.repositories["x"]
                .cargo()
                .expect("a cargo repository")
                .clone()
        })
    }

    #[test]
    fn a_popularity_view_of_design_10_parses() {
        let view = cargo_view_of(
            "budget = \"150GiB\"\n\
             roots = [{ rank = \"recent\", top = 5000 }, { rank = \"all-time\", top = 3000 }]\n\
             versions = { policy = \"cover-recent\", threshold = 0.9, max = 4 }\n\
             stick = 26\n\
             exclude = [\"windows-*\", \"*-sys\"]",
        )
        .expect("parse");
        assert_eq!(view.budget, Some(150 << 30));
        assert_eq!(view.stick, 26);
        assert_eq!(
            show_popularity(&view),
            "  roots: top 5000 by recent downloads, top 3000 by all-time downloads\n  \
             versions: cover-recent 900‰ of recent downloads, max 4\n  \
             never a root: windows-*, *-sys\n  \
             budget: 161061273600 bytes; stick: 26 new snapshots\n"
        );
        assert_eq!(
            view.popularity,
            Some(PopularityView {
                roots: vec![
                    RootsFrom {
                        rank: Rank::Recent,
                        top: 5000
                    },
                    RootsFrom {
                        rank: Rank::AllTime,
                        top: 3000
                    },
                ],
                versions: VersionPolicy::CoverRecent {
                    numerator: 900,
                    denominator: 1000,
                    max: Some(4),
                },
                exclude: vec!["windows-*".to_string(), "*-sys".to_string()],
            })
        );
    }

    #[test]
    fn a_popularity_view_takes_the_defaults_of_decision_42() {
        let view = cargo_view_of("roots = [{ rank = \"recent\" }]").expect("parse");
        assert_eq!(
            view.popularity,
            Some(PopularityView {
                roots: vec![RootsFrom {
                    rank: Rank::Recent,
                    top: DEFAULT_TOP
                }],
                versions: VersionPolicy::POPULAR,
                exclude: vec![],
            })
        );
        assert_eq!((view.budget, view.stick), (None, DEFAULT_STICK));
        // Without roots: no popularity, and budget and stick still apply.
        let view = cargo_view_of("budget = \"4.7GB\"\nstick = 0").expect("parse");
        assert_eq!(view.popularity, None);
        assert_eq!((view.budget, view.stick), (Some(4_700_000_000), 0));
        // A cover-recent policy without a threshold covers 80 %.
        let view = cargo_view_of(
            "roots = [{ rank = \"all-time\" }]\nversions = { policy = \"cover-recent\" }",
        )
        .expect("parse");
        assert_eq!(
            view.popularity.expect("roots").versions,
            VersionPolicy::CoverRecent {
                numerator: 800,
                denominator: 1000,
                max: None
            }
        );
    }

    #[test]
    fn every_version_policy_parses() {
        for (text, policy) in [
            ("{ policy = \"latest\" }", VersionPolicy::Latest),
            (
                "{ policy = \"latest-per-major\" }",
                VersionPolicy::LatestPerMajor { max: None },
            ),
            (
                "{ policy = \"latest-per-major\", max = 2 }",
                VersionPolicy::NAMED,
            ),
            (
                "{ policy = \"latest-n\", n = 3 }",
                VersionPolicy::LatestN(3),
            ),
            (
                "{ policy = \"cover-recent\", threshold = 1 }",
                VersionPolicy::CoverRecent {
                    numerator: 1000,
                    denominator: 1000,
                    max: None,
                },
            ),
            (
                "{ policy = \"cover-recent\", threshold = 0.125, max = 8 }",
                VersionPolicy::CoverRecent {
                    numerator: 125,
                    denominator: 1000,
                    max: Some(8),
                },
            ),
        ] {
            let view = cargo_view_of(&format!(
                "roots = [{{ rank = \"recent\" }}]\nversions = {text}"
            ))
            .unwrap_or_else(|error| panic!("{text}: {error}"));
            assert_eq!(view.popularity.expect("roots").versions, policy, "{text}");
        }
    }

    #[test]
    #[allow(clippy::too_many_lines, reason = "one table of cases")]
    fn the_popularity_fields_refuse_what_is_wrong() {
        let roots = "roots = [{ rank = \"recent\" }]\n";
        for (fields, expected) in [
            ("roots = []".to_string(), "`roots` is empty"),
            ("roots = \"recent\"".to_string(), "`roots` is a list"),
            ("roots = [\"recent\"]".to_string(), "is a table"),
            (
                "roots = [{ rank = \"weekly\" }]".to_string(),
                "\"recent\" or \"all-time\"",
            ),
            (
                "roots = [{ top = 10 }]".to_string(),
                "\"recent\" or \"all-time\"",
            ),
            (
                "roots = [{ rank = \"recent\", top = 0 }]".to_string(),
                "1 to 1000000",
            ),
            (
                "roots = [{ rank = \"recent\", top = 1000001 }]".to_string(),
                "1 to 1000000",
            ),
            (
                "roots = [{ rank = \"recent\", top = \"5k\" }]".to_string(),
                "`top` is a count",
            ),
            (
                "roots = [{ rank = \"recent\", n = 5 }]".to_string(),
                "unknown field \"n\"",
            ),
            (
                "roots = [{ rank = \"recent\" }, { rank = \"recent\", top = 9 }]".to_string(),
                "one ranking twice",
            ),
            (
                "versions = { policy = \"latest\" }".to_string(),
                "there is no `roots`",
            ),
            ("exclude = [\"a*\"]".to_string(), "there is no `roots`"),
            (
                format!("{roots}versions = \"latest\""),
                "`versions` is a table",
            ),
            (
                format!("{roots}versions = {{ max = 2 }}"),
                "`policy` is one of",
            ),
            (
                format!("{roots}versions = {{ policy = \"newest\" }}"),
                "unknown policy \"newest\"",
            ),
            (
                format!("{roots}versions = {{ policy = \"latest\", max = 2 }}"),
                "\"max\" does not go with policy \"latest\"",
            ),
            (
                format!("{roots}versions = {{ policy = \"latest-n\" }}"),
                "takes `n`",
            ),
            (
                format!("{roots}versions = {{ policy = \"latest-n\", n = 3, max = 2 }}"),
                "\"max\" does not go",
            ),
            (
                format!("{roots}versions = {{ policy = \"latest-per-major\", threshold = 0.5 }}"),
                "\"threshold\" does not go",
            ),
            (
                format!("{roots}versions = {{ policy = \"latest-per-major\", max = 0 }}"),
                "`max` is 1 or more",
            ),
            (
                format!("{roots}versions = {{ policy = \"cover-recent\", threshold = 0 }}"),
                "`threshold` is a share",
            ),
            (
                format!("{roots}versions = {{ policy = \"cover-recent\", threshold = 1.5 }}"),
                "`threshold` is a share",
            ),
            (
                format!("{roots}versions = {{ policy = \"cover-recent\", threshold = 0.8125 }}"),
                "three decimals",
            ),
            (
                format!("{roots}versions = {{ policy = \"cover-recent\", threshold = \"80%\" }}"),
                "`threshold` is a share",
            ),
            (
                format!("{roots}exclude = \"windows-*\""),
                "a list of name patterns",
            ),
            (format!("{roots}exclude = [\"\"]"), "not a name pattern"),
            (format!("{roots}exclude = [\"a/b\"]"), "not a name pattern"),
            (
                format!("{roots}exclude = [\"win[dows\"]"),
                "not a name pattern",
            ),
            (format!("{roots}exclude = [3]"), "is a name pattern"),
            ("budget = 150".to_string(), "`budget` is a size"),
            (
                "budget = \"150 parsecs\"".to_string(),
                "budget: unknown size unit",
            ),
            ("stick = \"26\"".to_string(), "`stick` is a count"),
            ("stick = -1".to_string(), "0 to 10000"),
            ("stick = 10001".to_string(), "0 to 10000"),
        ] {
            let error = cargo_view_of(&fields).expect_err(&fields);
            assert!(
                error.contains("repository x") && error.contains(expected),
                "{fields}: {error}"
            );
        }
    }

    #[test]
    fn a_full_cargo_view_takes_no_selecting_field() {
        let view = cargo_view_of("mode = \"full\"\ndrop = [\"left-pad\"]").expect("parse");
        assert!(view.full);
        assert_eq!(view.drop, ["left-pad"]);
        assert!(!cargo_view_of("mode = \"subset\"").expect("parse").full);
        assert!(!cargo_view_of("").expect("parse").full, "subset by default");
        for field in SELECTING_FIELDS {
            let value = match field {
                "dev_deps" => "true",
                "roots" => "[{ rank = \"recent\" }]",
                "versions" => "{ policy = \"latest\" }",
                "budget" => "\"1GiB\"",
                "stick" => "26",
                _ => "[]",
            };
            let error =
                cargo_view_of(&format!("mode = \"full\"\n{field} = {value}")).expect_err(field);
            assert!(
                error.contains(&format!("`{field}` selects")),
                "{field}: {error}"
            );
        }
        let error = cargo_view_of("mode = \"newest\"").expect_err("newest");
        assert!(
            error.contains("\"subset\" (the default) or \"full\""),
            "{error}"
        );
    }

    #[test]
    fn a_cargo_view_with_from_takes_the_popularity_fields() {
        let text = "[upstream.crates-io]\nkind = \"cargo\"\n\
            [repository.top]\nfrom = \"crates-io\"\nroots = [{ rank = \"recent\", top = 100 }]\n\
            stick = 4\n";
        let config = Config::parse_text(text).expect("parse");
        let view = config.repositories["top"].cargo().expect("cargo");
        assert_eq!(view.stick, 4);
        assert_eq!(
            view.popularity.as_ref().map(|view| view.roots.clone()),
            Some(vec![RootsFrom {
                rank: Rank::Recent,
                top: 100
            }])
        );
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
        let config = Config::parse_text(APT).expect("parse");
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
        let config = Config::parse_text(&newest).expect("parse");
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
        let config = Config::parse_text(&build).expect("parse");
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
                "not supported",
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
            let error = Config::parse_text(&text).expect_err(to);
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
            let error = Config::parse_text(&text).expect_err(entries);
            assert!(error.contains(expected), "{entries}: {error}");
        }
    }

    #[test]
    fn a_crate_cannot_be_pinned_and_held() {
        let text = "[repository.x]\nkind = \"cargo\"\n\
                    pins = [\"serde@1\"]\nhold = [\"serde@=1.0.210\"]\n";
        let error = Config::parse_text(text).expect_err("pinned and held");
        assert!(error.contains("pinned and held"), "{error}");
    }

    #[test]
    fn a_pypi_popularity_view_takes_the_30_day_list_and_a_budget() {
        let targets = "targets = [{ python = [\"3.12\"], platform = [\"win_amd64\"] }]\n";
        let config = Config::parse(&format!(
            "[repository.py]\nkind = \"pypi\"\n{targets}\
             roots = [{{ rank = \"recent\", top = 50 }}]\nbudget = \"2GiB\"\n\
             exclude = [\"types-*\"]\n"
        ))
        .unwrap();
        let pypi = config.repositories["py"].pypi().unwrap();
        assert_eq!(
            pypi.popularity,
            Some(PypiPopularity {
                top: 50,
                versions: VersionPolicy::NAMED,
                exclude: vec!["types-*".to_string()],
            })
        );
        assert_eq!(pypi.budget, Some(2 << 30));
        let show = config.show();
        assert!(
            show.contains("  roots: top 50 by 30-day downloads\n"),
            "{show}"
        );
        assert!(
            show.contains("  versions: latest-per-major, max 2\n"),
            "{show}"
        );
        assert!(show.contains("  budget: 2147483648 bytes\n"), "{show}");
        let latest = Config::parse(&format!(
            "[repository.py]\nkind = \"pypi\"\n{targets}roots = [{{ rank = \"recent\" }}]\n\
             versions = {{ policy = \"latest-n\", n = 3 }}\n"
        ))
        .unwrap();
        let view = latest.repositories["py"]
            .pypi()
            .unwrap()
            .popularity
            .clone()
            .unwrap();
        assert_eq!(
            (view.top, view.versions),
            (agm_plan::DEFAULT_TOP, VersionPolicy::LatestN(3))
        );
        let error = |body: &str| {
            Config::parse(&format!(
                "[repository.py]\nkind = \"pypi\"\n{targets}{body}"
            ))
            .unwrap_err()
            .to_string()
        };
        assert!(error("roots = [{ rank = \"all-time\" }]\n").contains("30-day downloads alone"));
        assert!(
            error("roots = [{ rank = \"recent\" }]\nversions = { policy = \"cover-recent\" }\n")
                .contains("per-version downloads")
        );
        assert!(error("pins = [\"six\"]\nbudget = \"1GiB\"\n").contains("go with popularity"));
        assert!(error("pins = [\"six\"]\nstick = \"3\"\n").contains("a count of new snapshots"));
        assert!(error("pins = [\"six\"]\ndrop = [\"-x\"]\n").contains("not a project name"));
        assert!(error("pins = [\"six\"]\ndrop = [\"Six\", \"six\"]\n").contains("twice"));
        // H16: `stick` and `drop` on any pypi view.
        let config = Config::parse(&format!(
            "[repository.py]\nkind = \"pypi\"\n{targets}pins = [\"six\"]\nstick = 3\n\
             drop = [\"Types_Six\"]\n"
        ))
        .unwrap();
        let pypi = config.repositories["py"].pypi().unwrap();
        assert_eq!(
            (pypi.stick, pypi.drop.clone()),
            (3, vec!["types-six".to_string()])
        );
        let show = config.show();
        assert!(
            show.contains("  stick: 3 new snapshots\n  never selected: types-six\n"),
            "{show}"
        );
    }

    #[test]
    fn a_pypi_repository_names_its_targets_and_inputs() {
        let config = Config::parse(
            "[repository.py]\nkind = \"pypi\"\n\
             targets = [{ python = [\"3.12\", \"3.13t\"], platform = [\"manylinux_2_28_x86_64\", \"win_amd64\"] }]\n\
             requirements = [\"inputs/**/uv.lock\"]\n",
        )
        .unwrap();
        let pypi = config.repositories["py"].pypi().unwrap();
        assert_eq!(pypi.targets.len(), 4);
        assert_eq!(pypi.requirements, ["inputs/**/uv.lock"]);
        assert!(config.show().contains("repository py (pypi), 4 targets"));
        let error = |body: &str| {
            Config::parse(&format!("[repository.py]\nkind = \"pypi\"\n{body}"))
                .unwrap_err()
                .to_string()
        };
        let targets = "targets = [{ python = [\"3.12\"], platform = [\"win32\"] }]\n";
        assert!(error(targets).contains("requirements"));
        assert!(error(&format!("{targets}requirements = []\n")).contains("`pins` or `roots`"));
        assert!(
            error(&format!(
                "{targets}pins = [\"six @ https://x.org/six.whl\"]\n"
            ))
            .contains("is a URL")
        );
        assert!(error(&format!("{targets}pins = [\"six >\"]\n")).contains("pin"));
        assert!(
            error(&format!(
                "{targets}pins = [\"six\"]\nextras = {{ default = \"some\" }}\n"
            ))
            .contains("not \"all\" or \"none\"")
        );
        let config = Config::parse(&format!(
            "[repository.py]\nkind = \"pypi\"\n{targets}pins = [\"django>=4.2,<5\"]\n\
             extras = {{ default = \"none\", deny = [\"Test_X\"] }}\n"
        ))
        .unwrap();
        let pypi = config.repositories["py"].pypi().unwrap();
        assert_eq!(pypi.pins[0].to_string(), "django>=4.2,<5");
        assert!(!pypi.extras.all);
        assert!(pypi.extras.deny.contains("test-x"));
        assert!(
            error(&format!("{targets}requirements = [\"../x\"]\n"))
                .contains("requirements entry \"../x\" leaves the online directory")
        );
        assert!(
            error(&format!("{targets}requirements = [\"r\"]\nbudget = 1\n")).contains("budget")
        );
        assert!(
            error("targets = [{ python = [\"3.12\"], platform = [\"any\"] }]\nrequirements = [\"r\"]\n")
                .contains("target platform")
        );
        assert!(
            error("targets = [{ python = [\"3.12\", \"3.12\"], platform = [\"win32\"] }]\nrequirements = [\"r\"]\n")
                .contains("twice")
        );
        assert!(error("targets = []\nrequirements = [\"r\"]\n").contains("1 to 256 targets"));
        let two = format!(
            "[repository.a]\nkind = \"pypi\"\n{targets}requirements = [\"r\"]\n\
             [repository.b]\nkind = \"pypi\"\n{targets}requirements = [\"r\"]\n"
        );
        assert!(
            Config::parse(&two)
                .unwrap_err()
                .to_string()
                .contains("at most one pypi repository")
        );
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
            let error = Config::parse_text(&text).expect_err(bad);
            assert!(error.contains("lockfiles"), "{bad}: {error}");
        }
        for good in [
            "Cargo.lock",
            "inputs/**/Cargo.lock",
            "inputs/[ab]/Cargo.lock",
        ] {
            let text = format!("[repository.x]\nkind = \"cargo\"\nlockfiles = [{good:?}]\n");
            Config::parse_text(&text).unwrap_or_else(|e| panic!("{good}: {e}"));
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
            let error = Config::parse_text(&text).expect_err(bad);
            assert!(error.contains("base_url"), "{bad}: {error}");
        }
    }

    #[test]
    fn names_refresh_defaults_to_seven_days_and_takes_a_duration() {
        let config = Config::parse_text("[repository.c]\nkind = \"cargo\"\n").expect("parse");
        let cargo = config.repositories["c"].cargo().expect("cargo");
        assert_eq!(cargo.names_refresh, jiff::Span::new().days(7));
        let config =
            Config::parse_text("[repository.c]\nkind = \"cargo\"\nnames_refresh = \"14d\"\n")
                .expect("parse");
        assert_eq!(
            config.repositories["c"].cargo().unwrap().names_refresh,
            jiff::Span::new().days(14)
        );
        for bad in ["\"soon\"", "\"0d\"", "\"-3d\""] {
            let text = format!("[repository.c]\nkind = \"cargo\"\nnames_refresh = {bad}\n");
            let error = Config::parse_text(&text).expect_err(bad);
            assert!(error.contains("names_refresh"), "{bad}: {error}");
        }
    }

    #[test]
    fn dev_deps_is_a_bool() {
        let text = "[repository.x]\nkind = \"cargo\"\ndev_deps = \"yes\"\n";
        let error = Config::parse_text(text).expect_err("a string is not a bool");
        assert!(error.contains("dev_deps"), "{error}");
    }

    #[test]
    fn a_drop_entry_is_a_crate_name() {
        for (entries, expected) in [
            ("[\"windows-*\"]", "is not a crate name"),
            ("[\"serde\", \"serde\"]", "names \"serde\" twice"),
        ] {
            let text = format!("[repository.x]\nkind = \"cargo\"\ndrop = {entries}\n");
            let error = Config::parse_text(&text).expect_err(entries);
            assert!(error.contains(expected), "{entries}: {error}");
        }
    }

    /// The apt part of DESIGN §10's example, as written there: every
    /// `[upstream.*]`, and every repository with `from` less its `roots`
    /// line (not supported for apt).
    fn design_example() -> String {
        let design = include_str!("../../../DESIGN.md");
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
        assert_eq!(Config::parse_text(http).unwrap().fetch_concurrency, 8);
        let with = |value: &str| {
            Config::parse_text(&format!("[sync]\nfetch_concurrency = {value}\n{http}"))
        };
        assert_eq!(with("1").unwrap().fetch_concurrency, 1);
        assert_eq!(with("64").unwrap().fetch_concurrency, 64);
        for bad in ["0", "65"] {
            let error = with(bad).expect_err(bad);
            assert!(error.contains("must be 1 to 64"), "{error}");
        }
        let error =
            Config::parse_text(&format!("[sync]\nparallel = 2\n{http}")).expect_err("unknown");
        assert!(error.contains("unknown field"), "{error}");
    }

    #[test]
    fn max_repair_is_500_unless_set_within_1_to_10000() {
        let http = "[repository.tools]\nkind = \"http\"\nurls = [\"https://example.org/x\"]\n";
        assert_eq!(Config::parse_text(http).unwrap().max_repair, 500);
        let with =
            |value: &str| Config::parse_text(&format!("[feedback]\nmax_repair = {value}\n{http}"));
        assert_eq!(with("10000").unwrap().max_repair, 10_000);
        for bad in ["0", "10001"] {
            let error = with(bad).expect_err(bad);
            assert!(error.contains("must be 1 to 10000"), "{error}");
        }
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
        let config = Config::parse_text(&text).expect("parse");
        assert!(config.upstreams.contains_key("security"));
    }

    #[test]
    fn the_design_example_parses_and_prints_its_suites() {
        let config = Config::parse_text(&design_example()).expect("parse");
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
                "not supported",
            ),
        ] {
            assert_eq!(base.matches(from).count().min(1), 1, "{from}");
            let text = base.replacen(from, to, 1);
            let error = Config::parse_text(&text).expect_err(to);
            assert!(error.contains(expected), "{to}: {error}");
        }
        // A repository without `from` is its own upstream: the names collide.
        let text = format!("{base}\n{APT}").replace("[repository.debian]", "[repository.ubuntu]");
        let error = Config::parse_text(&text).expect_err("collision");
        assert!(error.contains("[upstream.ubuntu] exists too"), "{error}");
        let error = Config::parse_text("[upstream.x]\nkind = \"http\"\n").expect_err("http");
        assert!(error.contains("`apt` and `cargo` do"), "{error}");
    }

    #[test]
    fn cargo_views_share_their_upstream() {
        let config = Config::parse_text(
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
        let error = Config::parse_text(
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
        let config = Config::parse_text(&text).expect("parse");
        let mut ids: Vec<&str> = config.repositories.keys().map(String::as_str).collect();
        assert_eq!(ids, ["crates-top5000", "misc"]);
        ids.clear();
        assert!(config.repositories["misc"].cargo().is_none());
        assert!(config.repositories["crates-top5000"].http().is_none());
    }

    #[test]
    fn an_http_configuration_parses() {
        let config = Config::parse_text(CONFIG).expect("parse");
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
            let error = Config::parse_text(&text).expect_err(bad);
            assert!(error.contains("history.retention"), "{error}");
        }
    }

    #[test]
    fn other_kinds_name_their_phase() {
        // The implemented kinds parse now; the kinds after them name their
        // phase. An apt table without its fields names the first missing one.
        let error = Config::parse_text("[repository.c]\nkind = \"uv\"\n").expect_err("uv");
        assert!(error.contains("missing field"), "{error}");
        let error = Config::parse_text("[repository.c]\nkind = \"apt\"\n").expect_err("apt");
        assert!(error.contains("missing field"), "{error}");
        let error =
            Config::parse_text("[repository.c]\nkind = \"ftp\"\n").expect_err("unknown kind");
        assert!(error.contains("unknown kind"), "{error}");
    }

    #[test]
    fn a_uv_repository_names_versions_pythons_and_triples() {
        let config = Config::parse_text(
            "[repository.uv]\nkind = \"uv\"\nversions = [\"0.13.9\", \"latest-n:2\"]\n\
             pythons = [\"3.13t\", \"3.12\", \"3.12\"]\n\
             triples = [\"x86_64-unknown-linux-gnu\", \"aarch64-apple-darwin\"]\n",
        )
        .unwrap();
        let uv = config.repositories["uv"].uv().unwrap();
        assert_eq!(
            uv.versions,
            [
                TagSelector::Exact("0.13.9".to_string()),
                TagSelector::LatestN(2)
            ]
        );
        let pythons: Vec<String> = uv.pythons.iter().map(ToString::to_string).collect();
        assert_eq!(pythons, ["3.12", "3.13t"]);
        assert_eq!(
            uv.triples,
            ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"]
        );
        let default = Config::parse_text(
            "[repository.uv]\nkind = \"uv\"\npythons = [\"3.12\"]\ntriples = [\"x86_64-unknown-linux-gnu\"]\n",
        )
        .unwrap();
        assert_eq!(
            default.repositories["uv"].uv().unwrap().versions,
            [TagSelector::Latest]
        );
        let base = "[repository.uv]\nkind = \"uv\"\n";
        for (rest, error) in [
            (
                "pythons = [\"2.7\"]\ntriples = [\"x86_64-unknown-linux-gnu\"]\n",
                "Python version",
            ),
            (
                "pythons = [\"3.12\"]\ntriples = [\"sparc-sun-solaris\"]\n",
                "not one uv",
            ),
            (
                "pythons = []\ntriples = [\"x86_64-unknown-linux-gnu\"]\n",
                "at least one",
            ),
            (
                "pythons = [\"3.12\"]\ntriples = [\"x86_64-unknown-linux-gnu\"]\nversions = []\n",
                "empty",
            ),
            (
                "pythons = [\"3.12\"]\ntriples = [\"x86_64-unknown-linux-gnu\"]\nflavors = []\n",
                "unknown field",
            ),
        ] {
            let message = Config::parse_text(&format!("{base}{rest}")).expect_err(rest);
            assert!(message.contains(error), "{rest}: {message}");
        }
        let two = format!(
            "{base}pythons = [\"3.12\"]\ntriples = [\"x86_64-unknown-linux-gnu\"]\n\
             [repository.uv2]\nkind = \"uv\"\npythons = [\"3.12\"]\ntriples = [\"x86_64-unknown-linux-gnu\"]\n"
        );
        assert!(
            Config::parse_text(&two)
                .expect_err("two")
                .contains("at most one uv")
        );
    }

    const RUSTUP: &str = r#"
[repository.toolchains]
kind = "rustup"
toolchains = ["1.100.1", "nightly-2026-12-17", "stable", { beta = "latest-n", n = 2 }]
hosts = ["x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"]
targets = ["wasm32-unknown-unknown"]
components = ["rust-src", "clippy"]
formats = ["xz", "gz"]
"#;

    #[test]
    fn rustup_configuration_is_strict_and_has_approved_defaults() {
        let config = Config::parse_text(RUSTUP).expect("valid rustup");
        let repository = config.repositories["toolchains"].rustup().expect("rustup");
        assert_eq!(repository.toolchains.len(), 4);
        assert_eq!(repository.profile, agm_src_rustup::Profile::Default);
        assert_eq!(repository.targets, ["wasm32-unknown-unknown"]);
        assert_eq!(repository.component_selection().unwrap().formats.len(), 2);
        assert_eq!(config.repositories["toolchains"].upstream(), None);
        assert!(!config.repositories["toolchains"].is_subset());
        let shown = config.show();
        assert!(shown.contains("repository toolchains (rustup)"), "{shown}");
        assert!(shown.contains("beta = \"latest-n\", n = 2"), "{shown}");
        assert!(shown.contains("formats [xz,gz]"), "{shown}");

        let defaults = Config::parse_text(
            "[repository.r]\nkind = \"rustup\"\ntoolchains = [\"stable\"]\n\
             hosts = [\"x86_64-unknown-linux-gnu\"]\n",
        )
        .expect("defaults");
        let repository = defaults.repositories["r"].rustup().unwrap();
        assert_eq!(repository.profile, agm_src_rustup::Profile::Default);
        assert_eq!(repository.formats, [agm_src_rustup::Format::Xz]);
        assert!(repository.targets.is_empty() && repository.components.is_empty());
    }

    #[test]
    fn rustup_configuration_refuses_bad_fields_duplicates_and_two_repositories() {
        for (from, to, expected) in [
            (
                "toolchains = [\"1.100.1\",",
                "toolchains = [],",
                "toolchains",
            ),
            ("\"1.100.1\",", "\"1.100.1\", \"1.100.1\",", "duplicate"),
            (
                "\"nightly-2026-12-17\"",
                "\"nightly-2026-02-30\"",
                "toolchain",
            ),
            (
                "{ beta = \"latest-n\", n = 2 }",
                "{ beta = \"latest-n\", n = 0 }",
                "inline",
            ),
            (
                "{ beta = \"latest-n\", n = 2 }",
                "{ beta = \"latest-n\", nightly = \"latest-n\", n = 2 }",
                "inline",
            ),
            (
                "{ beta = \"latest-n\", n = 2 }",
                "{ beta = \"latest-n\", n = 2, other = true }",
                "inline",
            ),
            (
                "hosts = [\"x86_64-unknown-linux-gnu\",",
                "hosts = [],",
                "hosts",
            ),
            (
                "\"x86_64-unknown-linux-gnu\", \"x86_64-pc-windows-msvc\"",
                "\"x86_64-unknown-linux-gnu\", \"x86_64-unknown-linux-gnu\"",
                "duplicate",
            ),
            (
                "components = [\"rust-src\", \"clippy\"]",
                "components = [\"rust-src\", \"rust-src\"]",
                "duplicate",
            ),
            ("formats = [\"xz\", \"gz\"]", "formats = []", "formats"),
            (
                "formats = [\"xz\", \"gz\"]",
                "formats = [\"zst\"]",
                "formats",
            ),
            (
                "formats = [\"xz\", \"gz\"]",
                "formats = [\"xz\", \"xz\"]",
                "duplicate",
            ),
            (
                "kind = \"rustup\"",
                "kind = \"rustup\"\nfrom = \"other\"",
                "from",
            ),
            (
                "kind = \"rustup\"",
                "kind = \"rustup\"\nupstream = \"x\"",
                "unknown field",
            ),
            (
                "components = [\"rust-src\", \"clippy\"]",
                "components = [\"rust-src\", \"clippy\"]\nunknown = 1",
                "unknown field",
            ),
        ] {
            let text = RUSTUP.replacen(from, to, 1);
            let error = Config::parse_text(&text).expect_err(to);
            assert!(error.contains(expected), "{to}: {error}");
        }
        let empty_targets =
            RUSTUP.replace("targets = [\"wasm32-unknown-unknown\"]", "targets = []");
        assert!(Config::parse_text(&empty_targets).is_ok());
        let two = format!("{RUSTUP}\n{}", RUSTUP.replace("toolchains]", "other]"));
        let error = Config::parse_text(&two).expect_err("two rustup repositories");
        assert!(error.contains("exactly one"), "{error}");
        let deferred =
            format!("{RUSTUP}\n[repository.later]\nfrom = \"missing\"\nkind = \"rustup\"\n");
        assert!(Config::parse_text(&deferred).is_err());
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
            let error = Config::parse_text(text).expect_err(text);
            assert!(error.contains(needle), "{text}: {error}");
        }
    }
}
