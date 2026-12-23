//! The two plans of a `pypi` view (H16, decision 40, DESIGN §6.3):
//! stickiness, `drop`, and the report of `agm plan --dry-run` and
//! `--explain`.
//!
//! A version is a project and its PEP 440 version. A plan chooses, at age
//! 0, the versions an exact input names (`locked`), those of the pins'
//! closure (`pinned`) and those of the roots the budget takes; the live
//! snapshot's versions not chosen stay at their age, closed as pins of
//! themselves, unless `drop` names their project, their page lists no file
//! of them that fits a target any more, or, in the plan that makes a new
//! snapshot, their age reaches `stick` or every such file is yanked. One a
//! lockfile named stays exactly, without a closure (decision 30). The sync
//! makes both plans and fetches what either needs; `agm plan` records the
//! first when its files are the live snapshot's, the second otherwise, and
//! then writes the second's ages (`pypi-ages/1`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use agm_core::cjson;
use agm_core::store::Hash;
use agm_plan::VersionPolicy;
use agm_src_pypi::{
    Closure, Outcome, PopularRoot, Requirement, Target, Version, Wanted, WantedFiles,
    fitting_files, normalize_name, plan_popular,
};
use serde::{Deserialize, Serialize};

use crate::dir::Online;
use crate::error::Error;

/// The format tag of an ages document.
pub(crate) const AGES_FORMAT: &str = "pypi-ages/1";

/// The largest ages document read.
const MAX_AGES: u64 = 64 * 1024 * 1024;

/// Why a version is in a plan, in the order the report prefers them.
pub(crate) const LOCKED: &str = "locked";
pub(crate) const PINNED: &str = "pinned";
pub(crate) const STICKY: &str = "sticky";

// ---------------------------------------------------------------------------
// the ages document
// ---------------------------------------------------------------------------

/// A version of the live snapshot, with its age: the new snapshots since
/// it was last chosen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Aged {
    /// The project's normalized name.
    pub name: String,
    /// The version, normalized.
    pub version: String,
    /// New snapshots since it was last chosen.
    pub age: u32,
    /// Whether an exact input named it: then it stays exactly, without a
    /// closure.
    #[serde(
        default,
        deserialize_with = "crate::cargo::only_true",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub locked: bool,
}

/// `pypi-ages/1` (DESIGN §3.5): the tag, the repository, the root of the
/// snapshot the ages are of, then the versions, sorted by name and version.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AgesDocument {
    agm: String,
    repository: String,
    root: String,
    versions: Vec<Aged>,
}

/// The ages of the live snapshot of `repository`: empty when none were
/// recorded, or when they are of another snapshot than the live one.
///
/// # Errors
/// Returns an error when the document or the history cannot be read.
pub(crate) fn live_ages(online: &Online, repository: &str) -> Result<Vec<Aged>, Error> {
    let path = online.ages_path(repository);
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(Error::io(format!("reading {}", path.display()), error)),
    };
    let reader = std::io::BufReader::new(agm_core::fsio::Bounded::new(file, MAX_AGES));
    let document: AgesDocument = cjson::from_reader(reader)
        .map_err(|error| Error::state(path.display().to_string(), error))?;
    let check = || -> Result<(), String> {
        if document.agm != AGES_FORMAT {
            return Err(format!("not a {AGES_FORMAT}"));
        }
        if document.repository != repository {
            return Err("the ages of another repository".to_string());
        }
        Hash::from_hex(&document.root).map_err(|_| "root is not a hash".to_string())?;
        if document
            .versions
            .windows(2)
            .any(|pair| (&pair[0].name, &pair[0].version) >= (&pair[1].name, &pair[1].version))
        {
            return Err("versions are not sorted and unique".to_string());
        }
        Ok(())
    };
    check().map_err(|error| Error::state(path.display().to_string(), error))?;
    let live = online
        .store
        .snapshots(repository)?
        .and_then(|history| history.latest().map(|snapshot| snapshot.root.to_hex()));
    Ok(if live.as_deref() == Some(document.root.as_str()) {
        document.versions
    } else {
        Vec::new()
    })
}

