//! A popularity view of `PyPI` (H10, DESIGN §6): its roots from
//! `top-pypi-packages.min.json`, each root's versions by its policy, and
//! the budget, without I/O.
//!
//! A root's closure is H5's ([`Closure`]) of `<project>==<version>` for
//! each version its policy keeps, so a root and a pin follow one rule. Its
//! cost is the bytes of the files that closure selects, by the pages'
//! sizes (PEP 700), each file counted once whatever shares it; the loop
//! is `agm_plan::greedy`.

use std::collections::{BTreeMap, BTreeSet};

use agm_plan::greedy::{Candidate, greedy};
use agm_plan::{Dep, Ecosystem, PkgVer, PkgVersionInfo, Registry, VersionPolicy};
use serde::Deserialize;

use crate::closure::{Closure, Outcome, installs};
use crate::name::normalize_name;
use crate::requirement::Requirement;
use crate::simple::{SimpleFile, SimplePage, Yanked};
use crate::specifier::{Operator, Specifiers};
use crate::tags::Target;
use crate::version::Version;
use crate::{Error, file_version, fits, is_sdist};

/// The most rows a popularity list may have; the real one has 15,000.
const MAX_ROWS: usize = 1_000_000;

// ---------------------------------------------------------------------------
// the ecosystem
// ---------------------------------------------------------------------------

/// `PyPI`'s versions (PEP 440) and specifiers, for the planner's version
/// policies (DESIGN §6.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pypi;

impl Ecosystem for Pypi {
    type Version = Version;
    type Req = Specifiers;

    fn parse_version(text: &str) -> Option<Version> {
        text.parse().ok()
    }

    fn parse_req(text: &str) -> Option<Specifiers> {
        text.parse().ok()
    }

    /// Pre-releases only when a clause names one.
    fn req_matches(req: &Specifiers, version: &Version) -> bool {
        req.contains(version, None)
    }

    fn exact_pin(req: &Specifiers) -> Option<Version> {
        match req.clauses() {
            [clause]
                if clause.operator() == Operator::Equal && !clause.to_string().ends_with(".*") =>
            {
                clause.version().cloned()
            }
            _ => None,
        }
    }

    fn req_text(req: &Specifiers) -> String {
        req.to_string()
    }

    fn version_text(version: &Version) -> String {
        version.to_string()
    }

    /// Cargo's rule on the release segment: the first number from 1 up,
    /// `0.<minor>` for 0.x and `0.0.<patch>` for 0.0.x. A calendar-versioned project
    /// has a line a year.
    fn line(version: &Version) -> [u64; 3] {
        let at = |index: usize| version.release().get(index).copied().unwrap_or(0);
        match (at(0), at(1)) {
            (0, 0) => [0, 0, at(2)],
            (0, minor) => [0, minor, 0],
            (major, _) => [major, 0, 0],
        }
    }
}

// ---------------------------------------------------------------------------
// the popularity list
// ---------------------------------------------------------------------------

/// One row of the popularity list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopRow {
    /// The project's normalized name.
    pub project: String,
    /// Its downloads over the list's 30 days.
    pub downloads: u64,
}

/// `top-pypi-packages.min.json`: the most downloaded projects, most first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopList {
    /// When the list was made, as it says (`2026-12-01 06:58:41`).
    pub last_update: String,
    /// The projects, in the list's order, each once.
    pub rows: Vec<TopRow>,
}

/// The fields read; the others are skipped, as upstream may add some
/// (R76).
#[derive(Deserialize)]
struct RawList {
    last_update: String,
    rows: Vec<RawRow>,
}

#[derive(Deserialize)]
struct RawRow {
    project: String,
    download_count: u64,
}

/// Read the popularity list (`docs/refs/pypi.md` §2): `last_update` and
/// `rows` of `project` and `download_count`. A name is normalized, and
/// kept at its first row.
///
/// # Errors
/// [`Error::Json`] for text that is not such a list, [`Error::Syntax`]
/// for a name that is not one, [`Error::Field`] past a million rows.
pub fn parse_top_list(text: &str) -> Result<TopList, Error> {
    let raw: RawList =
        serde_json::from_str(text).map_err(|error| Error::Json(error.to_string()))?;
    if raw.rows.len() > MAX_ROWS {
        return Err(Error::Field {
            field: "rows".to_string(),
            what: "more than a million rows",
        });
    }
    let mut seen = BTreeSet::new();
    let mut rows = Vec::with_capacity(raw.rows.len());
    for row in raw.rows {
        let project = normalize_name(&row.project)?;
        if seen.insert(project.clone()) {
            rows.push(TopRow {
                project,
                downloads: row.download_count,
            });
        }
    }
    Ok(TopList {
        last_update: raw.last_update,
        rows,
    })
}

