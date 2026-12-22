//! Deterministic selection strategy (DESIGN §6).
//!
//! The planner is a pure function of its inputs: the registry of upstream
//! metadata, the roots ranked by popularity, the mandatory entries (pins,
//! lockfile entries, this run's requests), the previous snapshot, the
//! configured drops and whether this run makes a new snapshot. It reads no
//! clock: aging follows from the previous ages and `new_snapshot`
//! (DESIGN §6.3, decision 40).
//!
//! Version syntax belongs to the ecosystem, not to the planner: an
//! [`Ecosystem`] supplies version and requirement parsing, matching and
//! ordering ([`Cargo`] uses the `semver` crate and Cargo's rules). The
//! planner core only knows "a version", "a requirement" and "matches".

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::fmt::Debug;
use std::hash::Hash as StdHash;

pub mod explain;
pub mod greedy;

/// A package name.
pub type Name = String;

/// How many new snapshots a version stays after it is last chosen, by
/// default (DESIGN §6.3, decision 40).
pub const DEFAULT_STICK: u32 = 26;

// ---------------------------------------------------------------------------
// ecosystems
// ---------------------------------------------------------------------------

/// The version syntax of one ecosystem.
///
/// The planner is generic over this trait, so `PyPI` (PEP 440) can plug in
/// later without the planner core learning about version strings. An
/// ecosystem is a marker type, so it is a trivial value type.
pub trait Ecosystem: Clone + Copy + Debug + PartialEq + Eq + PartialOrd + Ord + StdHash {
    /// A parsed version.
    type Version: Clone + Ord + StdHash + Debug;
    /// A parsed version requirement.
    type Req: Clone + Debug + PartialEq + Eq + StdHash;

    /// Parse a version, as written in the upstream metadata.
    #[must_use]
    fn parse_version(text: &str) -> Option<Self::Version>;

    /// Parse a version requirement.
    #[must_use]
    fn parse_req(text: &str) -> Option<Self::Req>;

    /// Whether `version` satisfies `req`.
    #[must_use]
    fn req_matches(req: &Self::Req, version: &Self::Version) -> bool;

    /// The version that an exact pin (`=x.y.z`) requires, if `req` is one.
    #[must_use]
    fn exact_pin(req: &Self::Req) -> Option<Self::Version>;

    /// A human readable form of a requirement, for reports.
    #[must_use]
    fn req_text(req: &Self::Req) -> String;

    /// A human readable form of a version.
    #[must_use]
    fn version_text(version: &Self::Version) -> String;

    /// The compatibility line of a version, as the ecosystem defines it,
    /// for [`VersionPolicy::LatestPerMajor`] (DESIGN §6.1): two versions
    /// share a line when a client may take one for the other.
    #[must_use]
    fn line(version: &Self::Version) -> [u64; 3];
}

/// The Cargo ecosystem: `semver` versions and Cargo's requirement rules.
///
/// Cargo treats a bare version as a caret requirement (`1.2.3` means
/// `^1.2.3`), accepts comma-separated ranges, and only lets a pre-release
/// match a comparator that names a pre-release itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Cargo;

impl Ecosystem for Cargo {
    type Version = semver::Version;
    type Req = semver::VersionReq;

    fn parse_version(text: &str) -> Option<Self::Version> {
        semver::Version::parse(text.trim()).ok()
    }

    fn parse_req(text: &str) -> Option<Self::Req> {
        let text = text.trim();
        if text.is_empty() || text == "*" || text == "latest" {
            return Some(semver::VersionReq::STAR);
        }
        semver::VersionReq::parse(text).ok()
    }

    fn req_matches(req: &Self::Req, version: &Self::Version) -> bool {
        req.matches(version)
    }

    fn exact_pin(req: &Self::Req) -> Option<Self::Version> {
        // An exact pin is `=x.y.z`: one comparator with `Op::Exact`.
        let mut comparators = req.comparators.iter();
        let first = comparators.next()?;
        if comparators.next().is_some() || first.op != semver::Op::Exact {
            return None;
        }
        Some(semver::Version {
            major: first.major,
            minor: first.minor.unwrap_or(0),
            patch: first.patch.unwrap_or(0),
            pre: first.pre.clone(),
            build: semver::BuildMetadata::EMPTY,
        })
    }

    fn req_text(req: &Self::Req) -> String {
        req.to_string()
    }

    fn version_text(version: &Self::Version) -> String {
        version.to_string()
    }

    /// Cargo's compatibility line: the major version from 1 up, `0.<minor>`
    /// for 0.x and `0.0.<patch>` for 0.0.x, as a caret requirement reads
    /// them (`rand` 0.8 and 0.9 are two lines, as `syn` 1 and 2 are).
    fn line(version: &Self::Version) -> [u64; 3] {
        match (version.major, version.minor) {
            (0, 0) => [0, 0, version.patch],
            (0, minor) => [0, minor, 0],
            (major, _) => [major, 0, 0],
        }
    }
}

// ---------------------------------------------------------------------------
// package versions and dependencies
// ---------------------------------------------------------------------------

/// A concrete package version.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PkgVer<E: Ecosystem = Cargo> {
    /// The package name.
    pub name: Name,
    /// The parsed version.
    pub version: E::Version,
}

impl<E: Ecosystem> PkgVer<E> {
    /// Create a package version.
    #[must_use]
    pub fn new(name: impl Into<String>, version: E::Version) -> Self {
        Self {
            name: name.into(),
            version,
        }
    }

    /// Parse a package version from its metadata text.
    #[must_use]
    pub fn parse(name: impl Into<String>, version: &str) -> Option<Self> {
        E::parse_version(version).map(|version| Self::new(name, version))
    }

    /// The version as text.
    #[must_use]
    pub fn version_text(&self) -> String {
        E::version_text(&self.version)
    }
}

/// A dependency between package versions.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Dep<E: Ecosystem = Cargo> {
    /// The required package name.
    pub name: Name,
    /// The parsed requirement.
    pub req: E::Req,
    /// Whether the dependency is optional (behind a feature). An optional
    /// dependency that resolves is followed like any other; one that does
    /// not is left out and reported, and does not cut its dependent (DESIGN
    /// §7.3, E3): a client that enables the feature gets the ecosystem's
    /// own "no matching package" error.
    pub optional: bool,
}

impl<E: Ecosystem> Dep<E> {
    /// Create a dependency from a parsed requirement.
    #[must_use]
    pub fn new(name: impl Into<String>, req: E::Req) -> Self {
        Self {
            name: name.into(),
            req,
            optional: false,
        }
    }

    /// The same dependency, optional.
    #[must_use]
    pub fn optional(mut self) -> Self {
        self.optional = true;
        self
    }

    /// Parse a dependency from its metadata text.
    #[must_use]
    pub fn parse(name: impl Into<String>, req: &str) -> Option<Self> {
        E::parse_req(req).map(|req| Self::new(name, req))
    }

    /// The requirement as text.
    #[must_use]
    pub fn req_text(&self) -> String {
        E::req_text(&self.req)
    }
}

// ---------------------------------------------------------------------------
// registry of upstream metadata
// ---------------------------------------------------------------------------

/// One version of a package in the upstream metadata.
#[derive(Clone, Debug)]
pub struct PkgVersionInfo<E: Ecosystem = Cargo> {
    /// The package version.
    pub ver: PkgVer<E>,
    /// Its dependencies.
    pub deps: Vec<Dep<E>>,
    /// Whether the version is yanked upstream.
    pub yanked: bool,
    /// The size of the version's payload, in bytes.
    pub size: u64,
}

/// The registry of upstream metadata, keyed by package name.
#[derive(Debug)]
pub struct Registry<E: Ecosystem = Cargo> {
    map: BTreeMap<Name, Vec<PkgVersionInfo<E>>>,
    recent_downloads: BTreeMap<PkgVer<E>, u64>,
}

impl<E: Ecosystem> Default for Registry<E> {
    fn default() -> Self {
        Self {
            map: BTreeMap::new(),
            recent_downloads: BTreeMap::new(),
        }
    }
}

impl<E: Ecosystem> Registry<E> {
    /// Create an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a version to the registry.
    pub fn insert(&mut self, info: PkgVersionInfo<E>) {
        self.map
            .entry(info.ver.name.clone())
            .or_default()
            .push(info);
    }

    /// Every version of `name`, or `None` when the package is unknown.
    ///
    /// The order is the order they were inserted in, which is the order of
    /// the upstream metadata.
    #[must_use]
    pub fn package(&self, name: &str) -> Option<&[PkgVersionInfo<E>]> {
        self.map.get(name).map(Vec::as_slice)
    }

    /// Keep only the versions of `dep.name` that match `dep.req`
    /// (DESIGN §10: a `hold` allows only versions matching the requirement).
    ///
    /// Returns whether any version is left, so a caller can report a hold
    /// that matches nothing. Yanked versions stay; resolution skips them on
    /// its own.
    pub fn restrict_to(&mut self, dep: &Dep<E>) -> bool {
        let Some(versions) = self.map.get_mut(&dep.name) else {
            return false;
        };
        versions.retain(|info| E::req_matches(&dep.req, &info.ver.version));
        !versions.is_empty()
    }

    /// Look up one exact version.
    #[must_use]
    pub fn get(&self, name: &str, version: &E::Version) -> Option<&PkgVersionInfo<E>> {
        let versions = self.map.get(name)?;
        versions.iter().find(|i| i.ver.version == *version)
    }

    /// Resolve a dependency to the newest non-yanked matching version.
    #[must_use]
    pub fn resolve(&self, dep: &Dep<E>) -> Option<&PkgVersionInfo<E>> {
        self.resolve_skipping(dep, &[])
    }

    /// Resolve a dependency to the newest version that is neither yanked
    /// nor in `drop` (DESIGN §7.1: a dropped version is not a valid
    /// answer, so resolution moves on to the next match).
    #[must_use]
    pub fn resolve_skipping(&self, dep: &Dep<E>, drop: &[PkgVer<E>]) -> Option<&PkgVersionInfo<E>> {
        let versions = self.map.get(&dep.name)?;
        versions
            .iter()
            .filter(|i| !i.yanked)
            .filter(|i| !is_dropped(drop, &i.ver))
            .filter(|i| E::req_matches(&dep.req, &i.ver.version))
            .max_by(|a, b| a.ver.version.cmp(&b.ver.version))
    }

    /// Resolve a mandatory entry.
    ///
    /// A lockfile may pin a version that is yanked by now, and Cargo
    /// accepts that, so an exact pin (`=x.y.z`) also matches a yanked
    /// version. Normal dependency resolution keeps skipping them.
    #[must_use]
    pub fn resolve_mandatory(&self, dep: &Dep<E>) -> Option<&PkgVersionInfo<E>> {
        if let Some(found) = self.resolve_skipping(dep, &[]) {
            return Some(found);
        }
        let pinned = E::exact_pin(&dep.req)?;
        self.get(&dep.name, &pinned)
    }

    /// Set the size of every version `ver` names (the index gives none;
    /// the popularity list does, E6). Returns whether one was found.
    pub fn set_size(&mut self, ver: &PkgVer<E>, size: u64) -> bool {
        let Some(versions) = self.map.get_mut(&ver.name) else {
            return false;
        };
        let mut found = false;
        for info in versions.iter_mut().filter(|info| info.ver == *ver) {
            info.size = size;
            found = true;
        }
        found
    }

    /// Record a version's recent (90-day) download count, which
    /// [`VersionPolicy::CoverRecent`] uses.
    pub fn set_recent_downloads(&mut self, ver: PkgVer<E>, downloads: u64) {
        self.recent_downloads.insert(ver, downloads);
    }

    /// A version's recent download count, zero when it is unknown.
    #[must_use]
    pub fn recent_downloads(&self, ver: &PkgVer<E>) -> u64 {
        self.recent_downloads.get(ver).copied().unwrap_or(0)
    }