/// Write the ages of the snapshot `root` of `repository`, atomically.
///
/// # Errors
/// Returns an error when the file cannot be written.
pub(crate) fn write_ages(
    path: &Path,
    repository: &str,
    root: Hash,
    versions: Vec<Aged>,
) -> Result<(), Error> {
    let mut versions = versions;
    versions.sort_by(|left, right| (&left.name, &left.version).cmp(&(&right.name, &right.version)));
    let document = AgesDocument {
        agm: AGES_FORMAT.to_string(),
        repository: repository.to_string(),
        root: root.to_hex(),
        versions,
    };
    agm_core::fsio::write_atomic_with(path, |out| {
        cjson::to_writer(out, &document).map_err(std::io::Error::other)
    })
    .map_err(|error| Error::io(format!("writing {}", path.display()), error))
}

// ---------------------------------------------------------------------------
// what the selection records of the plans
// ---------------------------------------------------------------------------

/// A version of a selection (`pypi-selection/2`), with its age and why in
/// each plan that has it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlannedVersion {
    /// The project's normalized name.
    pub name: String,
    /// The version, normalized.
    pub version: String,
    /// The bytes of its files, by its page's sizes.
    #[serde(deserialize_with = "cjson::int53")]
    pub bytes: u64,
    /// Its age in the plan that makes no new snapshot.
    #[serde(
        default,
        deserialize_with = "cjson::some",
        skip_serializing_if = "Option::is_none"
    )]
    pub age: Option<u32>,
    /// Why that plan has it: `locked`, `pinned`, `root <name>`, `sticky`.
    #[serde(
        default,
        deserialize_with = "cjson::some",
        skip_serializing_if = "Option::is_none"
    )]
    pub why: Option<String>,
    /// Its age in the plan that makes one.
    #[serde(
        default,
        deserialize_with = "cjson::some",
        skip_serializing_if = "Option::is_none"
    )]
    pub new_age: Option<u32>,
    /// Why that plan has it.
    #[serde(
        default,
        deserialize_with = "cjson::some",
        skip_serializing_if = "Option::is_none"
    )]
    pub new_why: Option<String>,
    /// Whether an exact input names it, or named it.
    #[serde(
        default,
        deserialize_with = "crate::cargo::only_true",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub locked: bool,
}

/// A root a plan cut, and why: `does-not-fit` or `unresolved`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CutRoot {
    /// The root's normalized name.
    pub name: String,
    /// Why it was cut.
    pub reason: String,
}

/// What a selection records of its two plans.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Plans {
    /// Every version of either plan, sorted by name and version.
    pub versions: Vec<PlannedVersion>,
    /// The roots the plan that makes no new snapshot cut, sorted.
    pub cut: Vec<CutRoot>,
    /// The roots the plan that makes one cut, sorted.
    pub new_cut: Vec<CutRoot>,
    /// What an input names that `drop` removes, sorted.
    pub conflicts: Vec<String>,
    /// The paths of the leaves only the first plan serves, sorted.
    pub now_only: Vec<String>,
    /// The paths of the leaves only the second plan serves, sorted.
    pub new_only: Vec<String>,
}

// ---------------------------------------------------------------------------
// one plan
// ---------------------------------------------------------------------------

/// What both plans start from.
pub(crate) struct PlanFrom<'a> {
    /// The repository id, for errors.
    pub repository: &'a str,
    /// The closure, which has read everything either plan needs.
    pub closure: &'a Closure,
    pub targets: &'a [Target],
    /// The versions the exact inputs name.
    pub locked: &'a [Wanted],
    /// The versions of the pins' closure, each with whether a requirement
    /// names it exactly.
    pub pinned: &'a [(String, Version, bool)],
    /// The live snapshot's versions.
    pub previous: &'a [Aged],
    pub stick: u32,
    /// The popularity roots, their policy and the budget.
    pub popular: Option<(&'a [PopularRoot], VersionPolicy, Option<u64>)>,
}

/// A version of one plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Chosen {
    pub age: u32,
    pub why: String,
    pub locked: bool,
    /// Its files, as each input that wants it says.
    pub files: Vec<WantedFiles>,
}

/// One plan: its versions and the roots it cut.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct OnePlan {
    pub versions: BTreeMap<(String, Version), Chosen>,
    pub cut: Vec<CutRoot>,
    /// The note of the budget's loop, with a popularity view.
    pub note: Option<String>,
}