// ---------------------------------------------------------------------------
// roots
// ---------------------------------------------------------------------------

/// The versions of a root its policy keeps: of those with a file not
/// yanked that some target installs, final releases, newest first.
#[must_use]
pub fn policy_versions(
    page: &SimplePage,
    project: &str,
    targets: &[Target],
    policy: VersionPolicy,
) -> Vec<Version> {
    let mut candidates = BTreeSet::new();
    for file in &page.files {
        for target in targets {
            if let Some((version, _)) = installs(file, project, target, false) {
                candidates.insert(version);
            }
        }
    }
    let mut registry: Registry<Pypi> = Registry::new();
    for version in candidates {
        registry.insert(PkgVersionInfo {
            ver: PkgVer::new(project, version),
            deps: Vec::new(),
            yanked: false,
            size: 0,
        });
    }
    registry
        .policy_seeds(&Dep::new(project, Specifiers::default()), policy, &[])
        .into_iter()
        .map(|ver| ver.version)
        .collect()
}

/// A root's requirements: `<project>==<version>` for each version its
/// policy keeps.
///
/// # Errors
/// Never for a normalized name and a version of a page; the error of a
/// requirement that does not parse otherwise.
pub fn root_requirements(
    page: &SimplePage,
    project: &str,
    targets: &[Target],
    policy: VersionPolicy,
) -> Result<Vec<Requirement>, Error> {
    policy_versions(page, project, targets, policy)
        .iter()
        .map(|version| format!("{project}=={version}").parse())
        .collect()
}

/// The files of `version` on its page that a closed version carries: those
/// that fit a target, and its sdists; yanked ones only when `yanked`, for a
/// version a requirement names exactly (H5).
///
/// # Errors
/// The error of a wheel name that does not parse.
pub fn fitting_files<'a>(
    page: &'a SimplePage,
    project: &str,
    version: &Version,
    targets: &[Target],
    yanked: bool,
) -> Result<Vec<&'a SimpleFile>, Error> {
    let mut chosen = Vec::new();
    for file in &page.files {
        if file_version(&file.filename, project).as_ref() != Some(version)
            || !(yanked || file.yanked == Yanked::No)
        {
            continue;
        }
        if is_sdist(&file.filename) || fits(&file.filename, targets)? {
            chosen.push(file);
        }
    }
    Ok(chosen)
}

// ---------------------------------------------------------------------------
// the plan
// ---------------------------------------------------------------------------

/// A root of the view: a project and its score.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PopularRoot {
    /// The project's normalized name.
    pub project: String,
    /// Its downloads plus one.
    pub score: u64,
}

/// What a popularity view selects.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Popular {
    /// The roots taken, in the order taken.
    pub taken: Vec<String>,
    /// The roots that did not fit, in rank order.
    pub cut: Vec<String>,
    /// The roots with no page or no version a target installs, in rank
    /// order.
    pub unresolved: Vec<String>,
    /// The versions the taken roots' closures select, each with whether a
    /// requirement names it exactly, so its yanked files count.
    pub selected: BTreeMap<(String, Version), bool>,
    /// Each taken root's closure, by the root's name.
    pub closures: BTreeMap<String, BTreeSet<(String, Version)>>,
    /// The bytes of every file selected, the mandatory ones included.
    pub bytes: u64,
}

/// The pages or metadata files a plan still lacks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lacking(pub Outcome);