    /// The versions a root keeps under `policy` (DESIGN §6.1).
    ///
    /// Matching, non-yanked and non-dropped versions are considered
    /// newest first. [`VersionPolicy::CoverRecent`] takes the fewest of
    /// them whose recent downloads reach the given share of the package's
    /// total, and always at least one.
    #[must_use]
    pub fn policy_seeds(
        &self,
        dep: &Dep<E>,
        policy: VersionPolicy,
        drop: &[PkgVer<E>],
    ) -> Vec<PkgVer<E>> {
        let Some(versions) = self.map.get(&dep.name) else {
            return Vec::new();
        };
        let mut matching: Vec<&PkgVersionInfo<E>> = versions
            .iter()
            .filter(|info| !info.yanked)
            .filter(|info| !is_dropped(drop, &info.ver))
            .filter(|info| E::req_matches(&dep.req, &info.ver.version))
            .collect();
        matching.sort_by(|a, b| b.ver.version.cmp(&a.ver.version));
        match policy {
            VersionPolicy::Latest => matching
                .into_iter()
                .take(1)
                .map(|i| i.ver.clone())
                .collect(),
            VersionPolicy::LatestN(n) => matching
                .into_iter()
                .take(usize::try_from(n).unwrap_or(usize::MAX))
                .map(|i| i.ver.clone())
                .collect(),
            VersionPolicy::LatestPerMajor { max } => {
                // Newest first, so a line's first version is its newest,
                // and the lines come newest first too.
                let max = max.map_or(usize::MAX, |max| usize::try_from(max).unwrap_or(usize::MAX));
                let mut seen: BTreeSet<[u64; 3]> = BTreeSet::new();
                matching
                    .into_iter()
                    .filter(|info| {
                        let line = E::line(&info.ver.version);
                        seen.len() < max.max(1) && seen.insert(line)
                    })
                    .map(|info| info.ver.clone())
                    .collect()
            }
            VersionPolicy::CoverRecent {
                numerator,
                denominator,
                max,
            } => {
                let max = max.map_or(usize::MAX, |max| usize::try_from(max).unwrap_or(usize::MAX));
                let total: u64 = matching
                    .iter()
                    .map(|info| self.recent_downloads(&info.ver))
                    .sum();
                if total == 0 || denominator == 0 {
                    return matching
                        .into_iter()
                        .take(1)
                        .map(|i| i.ver.clone())
                        .collect();
                }
                let mut selected = Vec::new();
                let mut covered = 0u64;
                for info in matching.into_iter().take(max.max(1)) {
                    selected.push(info.ver.clone());
                    covered = covered.saturating_add(self.recent_downloads(&info.ver));
                    // covered / total >= numerator / denominator
                    if u128::from(covered) * u128::from(denominator)
                        >= u128::from(numerator) * u128::from(total)
                    {
                        break;
                    }
                }
                selected
            }
        }
    }

    /// Resolve a dependency to a version key.
    #[must_use]
    pub fn resolve_dep(&self, dep: &Dep<E>) -> Option<PkgVer<E>> {
        self.resolve(dep).map(|i| i.ver.clone())
    }

    /// Resolve a dependency to a version key that is not dropped.
    #[must_use]
    pub fn resolve_dep_skipping(&self, dep: &Dep<E>, drop: &[PkgVer<E>]) -> Option<PkgVer<E>> {
        self.resolve_skipping(dep, drop).map(|i| i.ver.clone())
    }
}

// ---------------------------------------------------------------------------
// planning
// ---------------------------------------------------------------------------

/// Configuration of one planning run.
#[derive(Clone, Debug)]
pub struct PlanConfig {
    /// How many new snapshots a version stays after it is last chosen
    /// (default [`DEFAULT_STICK`]; DESIGN §6.3).
    pub stick: u32,
    /// Total snapshot size budget, if any; `None` means no limit.
    pub budget: Option<u64>,
}

impl Default for PlanConfig {
    fn default() -> Self {
        Self {
            stick: DEFAULT_STICK,
            budget: None,
        }
    }
}

/// Which versions of a root the planner keeps (DESIGN §6.1).
///
/// There is no single default: a root someone named and a root taken for
/// its popularity default differently (decision 42), [`Self::NAMED`] and
/// [`Self::POPULAR`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VersionPolicy {
    /// The newest matching version.
    Latest,
    /// The newest version of each compatibility line ([`Ecosystem::line`]),
    /// of the `max` newest lines when it is given (at least one).
    LatestPerMajor {
        /// How many lines at most, newest first; `None` keeps every line.
        max: Option<u32>,
    },
    /// The `n` newest matching versions.
    LatestN(u32),
    /// The fewest newest versions that together account for at least
    /// `numerator / denominator` of the package's recent downloads, and at
    /// most `max` of them when it is given.
    CoverRecent {
        /// The share's numerator.
        numerator: u64,
        /// The share's denominator; must not be zero.
        denominator: u64,
        /// How many versions at most (at least one); `None` takes as many
        /// as the share needs.
        max: Option<u32>,
    },
}

impl VersionPolicy {
    /// The default for a root someone named: the newest version of each
    /// of the two newest compatibility lines (decision 42).
    pub const NAMED: Self = Self::LatestPerMajor { max: Some(2) };

    /// The default for a root of a popularity view: the newest versions
    /// that cover 80 % of the crate's recent downloads, at most four
    /// (decision 42).
    pub const POPULAR: Self = Self::CoverRecent {
        numerator: 4,
        denominator: 5,
        max: Some(4),
    };
}

/// How many roots a popularity view takes by default: the top 5,000 by
/// recent downloads (decision 42).
pub const DEFAULT_TOP: u32 = 5_000;

/// A root candidate: a package plus a popularity score.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Root<E: Ecosystem = Cargo> {
    /// The root's requirement.
    pub dep: Dep<E>,
    /// Its popularity score.
    pub score: u64,
    /// Which versions of the root are kept.
    pub policy: VersionPolicy,
}

impl<E: Ecosystem> Root<E> {
    /// A root someone named, with [`VersionPolicy::NAMED`].
    #[must_use]
    pub fn new(dep: Dep<E>, score: u64) -> Self {
        Self {
            dep,
            score,
            policy: VersionPolicy::NAMED,
        }
    }

    /// A root of a popularity view, with [`VersionPolicy::POPULAR`].
    #[must_use]
    pub fn popular(dep: Dep<E>, score: u64) -> Self {
        Self {
            dep,
            score,
            policy: VersionPolicy::POPULAR,
        }
    }
}

/// A version of the previous snapshot, with its age: the number of new
/// snapshots since it was last chosen, as the selection recorded it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrevVer<E: Ecosystem = Cargo> {
    /// The package version.
    pub ver: PkgVer<E>,
    /// New snapshots since it was last chosen; `0` in the snapshot that
    /// chose it.
    pub age: u32,
}

/// Inputs of the planner.
#[derive(Debug)]
pub struct PlanInput<E: Ecosystem = Cargo> {
    /// Upstream metadata.
    pub registry: Registry<E>,
    /// Root candidates, ranked by popularity.
    pub roots: Vec<Root<E>>,
    /// Pins, lockfile entries and this run's requests.
    pub mandatory: Vec<Dep<E>>,
    /// Versions of the previous snapshot.
    pub previous: Vec<PrevVer<E>>,
    /// Versions removed at once, overriding stickiness.
    pub drop: Vec<PkgVer<E>>,
    /// The run's configuration.
    pub config: PlanConfig,
    /// Whether this run makes a new snapshot (DESIGN §6.3): the versions
    /// not chosen age by one, those that reach `stick` leave, and a yanked
    /// version is sticky no more. A plan runs first without it; only if
    /// its files differ from the live snapshot's does it run again with
    /// it, and that run's result is the new snapshot. So an unchanged
    /// plan ages nothing, and no clock is read.
    pub new_snapshot: bool,
}

/// Why a root was cut from the plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CutReason {
    /// Its closure does not fit the budget.
    DoesNotFit,
    /// Its package version could not be resolved.
    Unresolved,
}

/// A cut root, with the reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cut {
    /// The root's package name.
    pub name: Name,
    /// Why it was cut.
    pub reason: CutReason,
}

/// The result of a planning run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanOutcome<E: Ecosystem = Cargo> {
    /// The selected package versions, each with its age: `0` if it was
    /// chosen this run, otherwise the recorded age of a sticky version,
    /// plus one when the run makes a new snapshot.
    pub selected: BTreeMap<PkgVer<E>, u32>,
    /// Descriptions of unresolvable mandatory entries and dependencies.
    pub unresolved: BTreeSet<String>,
    /// Roots that were cut, sorted by name.
    pub cut: Vec<Cut>,
    /// Mandatory entries that `drop` removed, as "name version". `drop`
    /// wins (DESIGN §6.3), but the conflict is reported.
    pub conflicts: BTreeSet<String>,
}

/// Run the selection strategy.
#[must_use]
pub fn plan<E: Ecosystem>(input: &PlanInput<E>) -> PlanOutcome<E> {
    let mut chosen: BTreeSet<PkgVer<E>> = BTreeSet::new();
    let mut unresolved: BTreeSet<String> = BTreeSet::new();
    let mut conflicts: BTreeSet<String> = BTreeSet::new();
    let mut graph = Graph::new(input);

    // 1. Mandatory entries: pins, lockfile entries, this run's requests.
    //    Resolution skips dropped versions, so a mandatory entry that only
    //    a dropped version could satisfy is reported, not silently skipped.
    for dep in &input.mandatory {
        match input.registry.resolve_mandatory(dep) {
            Some(info) => {
                // `drop` wins over a mandatory entry (DESIGN §6.3); the
                // conflict is reported (see `PlanOutcome::conflicts`).
                if is_dropped(&input.drop, &info.ver) {
                    conflicts.insert(format!("{} {}", info.ver.name, info.ver.version_text()));
                } else {
                    chosen.insert(info.ver.clone());
                }
            }
            None => {
                unresolved.insert(format!("{} {}", dep.name, dep.req_text()));
            }
        }
    }
    // Their closure is chosen this run as well.
    settle_closure(input, &mut graph, &mut chosen, &mut unresolved);

    // 2. Sticky selection: versions of the previous snapshot younger than
    //    `stick` after this run's aging, unless explicitly dropped, with
    //    their closure (DESIGN §6.3). A new snapshot ends a yanked
    //    version's stickiness; a pin or lockfile entry still chooses it.
    let aging = u32::from(input.new_snapshot);
    let mut selected = chosen.clone();
    for prev in &input.previous {
        if is_dropped(&input.drop, &prev.ver) {
            continue;
        }
        let yanked = input
            .registry
            .get(&prev.ver.name, &prev.ver.version)
            .is_some_and(|info| info.yanked);
        if input.new_snapshot && yanked {
            continue;
        }
        if prev.age.saturating_add(aging) < input.config.stick {
            selected.insert(prev.ver.clone());
        }
    }

    // Upstream deletion removes a version at once (like `drop`).
    selected.retain(|v| input.registry.get(&v.name, &v.version).is_some());

    // 3. Closure over the selected versions. A version whose dependency
    //    cannot be resolved is dropped from the selection (DESIGN §7.1),
    //    which can in turn unseat its dependents, so this settles in rounds.
    settle_closure(input, &mut graph, &mut selected, &mut unresolved);
    // Versions that survive from the chosen closure stay "chosen this run".
    chosen.retain(|v| selected.contains(v));

    // 4. Budget: greedy by marginal cost (score / cost), all or nothing.
    //    Without a budget every root is taken, in rank order.
    apply_budget(
        input,
        &mut graph,
        &mut selected,
        &mut chosen,
        input.config.budget.unwrap_or(u64::MAX),
    );

    // 5. Cut roots.
    let cut = cut_roots(input, &mut graph, &selected, &mut unresolved);

    // Every optional dependency of the selection left out (E3).
    for ver in &selected {
        let Some(info) = input.registry.get(&ver.name, &ver.version) else {
            continue;
        };
        for dep in info.deps.iter().filter(|dep| dep.optional) {
            let resolved = input.registry.resolve_skipping(dep, &input.drop);
            if resolved.is_none_or(|next| !selected.contains(&next.ver)) {
                unresolved.insert(format!(
                    "optional dependency {} of {}, left out",
                    dep.name,
                    dep.req_text()
                ));
            }
        }
    }

    // 6. The age of every selected version (DESIGN §6.3). A version only
    //    the closure of a sticky one brings in, and not in the previous
    //    snapshot, starts at 0.
    let selected = selected
        .into_iter()
        .map(|ver| {
            let age = if chosen.contains(&ver) {
                0
            } else {
                input
                    .previous
                    .iter()
                    .find(|prev| prev.ver == ver)
                    .map_or(0, |prev| prev.age.saturating_add(aging))
            };
            (ver, age)
        })
        .collect();

    PlanOutcome {
        selected,
        unresolved,
        cut,
        conflicts,
    }
}

