//! Deterministic selection strategy (DESIGN §6).
//!
//! The planner is a pure function of its inputs: the registry of upstream
//! metadata, the roots ranked by popularity, the mandatory entries (pins,
//! lockfile entries, this run's requests), the previous snapshot, the
//! configured drops and the reference time. The only time input is the
//! declared reference time.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

/// A package name.
pub type Name = String;

/// A version string.
pub type Version = String;

/// Default stick window: 26 weeks.
pub const DEFAULT_STICK_SECS: u64 = 26 * 7 * 24 * 60 * 60;

// ---------------------------------------------------------------------------
// version ordering
// ---------------------------------------------------------------------------

fn cmp_ident(a: &str, b: &str) -> Ordering {
    match (a.parse::<u64>(), b.parse::<u64>()) {
        (Ok(x), Ok(y)) => x.cmp(&y),
        _ => a.cmp(b),
    }
}

fn cmp_version(a: &str, b: &str) -> Ordering {
    let pa: Vec<&str> = a.split('.').collect();
    let pb: Vec<&str> = b.split('.').collect();
    for i in 0..pa.len().max(pb.len()) {
        let x = pa.get(i).copied().unwrap_or("0");
        let y = pb.get(i).copied().unwrap_or("0");
        let ord = cmp_ident(x, y);
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

fn numeric_parts(version: &Version) -> Vec<u64> {
    version.split('.').map(|p| p.parse().unwrap_or(0)).collect()
}

fn join_version(parts: &[u64]) -> Version {
    parts
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

/// Exclusive upper bound for `^` requirements.
fn caret_upper(v: &Version) -> Version {
    let parts = numeric_parts(v);
    if parts.first().is_some_and(|m| *m > 0) {
        join_version(&[parts[0] + 1, 0, 0])
    } else if parts.len() > 1 && parts[1] > 0 {
        join_version(&[0, parts[1] + 1, 0])
    } else if parts.len() > 2 && parts[2] > 0 {
        join_version(&[0, 0, parts[2] + 1])
    } else {
        join_version(&[0, 0, 1])
    }
}

/// Exclusive upper bound for `~` requirements.
fn tilde_upper(v: &Version) -> Version {
    let parts = numeric_parts(v);
    if parts.len() < 2 {
        join_version(&[parts[0] + 1, 0, 0])
    } else {
        join_version(&[parts[0], parts[1] + 1, 0])
    }
}

// ---------------------------------------------------------------------------
// requirements
// ---------------------------------------------------------------------------

/// A version requirement, as written in dependency metadata.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Req {
    /// Any version (`*`, empty, `latest`).
    Any,
    /// An exact version (`=1.2.3`).
    Exact(Version),
    /// Caret requirement (`^1.2.3`).
    Caret(Version),
    /// Tilde requirement (`~1.2.3`).
    Tilde(Version),
    /// Lower bound only (`>=1.2`).
    Gte(Version),
    /// A wildcard range (`1.*`).
    Wildcard,
}

impl Req {
    /// Parse a requirement string.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let text = text.trim();
        if text.is_empty() || text == "*" || text == "latest" {
            return Self::Any;
        }
        if let Some(rest) = text.strip_prefix('^') {
            return Self::Caret(rest.to_string());
        }
        if let Some(rest) = text.strip_prefix('~') {
            return Self::Tilde(rest.to_string());
        }
        if let Some(rest) = text.strip_prefix(">=") {
            return Self::Gte(rest.to_string());
        }
        if let Some(rest) = text.strip_prefix('=') {
            return Self::Exact(rest.to_string());
        }
        if text.contains('*') {
            return Self::Wildcard;
        }
        Self::Exact(text.to_string())
    }

    /// Whether `version` satisfies the requirement.
    #[must_use]
    pub fn matches(&self, version: &str) -> bool {
        match self {
            Self::Any | Self::Wildcard => true,
            Self::Exact(v) => cmp_version(version, v) == Ordering::Equal,
            Self::Gte(v) => cmp_version(version, v) != Ordering::Less,
            Self::Caret(v) => {
                cmp_version(version, v) != Ordering::Less
                    && cmp_version(version, &caret_upper(v)) == Ordering::Less
            }
            Self::Tilde(v) => {
                cmp_version(version, v) != Ordering::Less
                    && cmp_version(version, &tilde_upper(v)) == Ordering::Less
            }
        }
    }

    /// A human readable form, for reports.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Any | Self::Wildcard => "*".to_string(),
            Self::Exact(v) => v.clone(),
            Self::Caret(v) => format!("^{v}"),
            Self::Tilde(v) => format!("~{v}"),
            Self::Gte(v) => format!(">={v}"),
        }
    }
}

