//! Human-readable explanations of a planning run (DESIGN §6).
//!
//! [`explain`] answers why one package is in the plan, or why it is not,
//! and [`report`] summarises a whole run: the selection, the cut roots, the
//! unresolved entries and the conflicts.
//!
//! Both functions are pure functions of their inputs: they read no clock,
//! use no randomness and iterate ordered collections, so the output is
//! byte-identical across runs.

use std::collections::BTreeSet;

use super::{Cut, CutReason, Ecosystem, Graph, PkgVer, PlanInput, PlanOutcome, size_of};

/// The text of a cut reason, as printed by the explanations.
#[must_use]
const fn reason_text(reason: &CutReason) -> &'static str {
    match reason {
        CutReason::DoesNotFit => "does-not-fit",
        CutReason::Unresolved => "unresolved",
    }
}

/// The versions in the closure of any mandatory entry: pins, lockfile
/// entries and this run's requests.
#[must_use]
fn pinned_versions<E: Ecosystem>(input: &PlanInput<E>) -> BTreeSet<PkgVer<E>> {
    let mut pinned = BTreeSet::new();
    let mut graph = Graph::new(input);
    for dependency in &input.mandatory {
        let Some(seed) = input.registry.resolve_mandatory(dependency) else {
            continue;
        };
        let Some(closure) = graph.closure_of(&seed.ver) else {
            continue;
        };
        pinned.extend(closure);
    }
    pinned
}

/// The closure of every root the plan took, ordered by root name.
///
/// A root's closure covers every version its policy keeps (DESIGN §6.1),
/// as the planner's own budget loop uses it. A root that was cut, cannot
/// be resolved or whose closure is incomplete is skipped: its versions in
/// the outcome were kept by stickiness, not by the root.
#[must_use]
fn root_closures<E: Ecosystem>(
    input: &PlanInput<E>,
    outcome: &PlanOutcome<E>,
) -> Vec<(String, BTreeSet<PkgVer<E>>)> {
    let mut roots: Vec<(String, BTreeSet<PkgVer<E>>)> = Vec::new();
    let mut graph = Graph::new(input);
    for root in &input.roots {
        if outcome.cut.iter().any(|cut| cut.name == root.dep.name) {
            continue;
        }
        let Some(closure) = graph.root_closure(root) else {
            continue;
        };
        roots.push((
            root.dep.name.clone(),
            closure
                .into_iter()
                .map(|id| graph.ver(id).clone())
                .collect(),
        ));
    }
    roots.sort_by(|left, right| left.0.cmp(&right.0));
    roots
}

/// The dropped versions of `package`, in version order, without repeats.
#[must_use]
fn dropped_versions<E: Ecosystem>(input: &PlanInput<E>, package: &str) -> BTreeSet<PkgVer<E>> {
    input
        .drop
        .iter()
        .filter(|version| version.name == package)
        .cloned()
        .collect()
}

/// Why one selected version is in the plan.
#[must_use]
fn why_selected<E: Ecosystem>(
    pinned: &BTreeSet<PkgVer<E>>,
    locked: &BTreeSet<PkgVer<E>>,
    roots: &[(String, BTreeSet<PkgVer<E>>)],
    selected: &PkgVer<E>,
) -> String {
    if pinned.contains(selected) {
        return "pinned".to_owned();
    }
    if locked.contains(selected) {
        return "locked".to_owned();
    }
    for (name, closure) in roots {
        if closure.contains(selected) {
            return format!("root {name}");
        }
    }
    "sticky".to_owned()
}

/// Explain one package: one line per selected version, `<name> <version>
/// (age <n>, <size> bytes) - <why>`, the age counting the new snapshots
/// since it was last chosen (DESIGN §6.3), or why the package is not
/// selected.
///
/// A selected version is `pinned` when it is in the closure of a mandatory
/// entry, `locked` when the caller names it as a lockfile entry (see
/// [`explain_with_locked`]), `root <name>` for the first root by name the
/// plan took whose closure contains it, and `sticky` otherwise. An
/// unselected package lists its dropped versions, its cut roots, its
/// unresolved entries and its conflicts, each in that order and sorted
/// within a category.
#[must_use]
pub fn explain<E: Ecosystem>(
    input: &PlanInput<E>,
    outcome: &PlanOutcome<E>,
    package: &str,
) -> String {
    explain_with_locked(input, outcome, &BTreeSet::new(), package)
}