/// One resolved dependency edge of the version graph: its target's
/// number, or [`Graph::NONE`] when nothing resolves.
#[derive(Clone, Copy, Debug)]
struct Edge {
    to: u32,
    optional: bool,
}

/// Where a version stands in the graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Not reached yet.
    Unknown,
    /// Being reached by the current expansion.
    Pending,
    /// Its required dependencies all resolve, transitively.
    Alive,
    /// A required dependency fails, transitively (DESIGN §7.1).
    Dead,
}

/// The registry's versions as a numbered graph, built once per run (E10).
///
/// Every version gets a `u32`, in name then version order, so closures are
/// sorted `Vec<u32>` instead of sets of cloned names and versions.
/// Dependencies are resolved against `drop` once per distinct requirement,
/// and a version's edges only when it is first reached. Whether a version
/// is alive is a property of the graph, not of the seed it is reached
/// from: it is settled once, for everything one expansion reaches.
pub(crate) struct Graph<'a, E: Ecosystem> {
    input: &'a PlanInput<E>,
    infos: Vec<&'a PkgVersionInfo<E>>,
    ranges: BTreeMap<&'a str, (u32, u32)>,
    resolved: BTreeMap<(&'a str, String), u32>,
    edges: Vec<Option<Box<[Edge]>>>,
    state: Vec<State>,
    /// Marks for one traversal: `stamp[id] == generation` when visited.
    stamp: Vec<u32>,
    generation: u32,
}

impl<'a, E: Ecosystem> Graph<'a, E> {
    const NONE: u32 = u32::MAX;

    pub(crate) fn new(input: &'a PlanInput<E>) -> Self {
        let mut infos: Vec<&'a PkgVersionInfo<E>> = Vec::new();
        let mut ranges = BTreeMap::new();
        for (name, versions) in &input.registry.map {
            let start = infos.len();
            let mut sorted: Vec<&PkgVersionInfo<E>> = versions.iter().collect();
            // Stable, so of two equal versions the first inserted comes
            // first, the one `Registry::get` finds.
            sorted.sort_by(|a, b| a.ver.version.cmp(&b.ver.version));
            infos.extend(sorted);
            ranges.insert(name.as_str(), (number(start), number(infos.len())));
        }
        let count = infos.len();
        Self {
            input,
            infos,
            ranges,
            resolved: BTreeMap::new(),
            edges: vec![None; count],
            state: vec![State::Unknown; count],
            stamp: vec![0; count],
            generation: 0,
        }
    }

    fn len(&self) -> usize {
        self.infos.len()
    }

    fn ver(&self, id: u32) -> &'a PkgVer<E> {
        &self.infos[id as usize].ver
    }

    fn size(&self, id: u32) -> u64 {
        self.infos[id as usize].size
    }

    /// The number of a version, `None` when the registry does not hold it.
    fn id(&self, ver: &PkgVer<E>) -> Option<u32> {
        let &(start, end) = self.ranges.get(ver.name.as_str())?;
        let slice = &self.infos[start as usize..end as usize];
        let at = slice.partition_point(|info| info.ver.version < ver.version);
        (at < slice.len() && slice[at].ver.version == ver.version).then(|| start + number(at))
    }

    /// Resolve a dependency as `Registry::resolve_skipping` does with
    /// `drop`, once per distinct name and requirement.
    fn resolve(&mut self, dep: &'a Dep<E>) -> u32 {
        let key = (dep.name.as_str(), dep.req_text());
        if let Some(&to) = self.resolved.get(&key) {
            return to;
        }
        let to = self
            .input
            .registry
            .resolve_skipping(dep, &self.input.drop)
            .and_then(|info| self.id(&info.ver))
            .unwrap_or(Self::NONE);
        self.resolved.insert(key, to);
        to
    }

    /// Reach everything `seed` reaches, through optional edges too, and
    /// settle which of the newly reached versions are alive.
    ///
    /// What an earlier expansion reached is settled already, and none of
    /// its edges lead into the new versions (it reached all it could), so
    /// one backward pass over the new ones settles them.
    fn expand(&mut self, seed: u32) {
        if self.state[seed as usize] != State::Unknown {
            return;
        }
        let mut new: Vec<u32> = Vec::new();
        let mut work = vec![seed];
        while let Some(id) = work.pop() {
            if self.state[id as usize] != State::Unknown {
                continue;
            }
            self.state[id as usize] = State::Pending;
            new.push(id);
            let info = self.infos[id as usize];
            let edges: Box<[Edge]> = info
                .deps
                .iter()
                .map(|dep| Edge {
                    to: self.resolve(dep),
                    optional: dep.optional,
                })
                .collect();
            for edge in &edges {
                if edge.to != Self::NONE && self.state[edge.to as usize] == State::Unknown {
                    work.push(edge.to);
                }
            }
            self.edges[id as usize] = Some(edges);
        }
        // Required edges between new versions, by target.
        let mut back: Vec<(u32, u32)> = Vec::new();
        let mut dead: Vec<u32> = Vec::new();
        for &id in &new {
            let mut bad = false;
            for edge in self.edges[id as usize].iter().flatten() {
                if edge.optional {
                    continue;
                }
                if edge.to == Self::NONE {
                    bad = true;
                } else {
                    match self.state[edge.to as usize] {
                        State::Dead => bad = true,
                        State::Pending => back.push((edge.to, id)),
                        State::Alive | State::Unknown => {}
                    }
                }
            }
            if bad {
                self.state[id as usize] = State::Dead;
                dead.push(id);
            }
        }
        back.sort_unstable();
        while let Some(id) = dead.pop() {
            let from = back.partition_point(|&(to, _)| to < id);
            for &(to, source) in &back[from..] {
                if to != id {
                    break;
                }
                if self.state[source as usize] == State::Pending {
                    self.state[source as usize] = State::Dead;
                    dead.push(source);
                }
            }
        }
        for id in new {
            if self.state[id as usize] == State::Pending {
                self.state[id as usize] = State::Alive;
            }
        }
    }

    /// Whether the version's closure is complete: every required
    /// dependency resolves, transitively.
    fn alive(&mut self, id: u32) -> bool {
        self.expand(id);
        self.state[id as usize] == State::Alive
    }

    /// The closure of `seed`, sorted, or `None` when it is incomplete: the
    /// seed plus every alive version it reaches through alive ones. An
    /// optional dependency that is dead or does not resolve is left out
    /// with what only it brings in (E3); a required one cannot be, or the
    /// seed would be dead.
    fn closure(&mut self, seed: u32) -> Option<Vec<u32>> {
        if !self.alive(seed) {
            return None;
        }
        self.generation += 1;
        let generation = self.generation;
        let mut set = Vec::new();
        let mut work = vec![seed];
        while let Some(id) = work.pop() {
            if self.stamp[id as usize] == generation {
                continue;
            }
            self.stamp[id as usize] = generation;
            set.push(id);
            for edge in self.edges[id as usize].iter().flatten() {
                if edge.to != Self::NONE
                    && self.state[edge.to as usize] == State::Alive
                    && self.stamp[edge.to as usize] != generation
                {
                    work.push(edge.to);
                }
            }
        }
        set.sort_unstable();
        Some(set)
    }

    /// The closure of a version, as versions, or `None` when it is
    /// incomplete or the registry does not hold it.
    pub(crate) fn closure_of(&mut self, ver: &PkgVer<E>) -> Option<BTreeSet<PkgVer<E>>> {
        let id = self.id(ver)?;
        let closure = self.closure(id)?;
        Some(closure.into_iter().map(|id| self.ver(id).clone()).collect())
    }

    /// The closure of a root under its version policy: the union of the
    /// closures of the versions the policy keeps, or `None` when any of
    /// them is incomplete or the policy keeps nothing.
    fn root_closure(&mut self, root: &Root<E>) -> Option<Vec<u32>> {
        let seeds = self
            .input
            .registry
            .policy_seeds(&root.dep, root.policy, &self.input.drop);
        if seeds.is_empty() {
            return None;
        }
        let mut union: Vec<u32> = Vec::new();
        for seed in &seeds {
            let id = self.id(seed)?;
            union.extend(self.closure(id)?);
        }
        union.sort_unstable();
        union.dedup();
        Some(union)
    }

    /// Whether every version a root's policy keeps has a complete closure.
    fn root_resolvable(&mut self, root: &Root<E>) -> bool {
        let seeds = self
            .input
            .registry
            .policy_seeds(&root.dep, root.policy, &self.input.drop);
        !seeds.is_empty()
            && seeds
                .iter()
                .all(|seed| self.id(seed).is_some_and(|id| self.alive(id)))
    }
}

/// A position as a version number.
fn number(at: usize) -> u32 {
    u32::try_from(at).expect("fewer than 4 billion versions")
}

/// A budget candidate: a root and its closure, with what of it is not
/// selected yet (P7, E10).
///
/// The closures are computed once, at the start. After a root is taken,
/// only the candidates holding the taken versions are updated, so a round
/// costs no closure and no pass over every root.
struct Candidate<'a, E: Ecosystem> {
    root: &'a Root<E>,
    /// Position in the candidate list, which keeps the input's order: the
    /// last tie-break.
    pos: usize,
    /// The root's closure, as version numbers.
    closure: Vec<u32>,
    /// How many versions of the closure are not selected yet.
    remaining: usize,
    /// Their cost, in bytes.
    cost: u64,
    /// Whether it was already chosen again in this run.
    refreshed: bool,
    /// Bumped whenever `cost` changes, to invalidate stale heap entries.
    version: u64,
}

/// Compare two score/cost ratios; a zero cost beats any other.
fn compare_ratio(score_a: u64, cost_a: u64, score_b: u64, cost_b: u64) -> Ordering {
    match (cost_a, cost_b) {
        (0, 0) => score_a.cmp(&score_b),
        (0, _) => Ordering::Greater,
        (_, 0) => Ordering::Less,
        _ => (u128::from(score_a) * u128::from(cost_b))
            .cmp(&(u128::from(score_b) * u128::from(cost_a))),
    }
}

/// Record that a root was chosen this run: every selected version of its
/// closure is chosen.
fn refresh_chosen<E: Ecosystem>(
    graph: &Graph<'_, E>,
    candidate: &Candidate<'_, E>,
    sel: &[bool],
    chosen: &mut BTreeSet<PkgVer<E>>,
) {
    for &id in &candidate.closure {
        if sel[id as usize] {
            chosen.insert(graph.ver(id).clone());
        }
    }
}

/// A priority-queue entry: a snapshot of a candidate's cached ratio.
///
/// A take changes the costs of the candidates that contain the taken
/// versions, so their entries are re-pushed with a new `version`; stale
/// entries are skipped when popped (P7).
struct Entry<'a> {
    root_score: u64,
    cost: u64,
    name: &'a str,
    pos: usize,
    version: u64,
}

impl<'a> Entry<'a> {
    fn new<E: Ecosystem>(candidate: &Candidate<'a, E>) -> Self {
        Self {
            root_score: candidate.root.score,
            cost: candidate.cost,
            name: &candidate.root.dep.name,
            pos: candidate.pos,
            version: candidate.version,
        }
    }
}

