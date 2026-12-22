//! A popularity view of recorded pages (H10): the real list of
//! 2026-12-01 cut to the 13 projects whose pages and metadata H5 recorded
//! (`tests/fixtures/h10-popular-2026-12-22/README.md`). Unbudgeted, it
//! selects what the closure of every root together selects; under a
//! budget it fits, and what it selects is closed: every dependency of a
//! selected version, on each target it installs on, is met by a selected
//! version that installs there.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use agm_plan::VersionPolicy;
use agm_src_pypi::{
    Closure, Environment, ExtrasPolicy, MetadataFile, Outcome, Platform, Popular, PopularRoot,
    Requirement, SimplePage, Target, Version, VersionOrUrl, WheelName, file_version, fitting_files,
    is_wheel, normalize_name, parse_core_metadata, parse_simple_json, parse_top_list, plan_popular,
    root_requirements,
};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// H5's targets.
fn targets() -> Vec<Target> {
    let target = |python: &str, platform: &str| {
        Target::new(python, platform.parse::<Platform>().unwrap()).unwrap()
    };
    vec![
        target("3.12", "manylinux_2_28_x86_64"),
        target("3.13", "macosx_14_0_arm64"),
        target("3.12", "win_amd64"),
    ]
}

fn roots() -> Vec<PopularRoot> {
    let list = parse_top_list(&read(
        &fixtures().join("h10-popular-2026-12-22/top-pypi-packages-cut.json"),
    ))
    .unwrap();
    assert_eq!(list.rows.len(), 13);
    list.rows
        .into_iter()
        .map(|row| PopularRoot {
            project: row.project,
            score: row.downloads + 1,
        })
        .collect()
}

/// Every root's page, then the closure of every root together, fed the
/// recorded files until it is done, as the sync does.
fn closure(roots: &[PopularRoot], policy: VersionPolicy) -> Closure {
    let h5 = fixtures().join("h5-closure-2026-12-22");
    let mut closure = Closure::new(&targets(), ExtrasPolicy::default());
    let page = |project: &str| -> SimplePage {
        parse_simple_json(&read(&h5.join("pages").join(format!("{project}.json")))).unwrap()
    };
    let mut requirements = Vec::new();
    for root in roots {
        let found = page(&root.project);
        requirements.extend(root_requirements(&found, &root.project, &targets(), policy).unwrap());
        closure.add_page(&root.project, found);
    }
    for _ in 0..50 {
        match closure.run(&requirements) {
            Outcome::Done(_) => return closure,
            Outcome::Need {
                pages,
                metadata,
                sdists,
            } => {
                // Every version here has a wheel each target installs.
                assert!(sdists.is_empty(), "{sdists:?}");
                for project in pages {
                    closure.add_page(&project, page(&project));
                }
                for needed in metadata {
                    let text = read(&h5.join("metadata").join(needed.sha256.unwrap()));
                    closure.add_metadata(&needed.url, parse_core_metadata(&text).unwrap());
                }
            }
        }
    }
    panic!("the closure did not end");
}

/// The bytes of the files the selection carries, counted once.
fn bytes(closure: &Closure, popular: &Popular) -> u64 {
    let mut files = BTreeMap::new();
    for ((project, version), exact) in &popular.selected {
        let page = closure.page(project).unwrap();
        for file in fitting_files(page, project, version, &targets(), *exact).unwrap() {
            files.insert(file.url.clone(), file.size.unwrap());
        }
    }
    files.values().sum()
}

/// Whether a version has a file the target installs: a wheel of its tags
/// or an sdist, with a `requires-python` its Python meets.
fn installs_on(page: &SimplePage, project: &str, version: &Version, target: &Target) -> bool {
    let python: Version = format!("{}.{}.0", target.python.0, target.python.1)
        .parse()
        .unwrap();
    page.files.iter().any(|file| {
        file_version(&file.filename, project).as_ref() == Some(version)
            && file.requires_python.as_deref().is_none_or(|text| {
                text.parse::<agm_src_pypi::Specifiers>()
                    .is_ok_and(|specifiers| specifiers.contains(&python, Some(true)))
            })
            && (!is_wheel(&file.filename)
                || file
                    .filename
                    .parse::<WheelName>()
                    .is_ok_and(|wheel| target.installs(&wheel)))
    })
}