impl OnePlan {
    /// Its versions as the sync wants their files.
    pub(crate) fn wanted(&self) -> Vec<Wanted> {
        let mut wanted = Vec::new();
        for ((project, version), chosen) in &self.versions {
            for files in &chosen.files {
                wanted.push(Wanted {
                    project: project.clone(),
                    version: version.clone(),
                    files: files.clone(),
                });
            }
        }
        wanted
    }

    fn choose(&mut self, key: (String, Version), why: &str, locked: bool, files: WantedFiles) {
        let chosen = self.versions.entry(key).or_insert_with(|| Chosen {
            age: 0,
            why: why.to_string(),
            locked,
            files: Vec::new(),
        });
        if chosen.why == STICKY {
            chosen.why = why.to_string();
            chosen.age = 0;
        }
        chosen.locked |= locked;
        if !chosen.files.contains(&files) {
            chosen.files.push(files);
        }
    }
}

/// The previous versions that may stay sticky: not dropped (the caller
/// leaves those out), on their page with a file that fits a target.
pub(crate) fn sticky_candidates<'a>(
    closure: &Closure,
    targets: &[Target],
    previous: &'a [Aged],
) -> Vec<(&'a Aged, Version)> {
    previous
        .iter()
        .filter_map(|aged| {
            let version: Version = aged.version.parse().ok()?;
            let page = closure.page(&aged.name)?;
            let files = fitting_files(page, &aged.name, &version, targets, true).ok()?;
            (!files.is_empty()).then_some((aged, version))
        })
        .collect()
}

/// The requirement of exactly `version` of `project`.
pub(crate) fn exactly(project: &str, version: &Version) -> Option<Requirement> {
    format!("{project}=={version}").parse().ok()
}

/// The URL and size of the files of versions wanted.
pub(crate) type Files<'a> = dyn FnMut(&[Wanted]) -> Result<Vec<(String, u64)>, Error> + 'a;

/// The error of a closure that lacks what a plan needs.
fn lacking(from: &PlanFrom<'_>, what: &str) -> Error {
    Error::selection(from.repository, format!("{what} is not complete"))
}

/// One plan (DESIGN §6.3): what the inputs and pins choose, the sticky
/// versions and their closure, then the roots the budget takes.
///
/// # Errors
/// When the closure lacks what a plan needs, which the caller's reading
/// rules out, or `files` fails.
pub(crate) fn plan_one(
    from: &PlanFrom<'_>,
    new_snapshot: bool,
    files: &mut Files<'_>,
) -> Result<OnePlan, Error> {
    let mut plan = OnePlan::default();
    for wanted in from.locked {
        let key = (wanted.project.clone(), wanted.version.clone());
        plan.choose(key, LOCKED, true, wanted.files.clone());
    }
    for (project, version, exact) in from.pinned {
        let key = (project.clone(), version.clone());
        plan.choose(key, PINNED, false, WantedFiles::Fitting { yanked: *exact });
    }
    sticky(from, new_snapshot, &mut plan)?;
    if let Some(popular) = from.popular {
        take_roots(from, &mut plan, popular, files)?;
    }
    Ok(plan)
}

/// The live snapshot's versions not chosen, by the sticky rule, with
/// their closure.
fn sticky(from: &PlanFrom<'_>, new_snapshot: bool, plan: &mut OnePlan) -> Result<(), Error> {
    let aging = u32::from(new_snapshot);

    let mut ages: BTreeMap<(String, Version), u32> = BTreeMap::new();
    let mut requirements = Vec::new();
    for (aged, version) in sticky_candidates(from.closure, from.targets, from.previous) {
        let key = (aged.name.clone(), version.clone());
        ages.insert(key.clone(), aged.age.saturating_add(aging));
        if plan.versions.contains_key(&key) || aged.age.saturating_add(aging) >= from.stick {
            continue;
        }
        if new_snapshot && is_yanked(from.closure, from.targets, &aged.name, &version) {
            continue;
        }
        if aged.locked {
            plan.versions.insert(
                key,
                Chosen {
                    age: aged.age.saturating_add(aging),
                    why: STICKY.to_string(),
                    locked: true,
                    files: vec![WantedFiles::Fitting { yanked: true }],
                },
            );
        } else if let Some(requirement) = exactly(&aged.name, &version) {
            requirements.push(requirement);
        }
    }
    if !requirements.is_empty() {
        let Outcome::Done(closed) = from.closure.run(&requirements) else {
            return Err(lacking(from, "the sticky versions' closure"));
        };
        for (project, versions) in closed.selected() {
            for version in versions {
                let exact = closed.exact.contains(&(project.clone(), version.clone()));
                let key = (project.clone(), version);
                if plan.versions.contains_key(&key) {
                    continue;
                }
                plan.versions.insert(
                    key.clone(),
                    Chosen {
                        age: ages.get(&key).copied().unwrap_or(0),
                        why: STICKY.to_string(),
                        locked: false,
                        files: vec![WantedFiles::Fitting { yanked: exact }],
                    },
                );
            }
        }
    }
    Ok(())
}