// ---------------------------------------------------------------------------
// package versions and dependencies
// ---------------------------------------------------------------------------

/// A concrete package version.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PkgVer {
    pub name: Name,
    pub version: Version,
}

impl PkgVer {
    /// Create a package version.
    #[must_use]
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
        }
    }
}

impl PartialOrd for PkgVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PkgVer {
    fn cmp(&self, other: &Self) -> Ordering {
        self.name
            .cmp(&other.name)
            .then_with(|| cmp_version(&self.version, &other.version))
    }
}

/// A dependency between package versions.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Dep {
    pub name: Name,
    pub req: Req,
}

impl Dep {
    /// Create a dependency.
    #[must_use]
    pub fn new(name: impl Into<String>, req: impl Into<String>) -> Self {
        let req = req.into();
        Self {
            name: name.into(),
            req: Req::parse(&req),
        }
    }
}

// ---------------------------------------------------------------------------
// registry of upstream metadata
// ---------------------------------------------------------------------------

/// One version of a package in the upstream metadata.
#[derive(Clone, Debug)]
pub struct PkgVersionInfo {
    pub ver: PkgVer,
    pub deps: Vec<Dep>,
    pub yanked: bool,
    pub size: u64,
}

/// The registry of upstream metadata, keyed by package name.
#[derive(Debug, Default)]
pub struct Registry {
    map: BTreeMap<Name, Vec<PkgVersionInfo>>,
}

impl Registry {
    /// Create an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a version to the registry.
    pub fn insert(&mut self, info: PkgVersionInfo) {
        self.map
            .entry(info.ver.name.clone())
            .or_default()
            .push(info);
    }

    /// Look up one exact version.
    #[must_use]
    pub fn get(&self, name: &str, version: &str) -> Option<&PkgVersionInfo> {
        let versions = self.map.get(name)?;
        versions.iter().find(|i| i.ver.version == version)
    }

    /// Resolve a dependency to the newest non-yanked matching version.
    #[must_use]
    pub fn resolve(&self, dep: &Dep) -> Option<&PkgVersionInfo> {
        let versions = self.map.get(&dep.name)?;
        versions
            .iter()
            .filter(|i| !i.yanked && dep.req.matches(&i.ver.version))
            .max_by(|a, b| cmp_version(&a.ver.version, &b.ver.version))
    }

    /// Resolve a dependency to a version key.
    #[must_use]
    pub fn resolve_dep(&self, dep: &Dep) -> Option<PkgVer> {
        self.resolve(dep).map(|i| i.ver.clone())
    }
}

// ---------------------------------------------------------------------------
// planning
// ---------------------------------------------------------------------------

/// Configuration of one planning run.
#[derive(Clone, Debug)]
pub struct PlanConfig {
    /// Stick window in seconds (default 26 weeks).
    pub stick_secs: u64,
    /// Total snapshot size budget, if any.
    pub budget: Option<u64>,
}

impl Default for PlanConfig {
    fn default() -> Self {
        Self {
            stick_secs: DEFAULT_STICK_SECS,
            budget: None,
        }
    }
}

/// A root candidate: a package plus a popularity score.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Root {
    pub dep: Dep,
    pub score: u64,
}

/// A version of the previous snapshot, with the time it was last active.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrevVer {
    pub ver: PkgVer,
    pub since: u64,
}

/// Inputs of the planner.
#[derive(Debug)]
pub struct PlanInput {
    pub registry: Registry,
    pub roots: Vec<Root>,
    pub mandatory: Vec<Dep>,
    pub previous: Vec<PrevVer>,
    pub drop: Vec<PkgVer>,
    pub config: PlanConfig,
    pub now: u64,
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
    pub name: Name,
    pub reason: CutReason,
}