/// [`explain`] for a view whose lockfile entries are taken exactly, outside
/// the planner (decision 30): a version in `locked` says `locked` rather
/// than `root <name>` or `sticky`.
#[must_use]
pub fn explain_with_locked<E: Ecosystem>(
    input: &PlanInput<E>,
    outcome: &PlanOutcome<E>,
    locked: &BTreeSet<PkgVer<E>>,
    package: &str,
) -> String {
    let pinned = pinned_versions(input);
    let roots = root_closures(input, outcome);
    let mut selected: Vec<(&PkgVer<E>, u32)> = outcome
        .selected
        .iter()
        .map(|(version, age)| (version, *age))
        .filter(|(version, _)| version.name == package)
        .collect();
    selected.sort_by_key(|(version, _)| (*version).clone());

    let mut lines: Vec<String> = Vec::new();
    if selected.is_empty() {
        lines.push(format!("{package}: not selected"));
        for dropped in dropped_versions(input, package) {
            let version = dropped.version_text();
            lines.push(format!("dropped: {version}"));
        }
        let mut cuts: BTreeSet<&str> = BTreeSet::new();
        for cut in &outcome.cut {
            if cut.name == package {
                cuts.insert(reason_text(&cut.reason));
            }
        }
        for cut_reason in cuts {
            lines.push(format!("cut: {cut_reason}"));
        }
        for text in &outcome.unresolved {
            if text.starts_with(package) {
                lines.push(format!("unresolved: {text}"));
            }
        }
        for text in &outcome.conflicts {
            if text.starts_with(package) {
                lines.push(format!("conflict: {text}"));
            }
        }
    } else {
        for &(version, age) in &selected {
            let name = &version.name;
            let text = version.version_text();
            let size = size_of(input, version);
            let why = why_selected(&pinned, locked, &roots, version);
            lines.push(format!("{name} {text} (age {age}, {size} bytes) - {why}"));
        }
    }
    format!("{}\n", lines.join("\n"))
}