/// The roots the budget takes, after what the plan holds.
fn take_roots(
    from: &PlanFrom<'_>,
    plan: &mut OnePlan,
    (roots, policy, budget): (&[PopularRoot], VersionPolicy, Option<u64>),
    files: &mut Files<'_>,
) -> Result<(), Error> {
    let mandatory = files(&plan.wanted())?;
    let popular = plan_popular(
        from.closure,
        from.targets,
        roots,
        policy,
        &mandatory,
        budget,
    )
    .map_err(|_| lacking(from, "the roots' closure"))?;
    for (key, exact) in &popular.selected {
        // The first root by name whose closure holds it.
        let root = popular
            .closures
            .iter()
            .find(|(_, closure)| closure.contains(key))
            .map_or_else(String::new, |(root, _)| root.clone());
        plan.choose(
            key.clone(),
            &format!("root {root}"),
            false,
            WantedFiles::Fitting { yanked: *exact },
        );
    }
    plan.cut = popular
        .cut
        .iter()
        .map(|name| (name, "does-not-fit"))
        .chain(popular.unresolved.iter().map(|name| (name, "unresolved")))
        .map(|(name, reason)| CutRoot {
            name: name.clone(),
            reason: reason.to_string(),
        })
        .collect();
    plan.cut.sort();
    plan.note = Some(format!(
        "{} roots taken, {} cut by the budget{}, {} with no version a target installs; {} \
         bytes of files{}",
        popular.taken.len(),
        popular.cut.len(),
        if popular.cut.is_empty() {
            String::new()
        } else {
            format!(" ({})", popular.cut.join(", "))
        },
        popular.unresolved.len(),
        popular.bytes,
        budget.map_or(String::new(), |budget| format!(" of a budget of {budget}"))
    ));
    Ok(())
}

/// Whether every file of a version that fits a target is yanked (PEP 592
/// yanks files; a version whose fitting files all are is yanked).
fn is_yanked(closure: &Closure, targets: &[Target], project: &str, version: &Version) -> bool {
    closure.page(project).is_some_and(|page| {
        fitting_files(page, project, version, targets, false).is_ok_and(|files| files.is_empty())
    })
}

/// The versions of both plans as the selection records them; `bytes`
/// gives a version's bytes.
pub(crate) fn planned_versions(
    now: &OnePlan,
    new: &OnePlan,
    bytes: &BTreeMap<(String, Version), u64>,
) -> Vec<PlannedVersion> {
    let keys: BTreeSet<&(String, Version)> =
        now.versions.keys().chain(new.versions.keys()).collect();
    let mut versions: Vec<PlannedVersion> = keys
        .into_iter()
        .map(|key| {
            let first = now.versions.get(key);
            let second = new.versions.get(key);
            PlannedVersion {
                name: key.0.clone(),
                version: key.1.to_string(),
                bytes: bytes.get(key).copied().unwrap_or(0),
                age: first.map(|chosen| chosen.age),
                why: first.map(|chosen| chosen.why.clone()),
                new_age: second.map(|chosen| chosen.age),
                new_why: second.map(|chosen| chosen.why.clone()),
                locked: first.is_some_and(|chosen| chosen.locked)
                    || second.is_some_and(|chosen| chosen.locked),
            }
        })
        .collect();
    versions.sort_by(|left, right| (&left.name, &left.version).cmp(&(&right.name, &right.version)));
    versions
}

// ---------------------------------------------------------------------------
// the report
// ---------------------------------------------------------------------------