/// The result of a planning run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanOutcome {
    /// The selected package versions.
    pub selected: BTreeSet<PkgVer>,
    /// Descriptions of unresolvable mandatory entries and dependencies.
    pub unresolved: BTreeSet<String>,
    /// Roots that were cut, sorted by name.
    pub cut: Vec<Cut>,
}

/// Run the selection strategy.
#[must_use]
pub fn plan(input: &PlanInput) -> PlanOutcome {
    let mut selected: BTreeSet<PkgVer> = BTreeSet::new();
    let mut unresolved: BTreeSet<String> = BTreeSet::new();

    // 1. Mandatory entries: pins, lockfile entries, this run's requests.
    for dep in &input.mandatory {
        match input.registry.resolve(dep) {
            Some(info) => {
                if !is_dropped(&input.drop, &info.ver) {
                    selected.insert(info.ver.clone());
                }
            }
            None => {
                unresolved.insert(format!("{} {}", dep.name, dep.req.describe()));
            }
        }
    }

    // 2. Sticky selection: versions of the previous snapshot that are
    //    still inside the stick window, unless explicitly dropped.
    for prev in &input.previous {
        if is_dropped(&input.drop, &prev.ver) {
            continue;
        }
        if input.now.saturating_sub(prev.since) < input.config.stick_secs {
            selected.insert(prev.ver.clone());
        }
    }

    // Upstream deletion removes a version at once (like `drop`).
    selected.retain(|v| input.registry.get(&v.name, &v.version).is_some());

    // 3. Closure over the selected versions.
    let mut processed: BTreeSet<PkgVer> = BTreeSet::new();
    let mut work: Vec<PkgVer> = selected.iter().cloned().collect();
    while let Some(ver) = work.pop() {
        if !processed.insert(ver.clone()) {
            continue;
        }
        let Some(info) = input.registry.get(&ver.name, &ver.version) else {
            unresolved.insert(format!("{} {}", ver.name, ver.version));
            continue;
        };
        for dep in &info.deps {
            match input.registry.resolve(dep) {
                Some(next) => {
                    if !is_dropped(&input.drop, &next.ver) && selected.insert(next.ver.clone()) {
                        work.push(next.ver.clone());
                    }
                }
                None => {
                    unresolved.insert(format!("dependency {} of {}", dep.name, dep.req.describe()));
                }
            }
        }
    }

    // 4. Budget: greedy by marginal cost (score / cost), all or nothing.
    if let Some(budget) = input.config.budget {
        apply_budget(input, &mut selected, budget);
    }

    // 5. Cut roots.
    let cut = cut_roots(input, &selected, &mut unresolved);

    PlanOutcome {
        selected,
        unresolved,
        cut,
    }
}

/// Greedy budget loop: take the best score/cost root whose marginal
/// closure still fits, all or nothing.
fn apply_budget(input: &PlanInput, selected: &mut BTreeSet<PkgVer>, budget: u64) {
    loop {
        let total = total_size(input, selected);
        let mut best: Option<(&Root, BTreeSet<PkgVer>, u64)> = None;
        for root in ranked_roots(input) {
            let Some(seed) = input.registry.resolve_dep(&root.dep) else {
                continue;
            };
            if selected.contains(&seed) {
                continue;
            }
            let closure = closure_set(input, &seed);
            let marginal: BTreeSet<PkgVer> = closure.difference(selected).cloned().collect();
            let cost: u64 = marginal.iter().map(|v| size_of(input, v)).sum();
            if total.saturating_add(cost) > budget {
                continue;
            }
            match &best {
                None => best = Some((root, marginal, cost)),
                Some((best_root, _, best_cost)) => {
                    if ratio_better(root.score, cost, best_root.score, *best_cost) {
                        best = Some((root, marginal, cost));
                    }
                }
            }
        }
        match best {
            Some((_, marginal, _)) => {
                for ver in marginal {
                    selected.insert(ver);
                }
            }
            None => break,
        }
    }
}