/// Report a whole run: the number and size of the selected versions, then
/// every cut root, unresolved entry and conflict, each sorted.
#[must_use]
pub fn report<E: Ecosystem>(input: &PlanInput<E>, outcome: &PlanOutcome<E>) -> String {
    let mut bytes = 0_u64;
    for version in outcome.selected.keys() {
        bytes = bytes.saturating_add(size_of(input, version));
    }
    let mut lines: Vec<String> = Vec::new();
    let count = outcome.selected.len();
    lines.push(format!("selected: {count} versions, {bytes} bytes"));

    let mut cuts: Vec<&Cut> = outcome.cut.iter().collect();
    cuts.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then_with(|| reason_text(&left.reason).cmp(reason_text(&right.reason)))
    });
    for cut in cuts {
        let name = &cut.name;
        let reason = reason_text(&cut.reason);
        lines.push(format!("cut: {name} {reason}"));
    }

    let mut unresolved: Vec<&String> = outcome.unresolved.iter().collect();
    unresolved.sort();
    for text in unresolved {
        lines.push(format!("unresolved: {text}"));
    }

    let mut conflicts: Vec<&String> = outcome.conflicts.iter().collect();
    conflicts.sort();
    for text in conflicts {
        lines.push(format!("conflict: {text}"));
    }

    format!("{}\n", lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cargo, DEFAULT_STICK, Dep, PlanConfig};
    use crate::{PkgVersionInfo, PrevVer, Registry, Root, plan};

    #[must_use]
    fn parse_version(text: &str) -> semver::Version {
        Cargo::parse_version(text).unwrap_or_else(|| panic!("bad test version {text}"))
    }

    #[must_use]
    fn parse_req(text: &str) -> semver::VersionReq {
        Cargo::parse_req(text).unwrap_or_else(|| panic!("bad test requirement {text}"))
    }

    #[must_use]
    fn pkg(name: &str, text: &str) -> PkgVer {
        PkgVer::new(name, parse_version(text))
    }

    #[must_use]
    fn dep(name: &str, text: &str) -> Dep {
        Dep::new(name, parse_req(text))
    }

    #[must_use]
    fn entry(item: PkgVer, deps: Vec<Dep>, size: u64) -> PkgVersionInfo {
        PkgVersionInfo {
            ver: item,
            deps,
            yanked: false,
            size,
        }
    }

    /// `app` with its dependency `lib`, chosen this run.
    #[must_use]
    fn sample() -> PlanInput {
        let mut registry = Registry::new();
        registry.insert(entry(pkg("app", "1.0.0"), vec![dep("lib", "^1")], 10));
        registry.insert(entry(pkg("lib", "1.2.0"), vec![], 7));
        PlanInput {
            registry,
            roots: vec![Root {
                dep: dep("app", "*"),
                policy: crate::VersionPolicy::Latest,
                score: 100,
            }],
            mandatory: vec![],
            previous: vec![],
            drop: vec![],
            config: PlanConfig::default(),
            new_snapshot: false,
        }
    }

    /// A plan with a cut root that fits no budget, an unresolvable root and
    /// a mandatory entry that `drop` removes.
    #[must_use]
    fn mixed() -> PlanInput {
        let mut registry = Registry::new();
        registry.insert(entry(pkg("big", "1.0.0"), vec![], 100));
        registry.insert(entry(pkg("pin", "1.0.0"), vec![], 3));
        PlanInput {
            registry,
            roots: vec![
                Root {
                    dep: dep("big", "*"),
                    policy: crate::VersionPolicy::Latest,
                    score: 100,
                },
                Root {
                    dep: dep("missing", "*"),
                    policy: crate::VersionPolicy::Latest,
                    score: 90,
                },
            ],
            mandatory: vec![dep("pin", "=1.0.0")],
            previous: vec![],
            drop: vec![pkg("pin", "1.0.0")],
            config: PlanConfig {
                stick: DEFAULT_STICK,
                budget: Some(10),
            },
            new_snapshot: false,
        }
    }

    #[test]
    fn explain_dependency_of_a_root() {
        let input = sample();
        let outcome = plan(&input);
        assert_eq!(
            explain(&input, &outcome, "lib"),
            "lib 1.2.0 (age 0, 7 bytes) - root app\n"
        );
        assert_eq!(
            explain(&input, &outcome, "app"),
            "app 1.0.0 (age 0, 10 bytes) - root app\n"
        );
    }

    #[test]
    fn explain_marks_every_version_a_root_policy_keeps() {
        let mut registry = Registry::new();
        registry.insert(entry(pkg("app", "1.0.0"), vec![dep("lib", "^1")], 10));
        registry.insert(entry(pkg("app", "1.1.0"), vec![dep("lib", "^2")], 11));
        registry.insert(entry(pkg("lib", "1.0.0"), vec![], 5));
        registry.insert(entry(pkg("lib", "2.0.0"), vec![], 6));
        let input = PlanInput {
            registry,
            roots: vec![Root {
                dep: dep("app", "*"),
                policy: crate::VersionPolicy::LatestN(2),
                score: 100,
            }],
            mandatory: vec![],
            previous: vec![],
            drop: vec![],
            config: PlanConfig::default(),
            new_snapshot: false,
        };
        let outcome = plan(&input);
        assert_eq!(
            explain(&input, &outcome, "app"),
            "app 1.0.0 (age 0, 10 bytes) - root app\n\
             app 1.1.0 (age 0, 11 bytes) - root app\n"
        );
        assert_eq!(
            explain(&input, &outcome, "lib"),
            "lib 1.0.0 (age 0, 5 bytes) - root app\n\
             lib 2.0.0 (age 0, 6 bytes) - root app\n"
        );
    }

    #[test]
    fn explain_does_not_attribute_a_sticky_version_to_a_cut_root() {
        let mut registry = Registry::new();
        registry.insert(entry(pkg("app", "1.0.0"), vec![], 10));
        registry.insert(entry(pkg("app", "2.0.0"), vec![], 10));
        let input = PlanInput {
            registry,
            roots: vec![Root {
                dep: dep("app", "*"),
                policy: crate::VersionPolicy::LatestPerMajor { max: Some(2) },
                score: 100,
            }],
            mandatory: vec![],
            previous: vec![PrevVer {
                ver: pkg("app", "1.0.0"),
                age: 3,
            }],
            drop: vec![],
            config: PlanConfig {
                stick: DEFAULT_STICK,
                budget: Some(10),
            },
            new_snapshot: false,
        };
        let outcome = plan(&input);
        assert_eq!(
            explain(&input, &outcome, "app"),
            "app 1.0.0 (age 3, 10 bytes) - sticky\n"
        );
    }

    #[test]
    fn explain_labels_lockfile_entries_as_locked() {
        let input = sample();
        let mut outcome = plan(&input);
        let locked = pkg("extra", "1.0.0");
        let mut registry = input.registry;
        registry.insert(entry(locked.clone(), vec![], 4));
        let input = PlanInput { registry, ..input };
        outcome.selected.insert(locked.clone(), 0);
        let locked: BTreeSet<PkgVer> = [locked].into();
        assert_eq!(
            explain_with_locked(&input, &outcome, &locked, "extra"),
            "extra 1.0.0 (age 0, 4 bytes) - locked\n"
        );
    }

    #[test]
    fn explain_pinned_version() {
        let mut registry = Registry::new();
        registry.insert(entry(pkg("lib", "1.0.0"), vec![], 5));
        registry.insert(entry(pkg("lib", "2.0.0"), vec![], 5));
        let input = PlanInput {
            registry,
            roots: vec![],
            mandatory: vec![dep("lib", "=1.0.0")],
            previous: vec![],
            drop: vec![],
            config: PlanConfig::default(),
            new_snapshot: false,
        };
        let outcome = plan(&input);
        assert_eq!(
            explain(&input, &outcome, "lib"),
            "lib 1.0.0 (age 0, 5 bytes) - pinned\n"
        );
    }

    #[test]
    fn explain_sticky_version() {
        let mut registry = Registry::new();
        registry.insert(entry(pkg("old", "1.0.0"), vec![], 6));
        let input = PlanInput {
            registry,
            roots: vec![],
            mandatory: vec![],
            previous: vec![PrevVer {
                ver: pkg("old", "1.0.0"),
                age: 4,
            }],
            drop: vec![],
            config: PlanConfig::default(),
            new_snapshot: false,
        };
        let outcome = plan(&input);
        assert_eq!(
            explain(&input, &outcome, "old"),
            "old 1.0.0 (age 4, 6 bytes) - sticky\n"
        );
    }

    #[test]
    fn explain_cut_root_reports_reason() {
        let mut registry = Registry::new();
        registry.insert(entry(pkg("big", "1.0.0"), vec![], 100));
        let input = PlanInput {
            registry,
            roots: vec![Root {
                dep: dep("big", "*"),
                policy: crate::VersionPolicy::Latest,
                score: 100,
            }],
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
        assert_eq!(
            explain(&input, &outcome, "big"),
            "big: not selected\ncut: does-not-fit\n"
        );
    }

    #[test]
    fn explain_dropped_package() {
        let mut registry = Registry::new();
        registry.insert(entry(pkg("old", "1.0.0"), vec![], 3));
        let input = PlanInput {
            registry,
            roots: vec![],
            mandatory: vec![],
            previous: vec![],
            drop: vec![pkg("old", "1.0.0")],
            config: PlanConfig::default(),
            new_snapshot: false,
        };
        let outcome = plan(&input);
        assert_eq!(
            explain(&input, &outcome, "old"),
            "old: not selected\ndropped: 1.0.0\n"
        );
    }

    #[test]
    fn explain_conflict() {
        let mut registry = Registry::new();
        registry.insert(entry(pkg("pin", "1.0.0"), vec![], 4));
        let input = PlanInput {
            registry,
            roots: vec![],
            mandatory: vec![dep("pin", "=1.0.0")],
            previous: vec![],
            drop: vec![pkg("pin", "1.0.0")],
            config: PlanConfig::default(),
            new_snapshot: false,
        };
        let outcome = plan(&input);
        assert_eq!(
            explain(&input, &outcome, "pin"),
            "pin: not selected\ndropped: 1.0.0\nconflict: pin 1.0.0\n"
        );
    }

    #[test]
    fn report_lists_cuts_unresolved_and_conflicts_sorted() {
        let input = mixed();
        let outcome = plan(&input);
        assert_eq!(
            report(&input, &outcome),
            "selected: 0 versions, 0 bytes\ncut: big does-not-fit\ncut: missing unresolved\nunresolved: missing *\nconflict: pin 1.0.0\n"
        );
        assert_eq!(
            explain(&input, &outcome, "missing"),
            "missing: not selected\ncut: unresolved\nunresolved: missing *\n"
        );
        assert_eq!(
            explain(&input, &outcome, "big"),
            "big: not selected\ncut: does-not-fit\n"
        );
    }

    #[test]
    fn explain_and_report_are_deterministic() {
        let input = sample();
        let outcome = plan(&input);
        assert_eq!(
            explain(&input, &outcome, "lib"),
            explain(&input, &outcome, "lib")
        );
        assert_eq!(report(&input, &outcome), report(&input, &outcome));
    }
}