impl PartialEq for Entry<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Entry<'_> {}

impl PartialOrd for Entry<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Entry<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_ratio(self.root_score, self.cost, other.root_score, other.cost)
            .then_with(|| self.root_score.cmp(&other.root_score))
            .then_with(|| other.name.cmp(self.name))
            .then_with(|| other.pos.cmp(&self.pos))
    }
}

/// Greedy budget loop, lazily (P7).
///
/// A priority queue over the cached ratios yields the best candidate; its
/// remaining closure is exact, so it is taken when it fits the budget and
/// skipped (not dropped) when it does not, to be reconsidered after the
/// selection grew. Costs and the queue are maintained incrementally
/// through a version-to-candidate index, so no round recomputes a closure
/// and no round scans every root.
fn apply_budget<E: Ecosystem>(
    input: &PlanInput<E>,
    graph: &mut Graph<'_, E>,
    selected: &mut BTreeSet<PkgVer<E>>,
    chosen: &mut BTreeSet<PkgVer<E>>,
    budget: u64,
) {
    let mut sel = vec![false; graph.len()];
    for ver in selected.iter() {
        if let Some(id) = graph.id(ver) {
            sel[id as usize] = true;
        }
    }
    let mut candidates: Vec<Candidate<'_, E>> = Vec::new();
    for root in &input.roots {
        // A root whose closure is incomplete is never added: it is cut as
        // unresolved instead (DESIGN §7.1). The closure covers every
        // version the root's policy keeps (DESIGN §6.1).
        let Some(closure) = graph.root_closure(root) else {
            continue;
        };
        let (remaining, cost) = closure
            .iter()
            .filter(|&&id| !sel[id as usize])
            .fold((0, 0u64), |(count, cost), &id| {
                (count + 1, cost + graph.size(id))
            });
        let pos = candidates.len();
        candidates.push(Candidate {
            root,
            pos,
            closure,
            remaining,
            cost,
            version: 0,
            refreshed: false,
        });
    }
    // Which candidates hold which version, so a take only touches the
    // candidates it can affect.
    let mut holders: Vec<Vec<u32>> = vec![Vec::new(); graph.len()];
    for candidate in &candidates {
        for &id in &candidate.closure {
            holders[id as usize].push(number(candidate.pos));
        }
    }
    let mut heap: BinaryHeap<Entry<'_>> = BinaryHeap::new();
    let mut total = total_size(input, selected);
    for candidate in &mut candidates {
        if candidate.remaining == 0 {
            // The whole closure is already selected: the root is chosen
            // again.
            if !candidate.closure.is_empty() {
                refresh_chosen(graph, candidate, &sel, chosen);
                candidate.refreshed = true;
            }
            continue;
        }
        heap.push(Entry::new(candidate));
    }
    loop {
        let mut deferred: Vec<Entry<'_>> = Vec::new();
        let mut best: Option<usize> = None;
        while let Some(entry) = heap.pop() {
            let candidate = &candidates[entry.pos];
            if entry.version != candidate.version || candidate.remaining == 0 {
                continue; // a stale entry from before the last update
            }
            if total.saturating_add(candidate.cost) <= budget {
                best = Some(entry.pos);
                break;
            }
            deferred.push(entry);
        }
        heap.extend(deferred);
        let Some(pos) = best else {
            return;
        };
        let taken: Vec<u32> = candidates[pos]
            .closure
            .iter()
            .copied()
            .filter(|&id| !sel[id as usize])
            .collect();
        let mut touched: Vec<u32> = Vec::new();
        for &id in &taken {
            let size = graph.size(id);
            sel[id as usize] = true;
            let ver = graph.ver(id);
            selected.insert(ver.clone());
            // A root taken by the budget is chosen this run.
            chosen.insert(ver.clone());
            total = total.saturating_add(size);
            for &holder in &holders[id as usize] {
                let candidate = &mut candidates[holder as usize];
                candidate.remaining -= 1;
                candidate.cost -= size;
                touched.push(holder);
            }
        }
        touched.sort_unstable();
        touched.dedup();
        for &holder in &touched {
            let candidate = &mut candidates[holder as usize];
            candidate.version += 1;
            if candidate.remaining > 0 {
                heap.push(Entry::new(candidate));
            } else if !candidate.refreshed {
                // Taken, or just became fully selected: chosen again.
                refresh_chosen(graph, candidate, &sel, chosen);
                candidate.refreshed = true;
            }
        }
    }
}

/// Compute the cut roots, recording unresolvable roots in `unresolved`.
fn cut_roots<E: Ecosystem>(
    input: &PlanInput<E>,
    graph: &mut Graph<'_, E>,
    selected: &BTreeSet<PkgVer<E>>,
    unresolved: &mut BTreeSet<String>,
) -> Vec<Cut> {
    let mut cut: Vec<Cut> = Vec::new();
    for root in ranked_roots(input) {
        let resolvable = graph.root_resolvable(root);
        if !resolvable {
            let text = format!("{} {}", root.dep.name, root.dep.req_text());
            if !unresolved.contains(&text) {
                unresolved.insert(text);
            }
            cut.push(Cut {
                name: root.dep.name.clone(),
                reason: CutReason::Unresolved,
            });
            continue;
        }
        let seeds = input
            .registry
            .policy_seeds(&root.dep, root.policy, &input.drop);
        if seeds.iter().all(|seed| selected.contains(seed)) {
            continue;
        }
        cut.push(Cut {
            name: root.dep.name.clone(),
            reason: CutReason::DoesNotFit,
        });
    }
    cut
}

/// Are the roots ordered by score (descending), then by name?
fn ranked_roots<E: Ecosystem>(input: &PlanInput<E>) -> Vec<&Root<E>> {
    let mut roots: Vec<&Root<E>> = input.roots.iter().collect();
    roots.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.dep.name.cmp(&b.dep.name))
    });
    roots
}

fn is_dropped<E: Ecosystem>(drop: &[PkgVer<E>], ver: &PkgVer<E>) -> bool {
    drop.iter().any(|d| d == ver)
}

fn size_of<E: Ecosystem>(input: &PlanInput<E>, ver: &PkgVer<E>) -> u64 {
    input
        .registry
        .get(&ver.name, &ver.version)
        .map_or(0, |i| i.size)
}

fn total_size<E: Ecosystem>(input: &PlanInput<E>, selected: &BTreeSet<PkgVer<E>>) -> u64 {
    selected.iter().map(|v| size_of(input, v)).sum()
}