/// Compute the cut roots, recording unresolvable roots in `unresolved`.
fn cut_roots(
    input: &PlanInput,
    selected: &BTreeSet<PkgVer>,
    unresolved: &mut BTreeSet<String>,
) -> Vec<Cut> {
    let mut cut: Vec<Cut> = Vec::new();
    for root in ranked_roots(input) {
        let Some(seed) = input.registry.resolve_dep(&root.dep) else {
            let text = format!("{} {}", root.dep.name, root.dep.req.describe());
            if !unresolved.contains(&text) {
                unresolved.insert(text);
            }
            cut.push(Cut {
                name: root.dep.name.clone(),
                reason: CutReason::Unresolved,
            });
            continue;
        };
        if selected.contains(&seed) {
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
fn ranked_roots(input: &PlanInput) -> Vec<&Root> {
    let mut roots: Vec<&Root> = input.roots.iter().collect();
    roots.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.dep.name.cmp(&b.dep.name))
    });
    roots
}

/// Whether `(score_a, cost_a)` is a better ratio than `(score_b, cost_b)`.
fn ratio_better(score_a: u64, cost_a: u64, score_b: u64, cost_b: u64) -> bool {
    if cost_a == 0 && cost_b == 0 {
        score_a > score_b
    } else if cost_a == 0 {
        true
    } else if cost_b == 0 {
        false
    } else {
        u128::from(score_a) * u128::from(cost_b) > u128::from(score_b) * u128::from(cost_a)
    }
}

fn is_dropped(drop: &[PkgVer], ver: &PkgVer) -> bool {
    drop.iter().any(|d| d == ver)
}

fn size_of(input: &PlanInput, ver: &PkgVer) -> u64 {
    input
        .registry
        .get(&ver.name, &ver.version)
        .map_or(0, |i| i.size)
}

fn total_size(input: &PlanInput, selected: &BTreeSet<PkgVer>) -> u64 {
    selected.iter().map(|v| size_of(input, v)).sum()
}