/// The report of a plan (`second` says which), or why `package` is in or
/// out of it (DESIGN §6, H16), in the form of cargo's; `ages`, when given,
/// are the live snapshot's, which win over those the plan recorded.
#[must_use]
pub(crate) fn report(
    plans: &Plans,
    drop: &[String],
    second: bool,
    ages: Option<&BTreeMap<(String, String), u32>>,
    package: Option<&str>,
) -> String {
    let of = |version: &PlannedVersion| -> Option<(u32, String)> {
        let (age, why) = if second {
            (version.new_age?, version.new_why.clone()?)
        } else {
            (version.age?, version.why.clone()?)
        };
        let live = ages.and_then(|ages| ages.get(&(version.name.clone(), version.version.clone())));
        Some((live.copied().unwrap_or(age), why))
    };
    let cut = if second { &plans.new_cut } else { &plans.cut };
    let mut lines = Vec::new();
    match package {
        None => {
            let selected: Vec<&PlannedVersion> = plans
                .versions
                .iter()
                .filter(|version| of(version).is_some())
                .collect();
            let bytes: u64 = selected.iter().map(|version| version.bytes).sum();
            lines.push(format!(
                "selected: {} versions, {bytes} bytes",
                selected.len()
            ));
            lines.extend(
                cut.iter()
                    .map(|cut| format!("cut: {} {}", cut.name, cut.reason)),
            );
            lines.extend(
                plans
                    .conflicts
                    .iter()
                    .map(|text| format!("conflict: {text}")),
            );
        }
        Some(package) => {
            let name = normalize_name(package).unwrap_or_else(|_| package.to_string());
            for version in plans.versions.iter().filter(|version| version.name == name) {
                if let Some((age, why)) = of(version) {
                    lines.push(format!(
                        "{} {} (age {age}, {} bytes) - {why}",
                        version.name, version.version, version.bytes
                    ));
                }
            }
            if lines.is_empty() {
                lines.push(format!("{name}: not selected"));
                if drop.contains(&name) {
                    lines.push("dropped".to_string());
                }
                lines.extend(
                    cut.iter()
                        .filter(|cut| cut.name == name)
                        .map(|cut| format!("cut: {}", cut.reason)),
                );
                lines.extend(
                    plans
                        .conflicts
                        .iter()
                        .filter(|text| conflict_names(text, &name))
                        .map(|text| format!("conflict: {text}")),
                );
            }
        }
    }
    format!("{}\n", lines.join("\n"))
}