/// Grow `selected` to its closure and settle it: a version whose
/// dependency cannot be resolved is removed, which can remove its
/// dependents too, so the loop repeats until nothing changes.
///
/// A removed version is skipped by resolution from then on, as a dropped
/// one is (DESIGN §7.1): a dependent moves to an older complete version,
/// or is removed in turn. Without that, a dependent would add it back on
/// every pass and the loop would never end. Every version is removed at
/// most once and the set of versions is finite, so the loop ends.
fn settle_closure<E: Ecosystem>(
    input: &PlanInput<E>,
    graph: &mut Graph<'_, E>,
    selected: &mut BTreeSet<PkgVer<E>>,
    unresolved: &mut BTreeSet<String>,
) {
    let mut skip: Vec<PkgVer<E>> = input.drop.clone();
    loop {
        let mut changed = false;
        let mut work: Vec<PkgVer<E>> = selected.iter().cloned().collect();
        while let Some(ver) = work.pop() {
            if !selected.contains(&ver) {
                continue;
            }
            let Some(info) = input.registry.get(&ver.name, &ver.version) else {
                unresolved.insert(format!("{} {}", ver.name, ver.version_text()));
                selected.remove(&ver);
                changed = true;
                continue;
            };
            let mut complete = true;
            for dep in &info.deps {
                let resolved = input.registry.resolve_skipping(dep, &skip).filter(|next| {
                    !dep.optional || graph.id(&next.ver).is_some_and(|id| graph.alive(id))
                });
                if let Some(next) = resolved {
                    if selected.insert(next.ver.clone()) {
                        work.push(next.ver.clone());
                        changed = true;
                    }
                } else if dep.optional {
                    // Left out; noted once the selection is final.
                } else {
                    unresolved.insert(format!("dependency {} of {}", dep.name, dep.req_text()));
                    complete = false;
                    break;
                }
            }
            if !complete {
                selected.remove(&ver);
                skip.push(ver);
                changed = true;
            }
        }
        if !changed {
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn ver(text: &str) -> semver::Version {
        Cargo::parse_version(text).unwrap_or_else(|| panic!("bad test version {text}"))
    }

    fn req(text: &str) -> semver::VersionReq {
        Cargo::parse_req(text).unwrap_or_else(|| panic!("bad test requirement {text}"))
    }

    fn pv(name: &str, version: &str) -> PkgVer {
        PkgVer::new(name, ver(version))
    }

    fn dep(name: &str, req_text: &str) -> Dep {
        Dep::new(name, req(req_text))
    }

    fn info(ver: PkgVer, deps: Vec<Dep>, size: u64) -> PkgVersionInfo {
        PkgVersionInfo {
            ver,
            deps,
            yanked: false,
            size,
        }
    }

    fn yanked(ver: PkgVer, size: u64) -> PkgVersionInfo {
        PkgVersionInfo {
            ver,
            deps: vec![],
            yanked: true,
            size,
        }
    }

    fn registry_with_closure() -> Registry {
        let mut r = Registry::new();
        r.insert(info(
            pv("a", "1.0.0"),
            vec![dep("b", "^1"), dep("c", "=2.0.0")],
            1,
        ));
        r.insert(info(pv("b", "1.0.0"), vec![], 1));
        r.insert(info(pv("b", "1.5.0"), vec![], 1));
        r.insert(yanked(pv("b", "2.0.0"), 1));
        r.insert(info(pv("c", "2.0.0"), vec![], 1));
        r
    }

    fn input(registry: Registry, roots: Vec<Root>, mandatory: Vec<Dep>) -> PlanInput {
        PlanInput {
            registry,
            roots,
            mandatory,
            previous: vec![],
            drop: vec![],
            config: PlanConfig::default(),
            new_snapshot: false,
        }
    }

    /// DESIGN §7.1: every selected version has every dependency met by a
    /// selected version.
    fn assert_closure_complete(input: &PlanInput, outcome: &PlanOutcome) {
        for ver in outcome.selected.keys() {
            let info = input
                .registry
                .get(&ver.name, &ver.version)
                .unwrap_or_else(|| panic!("selected {ver:?} is not in the registry"));
            for dep in &info.deps {
                let met = outcome.selected.keys().any(|candidate| {
                    candidate.name == dep.name && Cargo::req_matches(&dep.req, &candidate.version)
                });
                assert!(
                    met,
                    "selected {} {} has unmet dependency {} {}",
                    ver.name,
                    ver.version_text(),
                    dep.name,
                    dep.req_text()
                );
            }
        }
    }

    #[test]
    fn version_ordering_uses_semver() {
        assert!(ver("1.2.0") < ver("1.10.0"));
        assert!(ver("1.0.0") < ver("1.0.1"));
        assert!(ver("2.0.0") > ver("1.9.9"));
        // Pre-releases sort below their release.
        assert!(ver("1.0.0-alpha.1") < ver("1.0.0"));
    }

    #[test]
    fn canary_requirements_match_cargo_rules() {
        // `1.*` is a major-version wildcard: it must not match 2.x.
        assert!(req("1.*").matches(&ver("1.5.0")));
        assert!(!req("1.*").matches(&ver("2.0.0")));
        // Comma ranges are conjunctions.
        assert!(req(">=1.2.0, <1.5.0").matches(&ver("1.4.9")));
        assert!(!req(">=1.2.0, <1.5.0").matches(&ver("1.5.0")));
        assert!(!req(">=1.2.0, <1.5.0").matches(&ver("1.1.0")));
        // `<`, `>` and `<=` exist.
        assert!(req("<2.0.0").matches(&ver("1.9.0")));
        assert!(!req("<2.0.0").matches(&ver("2.0.0")));
        assert!(req(">1.0.0").matches(&ver("1.0.1")));
        assert!(!req(">1.0.0").matches(&ver("1.0.0")));
        assert!(req("<=1.0.0").matches(&ver("1.0.0")));
        // A bare version is a caret requirement, as in Cargo.
        assert!(req("1.2.3").matches(&ver("1.9.0")));
        assert!(!req("1.2.3").matches(&ver("2.0.0")));
        assert!(!req("1.2.3").matches(&ver("1.2.2")));
        // `^` and `~`.
        assert!(req("^1.2.3").matches(&ver("1.9.0")));
        assert!(!req("^1.2.3").matches(&ver("2.0.0")));
        assert!(req("~1.2.3").matches(&ver("1.2.9")));
        assert!(!req("~1.2.3").matches(&ver("1.3.0")));
        // A leading `=` is an exact pin.
        assert!(req("=1.2.3").matches(&ver("1.2.3")));
        assert!(!req("=1.2.3").matches(&ver("1.2.4")));
        assert!(req("*").matches(&ver("0.1.0")));
        assert!(req("latest").matches(&ver("7.7.7")));
    }

    #[test]
    fn canary_zero_x_caret_rules() {
        // Cargo's caret rules for 0.x: `^0.2.3` allows 0.2.x only.
        assert!(req("^0.2.3").matches(&ver("0.2.9")));
        assert!(!req("^0.2.3").matches(&ver("0.3.0")));
        assert!(!req("^0.2.3").matches(&ver("0.2.2")));
        // `^0.0.3` allows only 0.0.3.
        assert!(req("^0.0.3").matches(&ver("0.0.3")));
        assert!(!req("^0.0.3").matches(&ver("0.0.4")));
        // `^0` allows any 0.y.z with y > 0, but not 1.0.0.
        assert!(req("^0").matches(&ver("0.9.0")));
        assert!(!req("^0").matches(&ver("1.0.0")));
    }

    #[test]
    fn canary_prereleases_need_to_be_requested() {
        // Not requested: a pre-release does not satisfy the requirement.
        assert!(!req("^1.0.0").matches(&ver("1.1.0-alpha.1")));
        assert!(!req("*").matches(&ver("0.1.0-beta")));
        // Requested explicitly: it matches.
        assert!(req("^1.1.0-alpha.1").matches(&ver("1.1.0-alpha.2")));
        assert!(req(">=1.0.0-alpha").matches(&ver("1.0.0-beta")));
        // Build metadata is ignored by requirement matching, but it is
        // part of the version's identity.
        assert!(req("=1.2.3").matches(&ver("1.2.3+build.7")));
        assert!(ver("1.2.3") < ver("1.2.3+build.7"));
    }

    #[test]
    fn canary_unparseable_requirements_are_rejected() {
        assert!(Cargo::parse_req("no such thing").is_none());
        assert!(Cargo::parse_req(">=1.2, <").is_none());
        assert!(Cargo::parse_version("one.two.three").is_none());
        assert!(Dep::<Cargo>::parse("x", "!!").is_none());
        assert!(PkgVer::<Cargo>::parse("x", "1.2").is_none());
    }

    #[test]
    fn wildcard_requirement_does_not_pull_in_the_next_major() {
        let mut registry = Registry::new();
        registry.insert(info(pv("a", "1.0.0"), vec![dep("b", "1.*")], 1));
        registry.insert(info(pv("b", "1.5.0"), vec![], 1));
        registry.insert(info(pv("b", "2.0.0"), vec![], 1));
        let input = input(registry, vec![], vec![dep("a", "*")]);
        let outcome = plan(&input);
        assert!(outcome.selected.contains_key(&pv("b", "1.5.0")));
        assert!(!outcome.selected.contains_key(&pv("b", "2.0.0")));
    }

    #[test]
    fn closure_adds_resolved_dependencies() {
        let input = input(registry_with_closure(), vec![], vec![dep("a", "*")]);
        let outcome = plan(&input);
        assert!(outcome.selected.contains_key(&pv("a", "1.0.0")));
        assert!(outcome.selected.contains_key(&pv("b", "1.5.0")));
        assert!(outcome.selected.contains_key(&pv("c", "2.0.0")));
        assert!(!outcome.selected.contains_key(&pv("b", "2.0.0")));
        assert!(outcome.unresolved.is_empty());
        assert_closure_complete(&input, &outcome);
    }

    /// The input of the next run after `previous`, as the caller builds it
    /// from the recorded selection (DESIGN §6.3).
    fn next_input(
        registry: &Registry,
        roots: Vec<Root>,
        previous: &PlanOutcome,
        new_snapshot: bool,
    ) -> PlanInput {
        PlanInput {
            registry: Registry {
                map: registry.map.clone(),
                recent_downloads: registry.recent_downloads.clone(),
            },
            roots,
            mandatory: vec![],
            previous: previous
                .selected
                .iter()
                .map(|(ver, age)| PrevVer {
                    ver: ver.clone(),
                    age: *age,
                })
                .collect(),
            drop: vec![],
            config: PlanConfig::default(),
            new_snapshot,
        }
    }

    /// A root on `name`, at the latest version.
    fn root(name: &str) -> Root {
        Root {
            dep: dep(name, "*"),
            policy: VersionPolicy::Latest,
            score: 10,
        }
    }

    #[test]
    fn a_version_stays_for_25_new_snapshots_and_leaves_at_the_26th() {
        let mut registry = Registry::new();
        registry.insert(info(pv("x", "1.0.0"), vec![], 1));
        // Chosen as a root, at age 0.
        let empty = PlanOutcome {
            selected: BTreeMap::new(),
            unresolved: BTreeSet::new(),
            cut: vec![],
            conflicts: BTreeSet::new(),
        };
        let mut run = plan(&next_input(&registry, vec![root("x")], &empty, true));
        assert_eq!(run.selected.get(&pv("x", "1.0.0")), Some(&0));
        // No longer a root: each new snapshot ages it by one.
        for snapshot in 1..DEFAULT_STICK {
            run = plan(&next_input(&registry, vec![], &run, true));
            assert_eq!(
                run.selected.get(&pv("x", "1.0.0")),
                Some(&snapshot),
                "new snapshot {snapshot}"
            );
        }
        run = plan(&next_input(&registry, vec![], &run, true));
        assert!(
            run.selected.is_empty(),
            "gone at new snapshot {DEFAULT_STICK}"
        );
    }

    #[test]
    fn an_unchanged_plan_ages_nothing() {
        let mut registry = Registry::new();
        registry.insert(info(pv("x", "1.0.0"), vec![], 1));
        let previous = PlanOutcome {
            selected: BTreeMap::from([(pv("x", "1.0.0"), DEFAULT_STICK - 1)]),
            unresolved: BTreeSet::new(),
            cut: vec![],
            conflicts: BTreeSet::new(),
        };
        // Any number of plans that make no new snapshot keep it as it was.
        let mut run = plan(&next_input(&registry, vec![], &previous, false));
        for _ in 0..100 {
            run = plan(&next_input(&registry, vec![], &run, false));
        }
        assert_eq!(run.selected, previous.selected);
        // The next new snapshot is its last chance, gone.
        let run = plan(&next_input(&registry, vec![], &run, true));
        assert!(run.selected.is_empty());
    }

    #[test]
    fn chosen_again_starts_over_at_0() {
        let mut registry = Registry::new();
        registry.insert(info(pv("x", "1.0.0"), vec![], 1));
        let previous = PlanOutcome {
            selected: BTreeMap::from([(pv("x", "1.0.0"), DEFAULT_STICK - 1)]),
            unresolved: BTreeSet::new(),
            cut: vec![],
            conflicts: BTreeSet::new(),
        };
        let run = plan(&next_input(&registry, vec![root("x")], &previous, true));
        assert_eq!(run.selected.get(&pv("x", "1.0.0")), Some(&0));
        let run = plan(&next_input(&registry, vec![], &run, true));
        assert_eq!(run.selected.get(&pv("x", "1.0.0")), Some(&1));
    }

    #[test]
    fn a_yanked_version_leaves_at_the_next_new_snapshot_unless_pinned() {
        let mut registry = Registry::new();
        registry.insert(yanked(pv("y", "1.0.0"), 1));
        registry.insert(info(pv("y", "1.5.0"), vec![], 1));
        let previous = PlanOutcome {
            selected: BTreeMap::from([(pv("y", "1.0.0"), 3)]),
            unresolved: BTreeSet::new(),
            cut: vec![],
            conflicts: BTreeSet::new(),
        };
        // Without a new snapshot, the yank changes nothing yet.
        let run = plan(&next_input(&registry, vec![], &previous, false));
        assert_eq!(run.selected, previous.selected);
        // At the next new snapshot it leaves, young as it is.
        let run = plan(&next_input(&registry, vec![], &previous, true));
        assert!(run.selected.is_empty(), "{:?}", run.selected);
        // Unless a pin or lockfile entry names it, which chooses it again.
        let mut pinned = next_input(&registry, vec![], &previous, true);
        pinned.mandatory = vec![dep("y", "=1.0.0")];
        let run = plan(&pinned);
        assert_eq!(run.selected.get(&pv("y", "1.0.0")), Some(&0));
    }

    #[test]
    fn drop_overrides_sticky() {
        let mut registry = Registry::new();
        registry.insert(info(pv("x", "1.0.0"), vec![], 1));
        let previous = PlanOutcome {
            selected: BTreeMap::from([(pv("x", "1.0.0"), 0)]),
            unresolved: BTreeSet::new(),
            cut: vec![],
            conflicts: BTreeSet::new(),
        };
        let mut input = next_input(&registry, vec![], &previous, false);
        input.drop = vec![pv("x", "1.0.0")];
        assert!(plan(&input).selected.is_empty());
    }

    #[test]
    fn sticky_closure_is_kept_sticky() {
        // x is chosen by a root in run 1; in run 2 nothing is a root, but x
        // stays sticky and drags its dependency y along, both one older.
        let mut registry = Registry::new();
        registry.insert(info(pv("x", "1.0.0"), vec![dep("y", "^1")], 1));
        registry.insert(info(pv("y", "1.0.0"), vec![], 1));
        let empty = PlanOutcome {
            selected: BTreeMap::new(),
            unresolved: BTreeSet::new(),
            cut: vec![],
            conflicts: BTreeSet::new(),
        };
        let run1 = plan(&next_input(&registry, vec![root("x")], &empty, true));
        assert_eq!(run1.selected.get(&pv("y", "1.0.0")), Some(&0));
        let run2 = plan(&next_input(&registry, vec![], &run1, true));
        assert_eq!(run2.selected.get(&pv("x", "1.0.0")), Some(&1));
        assert_eq!(run2.selected.get(&pv("y", "1.0.0")), Some(&1));
    }

    #[test]
    fn budget_takes_best_score_per_cost() {
        let mut registry = Registry::new();
        registry.insert(info(pv("r1", "1.0.0"), vec![dep("shared", "*")], 10));
        registry.insert(info(pv("r2", "1.0.0"), vec![], 10));
        registry.insert(info(pv("shared", "1.0.0"), vec![], 5));
        let input = PlanInput {
            registry,
            roots: vec![
                Root {
                    dep: dep("r1", "*"),
                    policy: VersionPolicy::Latest,
                    score: 100,
                },
                Root {
                    dep: dep("r2", "*"),
                    policy: VersionPolicy::Latest,
                    score: 90,
                },
            ],
            mandatory: vec![],
            previous: vec![],
            drop: vec![],
            config: PlanConfig {
                stick: DEFAULT_STICK,
                budget: Some(20),
            },
            new_snapshot: false,
        };
        let outcome = plan(&input);
        // r2 has the better score/cost (9 > 100/15), so it is taken first;
        // r1 then no longer fits (10 + 15 > 20).
        assert!(outcome.selected.contains_key(&pv("r2", "1.0.0")));
        assert!(!outcome.selected.contains_key(&pv("r1", "1.0.0")));
        assert!(
            outcome
                .cut
                .iter()
                .any(|c| c.name == "r1" && c.reason == CutReason::DoesNotFit)
        );
    }

    #[test]
    fn root_is_added_whole() {
        let mut registry = Registry::new();
        registry.insert(info(pv("big", "1.0.0"), vec![], 20));
        registry.insert(info(pv("small", "1.0.0"), vec![], 5));
        let input = PlanInput {
            registry,
            roots: vec![
                Root {
                    dep: dep("big", "*"),
                    policy: VersionPolicy::Latest,
                    score: 100,
                },
                Root {
                    dep: dep("small", "*"),
                    policy: VersionPolicy::Latest,
                    score: 10,
                },
            ],
            mandatory: vec![],
            previous: vec![],
            drop: vec![],
            config: PlanConfig {
                stick: DEFAULT_STICK,
                budget: Some(10),
            },
            new_snapshot: false,
        };
        let outcome = plan(&input);
        // big alone (20) does not fit, so it is skipped whole; small (5) fits.
        assert!(outcome.selected.contains_key(&pv("small", "1.0.0")));
        assert!(!outcome.selected.contains_key(&pv("big", "1.0.0")));
        assert!(
            outcome
                .cut
                .iter()
                .any(|c| c.name == "big" && c.reason == CutReason::DoesNotFit)
        );
    }

    #[test]
    fn mandatory_may_exceed_budget() {
        let mut registry = Registry::new();
        registry.insert(info(pv("m", "1.0.0"), vec![], 10));
        let mut input = input(registry, vec![], vec![dep("m", "*")]);
        input.config.budget = Some(5);
        let outcome = plan(&input);
        assert!(outcome.selected.contains_key(&pv("m", "1.0.0")));
    }

    #[test]
    fn unresolved_dependency_is_reported() {
        let mut registry = Registry::new();
        registry.insert(info(pv("a", "1.0.0"), vec![dep("b", "^1")], 1));
        registry.insert(info(pv("b", "2.0.0"), vec![], 1));
        let input = input(registry, vec![], vec![dep("a", "*")]);
        let outcome = plan(&input);
        assert!(outcome.unresolved.contains("dependency b of ^1"));
    }

    #[test]
    fn unresolvable_root_is_cut() {
        let registry = Registry::new();
        let input = input(
            registry,
            vec![Root {
                dep: dep("nope", "*"),
                policy: VersionPolicy::Latest,
                score: 5,
            }],
            vec![],
        );
        let outcome = plan(&input);
        assert!(outcome.unresolved.contains("nope *"));
        assert!(
            outcome
                .cut
                .iter()
                .any(|c| c.name == "nope" && c.reason == CutReason::Unresolved)
        );
    }

    #[test]
    fn dropped_newest_version_moves_resolution_to_the_next_match() {
        // b 2.0.0 is the newest match for ^1? No: use ^1 with 1.9.0 and 1.5.0.
        let mut registry = Registry::new();
        registry.insert(info(pv("a", "1.0.0"), vec![dep("b", "^1")], 1));
        registry.insert(info(pv("b", "1.5.0"), vec![], 1));
        registry.insert(info(pv("b", "1.9.0"), vec![], 1));
        let mut input = input(registry, vec![], vec![dep("a", "*")]);
        input.drop = vec![pv("b", "1.9.0")];
        let outcome = plan(&input);
        assert!(outcome.selected.contains_key(&pv("a", "1.0.0")));
        assert!(outcome.selected.contains_key(&pv("b", "1.5.0")));
        assert!(!outcome.selected.contains_key(&pv("b", "1.9.0")));
        assert_closure_complete(&input, &outcome);
    }

    #[test]
    fn dependent_is_unselected_when_every_candidate_is_dropped() {
        let mut registry = Registry::new();
        registry.insert(info(pv("a", "1.0.0"), vec![dep("b", "^1")], 1));
        registry.insert(info(pv("b", "1.5.0"), vec![], 1));
        let mut input = input(registry, vec![], vec![dep("a", "*")]);
        input.drop = vec![pv("b", "1.5.0")];
        let outcome = plan(&input);
        // a cannot be selected: its only dependency candidate is dropped.
        assert!(!outcome.selected.contains_key(&pv("a", "1.0.0")));
        assert!(outcome.unresolved.contains("dependency b of ^1"));
        assert_closure_complete(&input, &outcome);
    }

    #[test]
    fn dropping_a_deep_dependency_unseats_its_dependents() {
        let mut registry = Registry::new();
        registry.insert(info(pv("a", "1.0.0"), vec![dep("b", "^1")], 1));
        registry.insert(info(pv("b", "1.0.0"), vec![dep("c", "^1")], 1));
        registry.insert(info(pv("c", "1.0.0"), vec![], 1));
        let mut input = input(
            registry,
            vec![Root {
                dep: dep("a", "*"),
                policy: VersionPolicy::Latest,
                score: 10,
            }],
            vec![],
        );
        input.drop = vec![pv("c", "1.0.0")];
        let outcome = plan(&input);
        assert!(outcome.selected.is_empty());
        assert!(
            outcome
                .cut
                .iter()
                .any(|c| c.name == "a" && c.reason == CutReason::Unresolved)
        );
        assert_closure_complete(&input, &outcome);
    }

    #[test]
    fn budget_never_adds_a_root_with_an_incomplete_closure() {
        let mut registry = Registry::new();
        registry.insert(info(pv("ok", "1.0.0"), vec![], 5));
        registry.insert(info(pv("broken", "1.0.0"), vec![dep("gone", "^1")], 5));
        let input = PlanInput {
            registry,
            roots: vec![
                Root {
                    dep: dep("broken", "*"),
                    policy: VersionPolicy::Latest,
                    score: 100,
                },
                Root {
                    dep: dep("ok", "*"),
                    policy: VersionPolicy::Latest,
                    score: 1,
                },
            ],
            mandatory: vec![],
            previous: vec![],
            drop: vec![],
            config: PlanConfig {
                stick: DEFAULT_STICK,
                budget: Some(100),
            },
            new_snapshot: false,
        };
        let outcome = plan(&input);
        assert!(outcome.selected.contains_key(&pv("ok", "1.0.0")));
        assert!(!outcome.selected.contains_key(&pv("broken", "1.0.0")));
        assert!(
            outcome
                .cut
                .iter()
                .any(|c| c.name == "broken" && c.reason == CutReason::Unresolved)
        );
        assert_closure_complete(&input, &outcome);
    }

    #[test]
    fn mandatory_entry_with_an_unresolvable_dependency_is_reported() {
        let mut registry = Registry::new();
        registry.insert(info(pv("a", "1.0.0"), vec![dep("missing", "^3")], 1));
        let input = input(registry, vec![], vec![dep("a", "*")]);
        let outcome = plan(&input);
        assert!(!outcome.selected.contains_key(&pv("a", "1.0.0")));
        assert!(outcome.unresolved.contains("dependency missing of ^3"));
        assert_closure_complete(&input, &outcome);
    }

    #[test]
    fn a_dependent_of_an_incomplete_version_settles() {
        // b 1.1.0 needs a crate that is missing, b 1.0.0 does not. a falls
        // back to b 1.0.0; c has no complete b and goes. This looped for
        // ever when b 1.1.0 was added back on every pass.
        let mut registry = Registry::new();
        registry.insert(info(pv("a", "1.0.0"), vec![dep("b", "^1")], 1));
        registry.insert(info(pv("b", "1.0.0"), vec![], 1));
        registry.insert(info(pv("b", "1.1.0"), vec![dep("missing", "^1")], 1));
        registry.insert(info(pv("c", "1.0.0"), vec![dep("b", "^1.1")], 1));
        let input = input(
            registry,
            vec![],
            vec![dep("a", "*"), dep("b", "^1.1"), dep("c", "*")],
        );
        let outcome = plan(&input);
        let selected: Vec<_> = outcome.selected.keys().cloned().collect();
        assert_eq!(selected, [pv("a", "1.0.0"), pv("b", "1.0.0")]);
        assert!(outcome.unresolved.contains("dependency missing of ^1"));
        assert!(outcome.unresolved.contains("dependency b of ^1.1"));
        assert_closure_complete(&input, &outcome);
    }

    #[test]
    fn the_defaults_of_decision_42() {
        // rand: three lines, 0.9 with two versions; downloads mostly on
        // the older 0.8.5 that lockfiles hold.
        let mut registry = Registry::new();
        for (version, downloads) in [
            ("0.7.3", 50),
            ("0.8.4", 100),
            ("0.8.5", 600),
            ("0.9.0", 100),
            ("0.9.1", 150),
        ] {
            registry.insert(info(pv("rand", version), vec![], 1));
            registry.set_recent_downloads(pv("rand", version), downloads);
        }
        let any = dep("rand", "*");
        // Named: the newest of the two newest lines.
        let named = registry.policy_seeds(&any, Root::new(any.clone(), 1).policy, &[]);
        assert_eq!(named, [pv("rand", "0.9.1"), pv("rand", "0.8.5")]);
        // Popular: newest first until 80 % of 1,000 downloads, so 0.9.1,
        // 0.9.0 and 0.8.5 (850).
        let popular = registry.policy_seeds(&any, Root::popular(any.clone(), 1).policy, &[]);
        assert_eq!(
            popular,
            [
                pv("rand", "0.9.1"),
                pv("rand", "0.9.0"),
                pv("rand", "0.8.5")
            ]
        );
        assert_eq!(DEFAULT_TOP, 5_000);
    }

    #[test]
    fn an_unresolvable_optional_dependency_does_not_cut_its_root() {
        // `a` has an optional dependency whose only versions are yanked,
        // as `core2` is today, and a required one that resolves.
        let mut registry = Registry::new();
        registry.insert(info(
            pv("a", "1.0.0"),
            vec![dep("gone", "^1").optional(), dep("b", "^1")],
            1,
        ));
        registry.insert(yanked(pv("gone", "1.0.0"), 1));
        registry.insert(info(pv("b", "1.0.0"), vec![], 1));
        let input = PlanInput {
            registry,
            roots: vec![Root::new(dep("a", "*"), 10)],
            mandatory: vec![],
            previous: vec![],
            drop: vec![],
            config: PlanConfig {
                stick: DEFAULT_STICK,
                budget: Some(100),
            },
            new_snapshot: false,
        };
        let outcome = plan(&input);
        let selected: Vec<_> = outcome.selected.keys().cloned().collect();
        assert_eq!(selected, [pv("a", "1.0.0"), pv("b", "1.0.0")]);
        assert!(outcome.cut.is_empty(), "{:?}", outcome.cut);
        assert!(
            outcome
                .unresolved
                .contains("optional dependency gone of ^1, left out"),
            "{:?}",
            outcome.unresolved
        );
        // Nor does one that resolves to a version whose own required
        // dependency does not: it is left out, with what only it needs.
        let mut registry = Registry::new();
        registry.insert(info(pv("a", "1.0.0"), vec![dep("opt", "^1").optional()], 1));
        registry.insert(info(
            pv("opt", "1.0.0"),
            vec![dep("leaf", "^1"), dep("gone", "^1")],
            1,
        ));
        registry.insert(info(pv("leaf", "1.0.0"), vec![], 1));
        registry.insert(yanked(pv("gone", "1.0.0"), 1));
        let outcome = plan(&PlanInput {
            registry,
            roots: vec![Root::new(dep("a", "*"), 10)],
            mandatory: vec![],
            previous: vec![],
            drop: vec![],
            config: PlanConfig {
                stick: DEFAULT_STICK,
                budget: Some(100),
            },
            new_snapshot: false,
        });
        let selected: Vec<_> = outcome.selected.keys().cloned().collect();
        assert_eq!(selected, [pv("a", "1.0.0")], "neither opt nor leaf");
        assert!(outcome.cut.is_empty(), "{:?}", outcome.cut);
        assert!(
            outcome
                .unresolved
                .contains("optional dependency opt of ^1, left out"),
            "{:?}",
            outcome.unresolved
        );
        // A required one that does not resolve still cuts the root.
        let mut registry = Registry::new();
        registry.insert(info(pv("a", "1.0.0"), vec![dep("gone", "^1")], 1));
        registry.insert(yanked(pv("gone", "1.0.0"), 1));
        let outcome = plan(&PlanInput { registry, ..input });
        assert!(outcome.selected.is_empty());
        assert_eq!(outcome.cut.len(), 1);
    }

    #[test]
    fn lockfile_pin_of_a_yanked_version_is_accepted() {
        let mut registry = Registry::new();
        registry.insert(yanked(pv("y", "1.0.0"), 1));
        registry.insert(info(pv("y", "1.5.0"), vec![], 1));
        // An exact pin (=1.0.0) accepts the yanked version, as Cargo does.
        let input = input(registry, vec![], vec![dep("y", "=1.0.0")]);
        let outcome = plan(&input);
        assert!(outcome.selected.contains_key(&pv("y", "1.0.0")));
        assert!(outcome.unresolved.is_empty());
    }

    #[test]
    fn yanked_versions_stay_out_of_normal_resolution() {
        let mut registry = Registry::new();
        registry.insert(yanked(pv("y", "1.0.0"), 1));
        registry.insert(info(pv("y", "1.5.0"), vec![], 1));
        // A range requirement skips the yanked 1.0.0.
        let input = input(registry, vec![], vec![dep("y", "^1")]);
        let outcome = plan(&input);
        assert!(outcome.selected.contains_key(&pv("y", "1.5.0")));
        assert!(!outcome.selected.contains_key(&pv("y", "1.0.0")));
    }

    #[test]
    fn a_pin_of_an_absent_version_is_unresolved() {
        let mut registry = Registry::new();
        registry.insert(info(pv("y", "1.5.0"), vec![], 1));
        let input = input(registry, vec![], vec![dep("y", "=1.0.0")]);
        let outcome = plan(&input);
        assert!(outcome.selected.is_empty());
        assert!(outcome.unresolved.contains("y =1.0.0"));
    }

    #[test]
    fn drop_wins_over_a_mandatory_entry_and_is_reported() {
        let mut registry = Registry::new();
        registry.insert(info(pv("m", "1.0.0"), vec![], 1));
        let mut input = input(registry, vec![], vec![dep("m", "=1.0.0")]);
        input.drop = vec![pv("m", "1.0.0")];
        let outcome = plan(&input);
        // drop wins (DESIGN §6.3), and the conflict is visible.
        assert!(!outcome.selected.contains_key(&pv("m", "1.0.0")));
        assert_eq!(outcome.conflicts, BTreeSet::from(["m 1.0.0".to_string()]));
    }

    #[test]
    fn dropped_dependency_of_a_pin_is_reported_as_unresolved() {
        let mut registry = Registry::new();
        registry.insert(info(pv("a", "1.0.0"), vec![dep("b", "^1")], 1));
        registry.insert(info(pv("b", "1.0.0"), vec![], 1));
        let mut input = input(registry, vec![], vec![dep("a", "=1.0.0")]);
        input.drop = vec![pv("b", "1.0.0")];
        let outcome = plan(&input);
        assert!(!outcome.selected.contains_key(&pv("a", "1.0.0")));
        assert!(outcome.unresolved.contains("dependency b of ^1"));
        assert!(outcome.conflicts.is_empty());
    }

    /// The closure of one seed version, the straightforward way, to check
    /// [`Graph::closure`] against: the seed plus everything reachable
    /// through resolved dependencies.
    ///
    /// Returns `None` when a required dependency of a version the seed needs
    /// is unresolvable (no matching version, or only dropped ones), because
    /// such a closure would break the dependency rule of DESIGN §7.1. An
    /// optional dependency is followed only when its own closure is complete;
    /// otherwise it is left out with everything only it brought in (E3). So
    /// the closure is settled: every version reachable through all resolved
    /// edges, less those whose required dependencies fail, transitively, and
    /// what the seed still reaches through the rest.
    fn closure_set<E: Ecosystem>(
        input: &PlanInput<E>,
        seed: &PkgVer<E>,
    ) -> Option<BTreeSet<PkgVer<E>>> {
        // 1. Every version reachable, optional edges included, with its
        //    resolved dependencies; a version without metadata has one
        //    unresolvable required edge.
        type Edges<E> = Vec<(Option<PkgVer<E>>, bool)>;
        let mut reach: BTreeMap<PkgVer<E>, Edges<E>> = BTreeMap::new();
        let mut work: Vec<PkgVer<E>> = vec![seed.clone()];
        while let Some(ver) = work.pop() {
            if reach.contains_key(&ver) {
                continue;
            }
            let edges: Edges<E> = match input.registry.get(&ver.name, &ver.version) {
                Some(info) => info
                    .deps
                    .iter()
                    .map(|dep| {
                        let next = input
                            .registry
                            .resolve_skipping(dep, &input.drop)
                            .map(|info| info.ver.clone());
                        (next, dep.optional)
                    })
                    .collect(),
                None => vec![(None, false)],
            };
            for next in edges.iter().filter_map(|(next, _)| next.as_ref()) {
                if !reach.contains_key(next) {
                    work.push(next.clone());
                }
            }
            reach.insert(ver, edges);
        }
        // 2. Remove every version a required edge fails, until it settles.
        let mut removed: BTreeSet<PkgVer<E>> = BTreeSet::new();
        loop {
            let mut changed = false;
            for (ver, edges) in &reach {
                if removed.contains(ver) {
                    continue;
                }
                let incomplete = edges.iter().any(|(next, optional)| {
                    !optional && next.as_ref().is_none_or(|next| removed.contains(next))
                });
                if incomplete {
                    removed.insert(ver.clone());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        if removed.contains(seed) {
            return None;
        }
        // 3. What the seed reaches through what is left.
        let mut set: BTreeSet<PkgVer<E>> = BTreeSet::new();
        let mut work: Vec<PkgVer<E>> = vec![seed.clone()];
        while let Some(ver) = work.pop() {
            if !set.insert(ver.clone()) {
                continue;
            }
            for next in reach[&ver].iter().filter_map(|(next, _)| next.as_ref()) {
                if !removed.contains(next) && !set.contains(next) {
                    work.push(next.clone());
                }
            }
        }
        Some(set)
    }

    /// The straightforward greedy loop, used to check the fast one (P7):
    /// every round recomputes every root's marginal closure.
    fn apply_budget_naive(
        input: &PlanInput,
        selected: &mut BTreeSet<PkgVer>,
        budget: u64,
    ) -> BTreeSet<PkgVer> {
        loop {
            let total: u64 = selected.iter().map(|v| size_of(input, v)).sum();
            let mut best: Option<(BTreeSet<PkgVer>, u64, u64)> = None;
            for root in ranked_roots(input) {
                let Some(seed) = input.registry.resolve_dep_skipping(&root.dep, &input.drop) else {
                    continue;
                };
                let Some(closure) = closure_set(input, &seed) else {
                    continue;
                };
                if selected.contains(&seed) {
                    continue;
                }
                let marginal: BTreeSet<PkgVer> = closure.difference(selected).cloned().collect();
                let cost: u64 = marginal.iter().map(|v| size_of(input, v)).sum();
                if total.saturating_add(cost) > budget {
                    continue;
                }
                let better = match &best {
                    None => true,
                    Some((_, best_cost, best_score)) => {
                        compare_ratio(root.score, cost, *best_score, *best_cost)
                            == Ordering::Greater
                    }
                };
                if better {
                    best = Some((marginal, cost, root.score));
                }
            }
            match best {
                Some((marginal, _, _)) => {
                    for ver in marginal {
                        selected.insert(ver);
                    }
                }
                None => return selected.clone(),
            }
        }
    }

    /// A tiny deterministic PRNG (xorshift64*), so the random test is
    /// reproducible.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    fn random_input(seed: u64) -> PlanInput {
        let mut rng = Rng(seed);
        let mut registry = Registry::new();
        let packages = 12;
        // Each package has a few versions; dependencies point at lower
        // package numbers, so every closure terminates.
        for p in 0..packages {
            for v in 0..3 {
                let mut deps = Vec::new();
                for _ in 0..rng.below(3) {
                    if p == 0 {
                        break;
                    }
                    let target = rng.below(p);
                    deps.push(dep(&format!("p{target}"), "*"));
                }
                registry.insert(PkgVersionInfo {
                    ver: pv(&format!("p{p}"), &format!("1.{v}.0")),
                    deps,
                    yanked: rng.below(10) == 0,
                    size: rng.below(20) + 1,
                });
            }
        }
        let mut roots = Vec::new();
        for p in 0..packages {
            if rng.below(3) != 0 {
                continue;
            }
            roots.push(Root {
                dep: dep(&format!("p{p}"), "*"),
                policy: VersionPolicy::Latest,
                score: rng.below(1000) + 1,
            });
        }
        PlanInput {
            registry,
            roots,
            mandatory: vec![],
            previous: vec![],
            drop: vec![],
            config: PlanConfig {
                stick: DEFAULT_STICK,
                budget: Some(rng.below(150) + 10),
            },
            new_snapshot: false,
        }
    }

    #[test]
    fn the_numbered_graph_gives_the_straightforward_closures() {
        // Cycles, optional dependencies, dependencies on missing packages,
        // yanked and dropped versions: every version's closure from the
        // graph (E10) is the one `closure_set` computes on its own.
        for seed in 1..300u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut registry = Registry::new();
            let mut drop = Vec::new();
            for p in 0..10 {
                for v in 0..3 {
                    let mut deps = Vec::new();
                    for _ in 0..rng.below(4) {
                        // p10 does not exist.
                        let target = dep(
                            &format!("p{}", rng.below(11)),
                            &format!("^1.{}", rng.below(3)),
                        );
                        deps.push(if rng.below(3) == 0 {
                            target.optional()
                        } else {
                            target
                        });
                    }
                    let ver = pv(&format!("p{p}"), &format!("1.{v}.0"));
                    if rng.below(12) == 0 {
                        drop.push(ver.clone());
                    }
                    registry.insert(PkgVersionInfo {
                        ver,
                        deps,
                        yanked: rng.below(8) == 0,
                        size: 1,
                    });
                }
            }
            let input = PlanInput {
                registry,
                roots: vec![],
                mandatory: vec![],
                previous: vec![],
                drop,
                config: PlanConfig::default(),
                new_snapshot: false,
            };
            let mut graph = Graph::new(&input);
            for p in 0..10 {
                for v in 0..3 {
                    let ver = pv(&format!("p{p}"), &format!("1.{v}.0"));
                    assert_eq!(
                        graph.closure_of(&ver),
                        closure_set(&input, &ver),
                        "seed {seed}, {} {}",
                        ver.name,
                        ver.version_text()
                    );
                }
            }
        }
    }

    #[test]
    fn lazy_budget_matches_the_naive_loop() {
        for seed in 1..200u64 {
            let input = random_input(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let outcome = plan(&input);
            let mut naive = BTreeSet::new();
            settle_closure(
                &input,
                &mut Graph::new(&input),
                &mut naive,
                &mut BTreeSet::new(),
            );
            let naive = apply_budget_naive(&input, &mut naive, input.config.budget.unwrap());
            let lazy: BTreeSet<PkgVer> = outcome.selected.keys().cloned().collect();
            assert_eq!(lazy, naive, "seed {seed} diverged");
            assert_closure_complete(&input, &outcome);
        }
    }

    #[test]
    fn budget_scales_to_five_thousand_roots() {
        // 5,000 roots over 5,000 packages; each package depends on two
        // much smaller ones, so closures stay small and shared.
        let mut registry = Registry::new();
        let packages = 5_000u64;
        for p in 0..packages {
            let mut deps = Vec::new();
            if p >= 2 {
                deps.push(dep(&format!("p{}", p / 2), "*"));
                deps.push(dep(&format!("p{}", p / 3), "*"));
            }
            registry.insert(PkgVersionInfo {
                ver: pv(&format!("p{p}"), "1.0.0"),
                deps,
                yanked: false,
                size: 10,
            });
        }
        let roots = (0..packages)
            .map(|p| Root {
                dep: dep(&format!("p{p}"), "*"),
                policy: VersionPolicy::Latest,
                score: 1_000_000 - p,
            })
            .collect();
        let input = PlanInput {
            registry,
            roots,
            mandatory: vec![],
            previous: vec![],
            drop: vec![],
            config: PlanConfig {
                stick: DEFAULT_STICK,
                budget: Some(50_000),
            },
            new_snapshot: false,
        };
        let started = std::time::Instant::now();
        let outcome = plan(&input);
        let elapsed = started.elapsed();
        assert!(!outcome.selected.is_empty());
        // The naive loop recomputed every closure in every round and took
        // minutes on this input; the lazy loop stays in the seconds even in
        // a debug build.
        assert!(
            elapsed < std::time::Duration::from_secs(30),
            "planning took {elapsed:?}"
        );
        assert_closure_complete(&input, &outcome);
    }

    #[test]
    fn planning_is_deterministic() {
        // Protocol §1: the same input gives the same outcome, and the order
        // of the roots does not matter.
        fn make(roots: Vec<Root>) -> PlanInput {
            let mut registry = Registry::new();
            registry.insert(info(
                pv("a", "1.0.0"),
                vec![dep("b", "^1"), dep("c", "*")],
                10,
            ));
            registry.insert(info(pv("b", "1.0.0"), vec![], 5));
            registry.insert(info(pv("b", "1.5.0"), vec![], 5));
            registry.insert(info(pv("c", "2.0.0"), vec![dep("d", "^0.3")], 7));
            registry.insert(info(pv("d", "0.3.1"), vec![], 3));
            registry.insert(info(pv("e", "1.0.0"), vec![], 4));
            PlanInput {
                registry,
                roots,
                mandatory: vec![dep("d", "^0.3")],
                previous: vec![PrevVer {
                    ver: pv("e", "1.0.0"),
                    age: 3,
                }],
                drop: vec![],
                config: PlanConfig {
                    stick: DEFAULT_STICK,
                    budget: Some(30),
                },
                new_snapshot: false,
            }
        }
        let roots = vec![
            Root {
                dep: dep("a", "*"),
                policy: VersionPolicy::Latest,
                score: 100,
            },
            Root {
                dep: dep("e", "*"),
                policy: VersionPolicy::Latest,
                score: 90,
            },
            Root {
                dep: dep("c", "*"),
                policy: VersionPolicy::Latest,
                score: 80,
            },
            Root {
                dep: dep("b", "^1"),
                policy: VersionPolicy::Latest,
                score: 70,
            },
        ];
        let first = plan(&make(roots.clone()));
        // The same input twice: identical outcomes.
        assert_eq!(first, plan(&make(roots.clone())));
        // The same roots in a different order: the same outcome.
        let mut reversed = roots;
        reversed.reverse();
        assert_eq!(first, plan(&make(reversed)));
        // The outcome itself is ordered, so it compares and serialises
        // deterministically.
        let selected: Vec<&PkgVer> = first.selected.keys().collect();
        let mut sorted = selected.clone();
        sorted.sort();
        assert_eq!(selected, sorted);
    }

    #[test]
    fn latest_policy_keeps_one_version() {
        let mut registry = Registry::new();
        for version in ["1.0.0", "1.5.0", "2.0.0", "2.1.0"] {
            registry.insert(info(pv("x", version), vec![], 1));
        }
        let seeds = registry.policy_seeds(&dep("x", "*"), VersionPolicy::Latest, &[]);
        assert_eq!(seeds, vec![pv("x", "2.1.0")]);
    }

    #[test]
    fn latest_per_major_keeps_the_newest_of_each_series() {
        let mut registry = Registry::new();
        for version in ["0.9.0", "1.0.0", "1.5.0", "2.0.0", "2.1.0", "3.0.0"] {
            registry.insert(info(pv("x", version), vec![], 1));
        }
        let seeds = registry.policy_seeds(
            &dep("x", "*"),
            VersionPolicy::LatestPerMajor { max: None },
            &[],
        );
        assert_eq!(
            seeds,
            vec![
                pv("x", "3.0.0"),
                pv("x", "2.1.0"),
                pv("x", "1.5.0"),
                pv("x", "0.9.0")
            ]
        );
    }

    #[test]
    fn a_line_is_cargos_compatibility_line() {
        let line = |text: &str| Cargo::line(&Cargo::parse_version(text).unwrap());
        assert_eq!(line("1.2.3"), line("1.9.0"));
        assert_ne!(line("1.2.3"), line("2.0.0"));
        assert_eq!(line("0.8.1"), line("0.8.5"));
        assert_ne!(line("0.8.5"), line("0.9.0"), "rand 0.8 and 0.9");
        assert_ne!(line("0.0.1"), line("0.0.2"));
        assert_ne!(line("0.1.0"), line("1.0.0"));
        assert_eq!(line("2.0.0-alpha.1"), line("2.0.0"));
    }

    #[test]
    fn latest_per_major_keeps_0x_lines_apart_and_max_bounds_them() {
        let mut registry = Registry::new();
        for version in ["0.7.3", "0.8.0", "0.8.5", "0.9.0", "0.9.2", "0.0.4"] {
            registry.insert(info(pv("rand", version), vec![], 1));
        }
        let all = registry.policy_seeds(
            &dep("rand", "*"),
            VersionPolicy::LatestPerMajor { max: None },
            &[],
        );
        assert_eq!(
            all,
            vec![
                pv("rand", "0.9.2"),
                pv("rand", "0.8.5"),
                pv("rand", "0.7.3"),
                pv("rand", "0.0.4")
            ]
        );
        let two = registry.policy_seeds(
            &dep("rand", "*"),
            VersionPolicy::LatestPerMajor { max: Some(2) },
            &[],
        );
        assert_eq!(two, vec![pv("rand", "0.9.2"), pv("rand", "0.8.5")]);
        // As with cover-recent, a bound of 0 still keeps one line.
        let one = registry.policy_seeds(
            &dep("rand", "*"),
            VersionPolicy::LatestPerMajor { max: Some(0) },
            &[],
        );
        assert_eq!(one, vec![pv("rand", "0.9.2")]);
    }

    #[test]
    fn max_bounds_cover_recent() {
        let mut registry = Registry::new();
        for (version, downloads) in [("1.0.0", 30u64), ("1.1.0", 30), ("1.2.0", 40)] {
            let ver = pv("x", version);
            registry.insert(info(ver.clone(), vec![], 1));
            registry.set_recent_downloads(ver, downloads);
        }
        let policy = |max| VersionPolicy::CoverRecent {
            numerator: 99,
            denominator: 100,
            max,
        };
        let all = registry.policy_seeds(&dep("x", "*"), policy(None), &[]);
        assert_eq!(all.len(), 3);
        let two = registry.policy_seeds(&dep("x", "*"), policy(Some(2)), &[]);
        assert_eq!(two, vec![pv("x", "1.2.0"), pv("x", "1.1.0")]);
        // A bound of 0 still keeps one: a root always has a version.
        let one = registry.policy_seeds(&dep("x", "*"), policy(Some(0)), &[]);
        assert_eq!(one, vec![pv("x", "1.2.0")]);
    }

    #[test]
    fn latest_n_keeps_the_newest_n() {
        let mut registry = Registry::new();
        for version in ["1.0.0", "1.1.0", "2.0.0", "3.0.0"] {
            registry.insert(info(pv("x", version), vec![], 1));
        }
        let seeds = registry.policy_seeds(&dep("x", "*"), VersionPolicy::LatestN(2), &[]);
        assert_eq!(seeds, vec![pv("x", "3.0.0"), pv("x", "2.0.0")]);
    }

    #[test]
    fn cover_recent_takes_the_fewest_versions_for_the_share() {
        let mut registry = Registry::new();
        for (version, downloads) in [("1.0.0", 10u64), ("1.1.0", 30), ("2.0.0", 60)] {
            let ver = pv("x", version);
            registry.insert(info(ver.clone(), vec![], 1));
            registry.set_recent_downloads(ver, downloads);
        }
        // The newest 60 of 100 already cover half.
        let seeds = registry.policy_seeds(
            &dep("x", "*"),
            VersionPolicy::CoverRecent {
                numerator: 1,
                denominator: 2,
                max: None,
            },
            &[],
        );
        assert_eq!(seeds, vec![pv("x", "2.0.0")]);
        // 90 % needs two (60 + 30).
        let seeds = registry.policy_seeds(
            &dep("x", "*"),
            VersionPolicy::CoverRecent {
                numerator: 9,
                denominator: 10,
                max: None,
            },
            &[],
        );
        assert_eq!(seeds, vec![pv("x", "2.0.0"), pv("x", "1.1.0")]);
        // Without download data it behaves like `latest`.
        let bare = {
            let mut registry = Registry::new();
            registry.insert(info(pv("x", "1.0.0"), vec![], 1));
            registry.insert(info(pv("x", "2.0.0"), vec![], 1));
            registry
        };
        let seeds = bare.policy_seeds(
            &dep("x", "*"),
            VersionPolicy::CoverRecent {
                numerator: 9,
                denominator: 10,
                max: None,
            },
            &[],
        );
        assert_eq!(seeds, vec![pv("x", "2.0.0")]);
    }

    #[test]
    fn a_policy_respects_drop_and_yanking() {
        let mut registry = Registry::new();
        registry.insert(info(pv("x", "1.0.0"), vec![], 1));
        registry.insert(yanked(pv("x", "1.5.0"), 1));
        registry.insert(info(pv("x", "2.0.0"), vec![], 1));
        let seeds = registry.policy_seeds(
            &dep("x", "*"),
            VersionPolicy::LatestN(3),
            &[pv("x", "2.0.0")],
        );
        assert_eq!(seeds, vec![pv("x", "1.0.0")]);
    }

    #[test]
    fn the_planner_keeps_every_version_a_policy_selects() {
        let mut registry = Registry::new();
        registry.insert(info(pv("x", "1.0.0"), vec![], 5));
        registry.insert(info(pv("x", "2.0.0"), vec![], 5));
        registry.insert(info(pv("x", "2.1.0"), vec![], 5));
        let input = PlanInput {
            registry,
            roots: vec![Root {
                dep: dep("x", "*"),
                score: 10,
                policy: VersionPolicy::LatestPerMajor { max: None },
            }],
            mandatory: vec![],
            previous: vec![],
            drop: vec![],
            config: PlanConfig::default(),
            new_snapshot: false,
        };
        let outcome = plan(&input);
        assert!(outcome.selected.contains_key(&pv("x", "2.1.0")));
        assert!(outcome.selected.contains_key(&pv("x", "1.0.0")));
        assert_closure_complete(&input, &outcome);
    }

    #[test]
    fn a_policy_that_selects_nothing_is_cut_as_unresolved() {
        let mut registry = Registry::new();
        registry.insert(info(pv("x", "1.0.0"), vec![], 1));
        let input = PlanInput {
            registry,
            roots: vec![Root {
                dep: dep("x", "*"),
                score: 10,
                policy: VersionPolicy::LatestPerMajor { max: None },
            }],
            mandatory: vec![],
            previous: vec![],
            drop: vec![pv("x", "1.0.0")],
            config: PlanConfig::default(),
            new_snapshot: false,
        };
        let outcome = plan(&input);
        assert!(outcome.selected.is_empty());
        assert!(
            outcome
                .cut
                .iter()
                .any(|c| c.name == "x" && c.reason == CutReason::Unresolved)
        );
    }
}