/// The closure of one seed version: the seed plus everything reachable
/// through resolved dependencies.
fn closure_set(input: &PlanInput, seed: &PkgVer) -> BTreeSet<PkgVer> {
    let mut set: BTreeSet<PkgVer> = BTreeSet::new();
    let mut work: Vec<PkgVer> = vec![seed.clone()];
    while let Some(ver) = work.pop() {
        if !set.insert(ver.clone()) {
            continue;
        }
        let Some(info) = input.registry.get(&ver.name, &ver.version) else {
            continue;
        };
        for dep in &info.deps {
            if let Some(next) = input.registry.resolve(dep)
                && !set.contains(&next.ver)
            {
                work.push(next.ver.clone());
            }
        }
    }
    set
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn pv(name: &str, version: &str) -> PkgVer {
        PkgVer::new(name, version)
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
            vec![Dep::new("b", "^1"), Dep::new("c", "=2.0.0")],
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
            now: 0,
        }
    }

    #[test]
    fn version_ordering() {
        assert_eq!(cmp_version("1.2", "1.10"), Ordering::Less);
        assert_eq!(cmp_version("1.0.0", "1.0"), Ordering::Equal);
        assert_eq!(cmp_version("2.0.0", "1.9.9"), Ordering::Greater);
        assert_eq!(cmp_version("1.0.0", "1.0.1"), Ordering::Less);
    }

    #[test]
    fn req_matching() {
        assert!(Req::parse("^1.2.3").matches("1.9.0"));
        assert!(!Req::parse("^1.2.3").matches("2.0.0"));
        assert!(Req::parse("~1.2.3").matches("1.2.9"));
        assert!(!Req::parse("~1.2.3").matches("1.3.0"));
        assert!(Req::parse(">=1.0").matches("1.0.0"));
        assert!(Req::parse(">=1.0").matches("2.0.0"));
        assert!(!Req::parse(">=2.0").matches("1.9.9"));
        assert!(Req::parse("=1.2.3").matches("1.2.3"));
        assert!(!Req::parse("=1.2.3").matches("1.2.4"));
        assert!(Req::parse("*").matches("0.1"));
        assert!(Req::parse("1.*").matches("1.5.0"));
    }

    #[test]
    fn closure_adds_resolved_dependencies() {
        let input = input(registry_with_closure(), vec![], vec![Dep::new("a", "*")]);
        let outcome = plan(&input);
        assert!(outcome.selected.contains(&pv("a", "1.0.0")));
        assert!(outcome.selected.contains(&pv("b", "1.5.0")));
        assert!(outcome.selected.contains(&pv("c", "2.0.0")));
        assert!(!outcome.selected.contains(&pv("b", "2.0.0")));
        assert!(outcome.unresolved.is_empty());
    }

    #[test]
    fn sticky_keeps_recent_versions() {
        let mut registry = Registry::new();
        registry.insert(info(pv("x", "1.0.0"), vec![], 1));
        registry.insert(info(pv("y", "1.0.0"), vec![], 1));
        let now = 1_000_000_000;
        let input = PlanInput {
            registry,
            roots: vec![],
            mandatory: vec![],
            previous: vec![
                PrevVer {
                    ver: pv("x", "1.0.0"),
                    since: now,
                },
                PrevVer {
                    ver: pv("y", "1.0.0"),
                    since: now - DEFAULT_STICK_SECS - 1,
                },
            ],
            drop: vec![],
            config: PlanConfig::default(),
            now,
        };
        let outcome = plan(&input);
        assert!(outcome.selected.contains(&pv("x", "1.0.0")));
        assert!(!outcome.selected.contains(&pv("y", "1.0.0")));
    }

    #[test]
    fn drop_overrides_sticky() {
        let mut registry = Registry::new();
        registry.insert(info(pv("x", "1.0.0"), vec![], 1));
        let now = 1_000_000;
        let input = PlanInput {
            registry,
            roots: vec![],
            mandatory: vec![],
            previous: vec![PrevVer {
                ver: pv("x", "1.0.0"),
                since: now,
            }],
            drop: vec![pv("x", "1.0.0")],
            config: PlanConfig::default(),
            now,
        };
        let outcome = plan(&input);
        assert!(!outcome.selected.contains(&pv("x", "1.0.0")));
    }

    #[test]
    fn budget_takes_best_score_per_cost() {
        let mut registry = Registry::new();
        registry.insert(info(pv("r1", "1.0.0"), vec![Dep::new("shared", "*")], 10));
        registry.insert(info(pv("r2", "1.0.0"), vec![], 10));
        registry.insert(info(pv("shared", "1.0.0"), vec![], 5));
        let input = PlanInput {
            registry,
            roots: vec![
                Root {
                    dep: Dep::new("r1", "*"),
                    score: 100,
                },
                Root {
                    dep: Dep::new("r2", "*"),
                    score: 90,
                },
            ],
            mandatory: vec![],
            previous: vec![],
            drop: vec![],
            config: PlanConfig {
                stick_secs: DEFAULT_STICK_SECS,
                budget: Some(20),
            },
            now: 0,
        };
        let outcome = plan(&input);
        // r2 has the better score/cost (9 > 100/15), so it is taken first;
        // r1 then no longer fits (10 + 15 > 20).
        assert!(outcome.selected.contains(&pv("r2", "1.0.0")));
        assert!(!outcome.selected.contains(&pv("r1", "1.0.0")));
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
                    dep: Dep::new("big", "*"),
                    score: 100,
                },
                Root {
                    dep: Dep::new("small", "*"),
                    score: 10,
                },
            ],
            mandatory: vec![],
            previous: vec![],
            drop: vec![],
            config: PlanConfig {
                stick_secs: DEFAULT_STICK_SECS,
                budget: Some(10),
            },
            now: 0,
        };
        let outcome = plan(&input);
        // big alone (20) does not fit, so it is skipped whole; small (5) fits.
        assert!(outcome.selected.contains(&pv("small", "1.0.0")));
        assert!(!outcome.selected.contains(&pv("big", "1.0.0")));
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
        let mut input = input(registry, vec![], vec![Dep::new("m", "*")]);
        input.config.budget = Some(5);
        let outcome = plan(&input);
        assert!(outcome.selected.contains(&pv("m", "1.0.0")));
    }

    #[test]
    fn unresolved_dependency_is_reported() {
        let mut registry = Registry::new();
        registry.insert(info(pv("a", "1.0.0"), vec![Dep::new("b", "^1")], 1));
        registry.insert(info(pv("b", "2.0.0"), vec![], 1));
        let input = input(registry, vec![], vec![Dep::new("a", "*")]);
        let outcome = plan(&input);
        assert!(outcome.unresolved.contains("dependency b of ^1"));
    }

    #[test]
    fn unresolvable_root_is_cut() {
        let registry = Registry::new();
        let input = input(
            registry,
            vec![Root {
                dep: Dep::new("nope", "*"),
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
}