/// Whether a conflict, `<project> <version>` or a requirement, names
/// `project`.
fn conflict_names(text: &str, project: &str) -> bool {
    let name: String = text
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    normalize_name(&name).is_ok_and(|name| name == project)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(
        name: &str,
        text: &str,
        now: Option<(u32, &str)>,
        new: Option<(u32, &str)>,
    ) -> PlannedVersion {
        PlannedVersion {
            name: name.to_string(),
            version: text.to_string(),
            bytes: 100,
            age: now.map(|(age, _)| age),
            why: now.map(|(_, why)| why.to_string()),
            new_age: new.map(|(age, _)| age),
            new_why: new.map(|(_, why)| why.to_string()),
            locked: false,
        }
    }

    /// A page of `project` with one wheel per version, `yanked` ones
    /// yanked.
    fn page(project: &str, versions: &[&str], yanked: &[&str]) -> agm_src_pypi::SimplePage {
        let files: Vec<String> = versions
            .iter()
            .map(|version| {
                format!(
                    r#"{{"filename":"{project}-{version}-py3-none-any.whl","url":"https://files.pythonhosted.org/{project}-{version}-py3-none-any.whl","hashes":{{"sha256":"{}"}},"size":10,"upload-time":"2026-12-01T00:00:00Z","yanked":{},"requires-python":null,"core-metadata":false}}"#,
                    "a".repeat(64),
                    yanked.contains(version)
                )
            })
            .collect();
        agm_src_pypi::parse_simple_json(&format!(
            r#"{{"meta":{{"api-version":"1.4","_last-serial":1}},"name":"{project}","versions":[{}],"files":[{}]}}"#,
            versions
                .iter()
                .map(|version| format!("\"{version}\""))
                .collect::<Vec<_>>()
                .join(","),
            files.join(",")
        ))
        .unwrap()
    }

    fn aged(name: &str, version: &str, age: u32, locked: bool) -> Aged {
        Aged {
            name: name.to_string(),
            version: version.to_string(),
            age,
            locked,
        }
    }

    #[test]
    fn a_previous_version_stays_by_the_sticky_rule() {
        let targets = [Target::new("3.13", "manylinux_2_41_x86_64".parse().unwrap()).unwrap()];
        let mut closure = Closure::new(&targets, agm_src_pypi::ExtrasPolicy::default());
        closure.add_page("aa", page("aa", &["1.0"], &[]));
        closure.add_page("bb", page("bb", &["1.0"], &[]));
        closure.add_page("cc", page("cc", &["1.0"], &["1.0"]));
        closure.add_page("dd", page("dd", &["2.0"], &[]));
        closure.add_page("ee", page("ee", &["1.0", "2.0"], &[]));
        let previous = [
            // Locked before: kept exactly, without a closure.
            aged("aa", "1.0", 1, true),
            // At `stick` once a new snapshot ages it.
            aged("bb", "1.0", 2, false),
            // Yanked: sticky until a new snapshot.
            aged("cc", "1.0", 0, false),
            // Gone from its page: gone at once.
            aged("dd", "1.0", 0, false),
            // Chosen again by a pin: at age 0.
            aged("ee", "1.0", 1, false),
        ];
        let pinned = [("ee".to_string(), "1.0".parse().unwrap(), true)];
        let from = PlanFrom {
            repository: "py",
            closure: &closure,
            targets: &targets,
            locked: &[],
            pinned: &pinned,
            previous: &previous,
            stick: 3,
            popular: None,
        };
        let mut files = |_: &[Wanted]| -> Result<Vec<(String, u64)>, Error> { Ok(Vec::new()) };
        let ages = |plan: &OnePlan| -> Vec<(String, u32, String)> {
            plan.versions
                .iter()
                .map(|((name, version), chosen)| {
                    (format!("{name} {version}"), chosen.age, chosen.why.clone())
                })
                .collect()
        };
        let row = |name: &str, age: u32, why: &str| (name.to_string(), age, why.to_string());
        let now = plan_one(&from, false, &mut files).unwrap();
        assert_eq!(
            ages(&now),
            [
                row("aa 1.0", 1, STICKY),
                row("bb 1.0", 2, STICKY),
                row("cc 1.0", 0, STICKY),
                row("ee 1.0", 0, PINNED),
            ]
        );
        assert!(now.versions[&("aa".to_string(), "1.0".parse().unwrap())].locked);
        let new = plan_one(&from, true, &mut files).unwrap();
        assert_eq!(
            ages(&new),
            [row("aa 1.0", 2, STICKY), row("ee 1.0", 0, PINNED)]
        );
    }

    #[test]
    fn the_report_reads_the_plan_it_is_asked() {
        let plans = Plans {
            versions: vec![
                version("six", "1.16.0", Some((1, STICKY)), None),
                version(
                    "six",
                    "1.17.0",
                    Some((0, "root six")),
                    Some((0, "root six")),
                ),
            ],
            cut: vec![CutRoot {
                name: "markupsafe".to_string(),
                reason: "does-not-fit".to_string(),
            }],
            new_cut: Vec::new(),
            conflicts: vec!["types-six 1.0".to_string()],
            ..Plans::default()
        };
        let drop = ["types-six".to_string()];
        assert_eq!(
            report(&plans, &drop, false, None, None),
            "selected: 2 versions, 200 bytes\ncut: markupsafe does-not-fit\nconflict: types-six 1.0\n"
        );
        assert_eq!(
            report(&plans, &drop, true, None, None),
            "selected: 1 versions, 100 bytes\nconflict: types-six 1.0\n"
        );
        assert_eq!(
            report(&plans, &drop, false, None, Some("Six")),
            "six 1.16.0 (age 1, 100 bytes) - sticky\nsix 1.17.0 (age 0, 100 bytes) - root six\n"
        );
        assert_eq!(
            report(&plans, &drop, false, None, Some("markupsafe")),
            "markupsafe: not selected\ncut: does-not-fit\n"
        );
        assert_eq!(
            report(&plans, &drop, false, None, Some("types_six")),
            "types-six: not selected\ndropped\nconflict: types-six 1.0\n"
        );
    }
}