/// Plan a popularity view: each root's closure from what `closure` has
/// read, the files of `mandatory` (URL and size) selected first, then the
/// budget's loop.
///
/// # Errors
/// [`Lacking`] when `closure` has not read everything a root's closure
/// needs: the caller closes every root together first.
pub fn plan_popular(
    closure: &Closure,
    targets: &[Target],
    roots: &[PopularRoot],
    policy: VersionPolicy,
    mandatory: &[(String, u64)],
    budget: Option<u64>,
) -> Result<Popular, Lacking> {
    let mut items: BTreeMap<String, u32> = BTreeMap::new();
    let mut sizes: Vec<u64> = Vec::new();
    let mut item = |url: &str, size: u64| -> u32 {
        *items.entry(url.to_string()).or_insert_with(|| {
            sizes.push(size);
            u32::try_from(sizes.len() - 1).unwrap_or(u32::MAX)
        })
    };
    let mandatory: Vec<u32> = mandatory
        .iter()
        .map(|(url, size)| item(url, *size))
        .collect();
    let mut popular = Popular::default();
    let mut candidates = Vec::new();
    let mut closures = Vec::new();
    for root in roots {
        let requirements = closure
            .page(&root.project)
            .and_then(|page| root_requirements(page, &root.project, targets, policy).ok())
            .unwrap_or_default();
        if requirements.is_empty() {
            popular.unresolved.push(root.project.clone());
            continue;
        }
        let closed = match closure.run(&requirements) {
            Outcome::Done(closed) => closed,
            need @ Outcome::Need { .. } => return Err(Lacking(need)),
        };
        let mut versions = BTreeMap::new();
        let mut own = Vec::new();
        for (project, set) in closed.selected() {
            let Some(page) = closure.page(&project) else {
                continue;
            };
            for version in set {
                let exact = closed.exact.contains(&(project.clone(), version.clone()));
                for file in
                    fitting_files(page, &project, &version, targets, exact).unwrap_or_default()
                {
                    own.push(item(&file.url, file.size.unwrap_or(0)));
                }
                versions.insert((project.clone(), version), exact);
            }
        }
        candidates.push(Candidate {
            score: root.score,
            items: own,
        });
        closures.push((root.project.clone(), versions));
    }
    let chosen = greedy(&sizes, &mandatory, &candidates, budget);
    for index in chosen.taken {
        let (project, versions) = &closures[index];
        popular.taken.push(project.clone());
        popular
            .closures
            .insert(project.clone(), versions.keys().cloned().collect());
        for (key, exact) in versions {
            let known = popular.selected.entry(key.clone()).or_default();
            *known |= exact;
        }
    }
    popular.cut = chosen
        .cut
        .into_iter()
        .map(|index| closures[index].0.clone())
        .collect();
    popular.bytes = chosen.bytes;
    Ok(popular)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(text: &str) -> Version {
        text.parse().unwrap()
    }

    #[test]
    fn lines_follow_cargo_on_the_release_segment() {
        assert_eq!(Pypi::line(&version("2.32.5")), [2, 0, 0]);
        assert_eq!(Pypi::line(&version("0.14.1")), [0, 14, 0]);
        assert_eq!(Pypi::line(&version("0.0.7")), [0, 0, 7]);
        assert_eq!(Pypi::line(&version("2026.12.1")), [2026, 0, 0]);
        assert_eq!(Pypi::line(&version("1")), [1, 0, 0]);
    }

    #[test]
    fn exact_pins_and_matching_follow_pep_440() {
        let exact = |text: &str| Pypi::exact_pin(&text.parse().unwrap());
        assert_eq!(exact("==1.2"), Some(version("1.2")));
        assert_eq!(exact("==1.2.*"), None);
        assert_eq!(exact(">=1.2"), None);
        assert_eq!(exact("==1.2,<2"), None);
        let any = Specifiers::default();
        assert!(Pypi::req_matches(&any, &version("1.0")));
        assert!(!Pypi::req_matches(&any, &version("2.0rc1")));
        assert!(Pypi::req_matches(
            &">=2.0rc1".parse().unwrap(),
            &version("2.0rc1")
        ));
    }

    #[test]
    fn the_list_is_read_normalized_once_each() {
        let list = parse_top_list(
            r#"{"last_update":"2026-12-01 06:58:41","source":"ClickHouse","total_rows":3,
               "rows":[{"download_count":9,"project":"Typing_Extensions"},
                       {"download_count":5,"project":"six","new":1},
                       {"download_count":4,"project":"typing-extensions"}]}"#,
        )
        .unwrap();
        assert_eq!(list.last_update, "2026-12-01 06:58:41");
        assert_eq!(
            list.rows,
            [
                TopRow {
                    project: "typing-extensions".to_string(),
                    downloads: 9
                },
                TopRow {
                    project: "six".to_string(),
                    downloads: 5
                },
            ]
        );
        for bad in [
            "[]",
            r#"{"rows":[]}"#,
            r#"{"last_update":"x","rows":[{"project":"six"}]}"#,
            r#"{"last_update":"x","rows":[{"project":"-six-","download_count":1}]}"#,
        ] {
            assert!(parse_top_list(bad).is_err(), "{bad}");
        }
    }
}