/// The dependencies of a selected version on a target, from the metadata
/// of a wheel it installs there, else of any wheel: those whose marker
/// holds with every extra it provides but the denied ones.
fn dependencies(
    closure: &Closure,
    project: &str,
    version: &Version,
    target: &Target,
) -> Vec<Requirement> {
    let h5 = fixtures().join("h5-closure-2026-12-22");
    let page = closure.page(project).unwrap();
    let wheels: Vec<_> = page
        .files
        .iter()
        .filter(|file| {
            is_wheel(&file.filename)
                && file_version(&file.filename, project).as_ref() == Some(version)
                && matches!(file.metadata, MetadataFile::Present(_))
        })
        .collect();
    let fitting = wheels.iter().find(|file| {
        file.filename
            .parse::<WheelName>()
            .is_ok_and(|wheel| target.installs(&wheel))
    });
    let Some(file) = fitting.or(wheels.first()) else {
        return Vec::new();
    };
    let MetadataFile::Present(Some(sha256)) = &file.metadata else {
        panic!("{}: no metadata hash", file.url);
    };
    let metadata = parse_core_metadata(&read(&h5.join("metadata").join(sha256))).unwrap();
    let deny = ExtrasPolicy::default().deny;
    let mut environment: Environment = target.environment();
    environment.extras = metadata
        .provides_extra
        .iter()
        .filter_map(|extra| normalize_name(extra).ok())
        .filter(|extra| !deny.contains(extra))
        .collect();
    metadata
        .requires_dist
        .iter()
        .map(|line| line.parse::<Requirement>().unwrap())
        .filter(|requirement| requirement.applies(&environment))
        .collect()
}

/// Every dependency of every selected version, on each target it installs
/// on, met by a selected version that installs there: what is missing.
fn unmet(closure: &Closure, popular: &Popular) -> BTreeSet<String> {
    let mut by_project: BTreeMap<&str, Vec<&Version>> = BTreeMap::new();
    for (project, version) in popular.selected.keys() {
        by_project.entry(project).or_default().push(version);
    }
    let mut missing = BTreeSet::new();
    for target in targets() {
        for (project, version) in popular.selected.keys() {
            let page = closure.page(project).unwrap();
            if !installs_on(page, project, version, &target) {
                continue;
            }
            for dependency in dependencies(closure, project, version, &target) {
                let name = normalize_name(&dependency.name).unwrap();
                let VersionOrUrl::Specifiers(specifiers) = &dependency.version_or_url else {
                    continue;
                };
                let met = by_project.get(name.as_str()).is_some_and(|versions| {
                    versions.iter().any(|candidate| {
                        specifiers.contains(candidate, Some(true))
                            && installs_on(closure.page(&name).unwrap(), &name, candidate, &target)
                    })
                });
                if !met {
                    missing.insert(format!("{project} {version}: {dependency} on {target:?}"));
                }
            }
        }
    }
    missing
}

#[test]
fn a_popularity_view_fits_its_budget_and_is_closed() {
    let roots = roots();
    let policy = VersionPolicy::Latest;
    let closure = closure(&roots, policy);

    // No budget: every root, and what the closure of all of them selects.
    let all = plan_popular(&closure, &targets(), &roots, policy, &[], None).unwrap();
    assert_eq!(all.taken.len(), 13, "{all:?}");
    assert!(all.cut.is_empty() && all.unresolved.is_empty());
    let mut together = Vec::new();
    for root in &roots {
        together.extend(
            root_requirements(
                closure.page(&root.project).unwrap(),
                &root.project,
                &targets(),
                policy,
            )
            .unwrap(),
        );
    }
    let Outcome::Done(closed) = closure.run(&together) else {
        panic!("closed above");
    };
    let selected: BTreeMap<String, BTreeSet<Version>> = {
        let mut map: BTreeMap<String, BTreeSet<Version>> = BTreeMap::new();
        for (project, version) in all.selected.keys() {
            map.entry(project.clone())
                .or_default()
                .insert(version.clone());
        }
        map
    };
    assert_eq!(selected, closed.selected());
    assert_eq!(all.bytes, bytes(&closure, &all));
    assert_eq!(unmet(&closure, &all), BTreeSet::new());

    // Half of it: some roots are cut, what is taken fits, and is closed.
    let budget = all.bytes / 2;
    let half = plan_popular(&closure, &targets(), &roots, policy, &[], Some(budget)).unwrap();
    assert!(!half.taken.is_empty() && !half.cut.is_empty(), "{half:?}");
    assert_eq!(half.taken.len() + half.cut.len(), 13);
    assert!(half.bytes <= budget, "{} > {budget}", half.bytes);
    assert_eq!(half.bytes, bytes(&closure, &half));
    assert_eq!(unmet(&closure, &half), BTreeSet::new());
    // A root taken has its own version selected.
    for project in &half.taken {
        assert!(
            half.selected.keys().any(|(name, _)| name == project),
            "{project}"
        );
    }

    // Mandatory files count against the budget and come first: with
    // `requests`'s files mandatory, its closure costs the rest only.
    let requests: Vec<(String, u64)> = {
        let page = closure.page("requests").unwrap();
        let (_, version) = all
            .selected
            .keys()
            .find(|(name, _)| name == "requests")
            .unwrap();
        fitting_files(page, "requests", version, &targets(), false)
            .unwrap()
            .into_iter()
            .map(|file| (file.url.clone(), file.size.unwrap()))
            .collect()
    };
    let paid: u64 = requests.iter().map(|(_, size)| size).sum();
    let with = plan_popular(
        &closure,
        &targets(),
        &roots,
        policy,
        &requests,
        Some(budget),
    )
    .unwrap();
    assert!(with.bytes <= budget);
    assert!(with.bytes >= paid);
}
