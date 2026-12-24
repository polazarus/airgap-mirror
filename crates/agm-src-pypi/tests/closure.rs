//! Pins closed over their dependencies (H5) on recorded pages and metadata
//! (`tests/fixtures/h5-closure-2026-12-22/README.md`): the closure holds
//! what `uv pip compile` resolves for each target, and is what the
//! recorder, written with `packaging` 26.4, selects by the same rule.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use agm_src_pypi::{
    Closed, Closure, ExtrasPolicy, Outcome, Platform, Requirement, Target, Version,
    parse_core_metadata, parse_simple_json,
};

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/h5-closure-2026-12-22")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The recorder's targets, by name.
fn targets() -> Vec<(&'static str, Target)> {
    let target = |python: &str, platform: &str| {
        Target::new(python, platform.parse::<Platform>().unwrap()).unwrap()
    };
    vec![
        (
            "cp312-manylinux_2_28_x86_64",
            target("3.12", "manylinux_2_28_x86_64"),
        ),
        (
            "cp313-macosx_14_0_arm64",
            target("3.13", "macosx_14_0_arm64"),
        ),
        ("cp312-win_amd64", target("3.12", "win_amd64")),
    ]
}

/// Run the closure to its end, feeding it the recorded files; how many
/// runs it took.
fn close(roots: &[Requirement], targets: &[Target], extras: ExtrasPolicy) -> (Closed, usize) {
    let mut closure = Closure::new(targets, extras);
    for runs in 1..50 {
        match closure.run(roots) {
            Outcome::Done(closed) => return (closed, runs),
            Outcome::Need {
                pages,
                metadata,
                sdists,
            } => {
                // Every version here has a wheel each target installs.
                assert!(sdists.is_empty(), "{sdists:?}");
                for project in pages {
                    let path = dir().join("pages").join(format!("{project}.json"));
                    if path.exists() {
                        closure.add_page(&project, parse_simple_json(&read(&path)).unwrap());
                    } else {
                        closure.add_absent(&project);
                    }
                }
                for needed in metadata {
                    let sha256 = needed.sha256.expect("every page gives the hash");
                    let text = read(&dir().join("metadata").join(&sha256));
                    closure.add_metadata(&needed.url, parse_core_metadata(&text).unwrap());
                }
            }
        }
    }
    panic!("the closure did not end");
}

fn pins() -> Vec<Requirement> {
    let expected: serde_json::Value =
        serde_json::from_str(&read(&dir().join("expected.json"))).unwrap();
    expected["pins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pin| pin.as_str().unwrap().parse().unwrap())
        .collect()
}

#[test]
fn a_closure_holds_what_uv_resolves_and_what_the_recorder_selects() {
    let expected: serde_json::Value =
        serde_json::from_str(&read(&dir().join("expected.json"))).unwrap();
    let deny: BTreeSet<String> = expected["deny"]
        .as_array()
        .unwrap()
        .iter()
        .map(|extra| extra.as_str().unwrap().to_string())
        .collect();
    assert_eq!(deny, ExtrasPolicy::default().deny);
    let named = targets();
    let targets: Vec<Target> = named.iter().map(|(_, target)| *target).collect();
    let (closed, runs) = close(&pins(), &targets, ExtrasPolicy::default());
    assert!(closed.notes.is_empty(), "{:?}", closed.notes);
    assert!(runs > 2, "pages, then metadata, then their dependencies");
    for ((name, _), selected) in named.iter().zip(&closed.per_target) {
        let recorded: BTreeMap<String, BTreeSet<Version>> =
            serde_json::from_value::<BTreeMap<String, Vec<String>>>(
                expected["targets"][name]["selected"].clone(),
            )
            .unwrap()
            .into_iter()
            .map(|(project, versions)| {
                (
                    project,
                    versions.iter().map(|v| v.parse().unwrap()).collect(),
                )
            })
            .collect();
        assert_eq!(selected, &recorded, "{name}");
        for line in read(&dir().join(format!("uv-{name}.txt"))).lines() {
            let (project, version) = line.split_once("==").unwrap();
            let version: Version = version.parse().unwrap();
            assert!(
                selected
                    .get(project)
                    .is_some_and(|versions| versions.contains(&version)),
                "{name}: uv's {line}"
            );
        }
    }
    // Extras bring in what uv leaves out: PySocks, chardet, h2, brotli.
    let all = closed.selected();
    for project in ["pysocks", "chardet", "h2", "brotli"] {
        assert!(all.contains_key(project), "{project}");
    }
}

#[test]
fn without_extras_the_closure_is_what_uv_resolves() {
    let named = targets();
    let targets: Vec<Target> = named.iter().map(|(_, target)| *target).collect();
    let none = ExtrasPolicy {
        all: false,
        deny: BTreeSet::new(),
    };
    let (closed, _) = close(&pins(), &targets, none);
    for ((name, _), selected) in named.iter().zip(&closed.per_target) {
        let uv: BTreeMap<String, BTreeSet<Version>> = read(&dir().join(format!("uv-{name}.txt")))
            .lines()
            .map(|line| {
                let (project, version) = line.split_once("==").unwrap();
                (
                    project.to_string(),
                    BTreeSet::from([version.parse().unwrap()]),
                )
            })
            .collect();
        assert_eq!(selected, &uv, "{name}");
    }
    // An extra named by a requirement is followed even when denied.
    let mut deny = ExtrasPolicy::default();
    deny.deny.insert("socks".to_string());
    let roots: Vec<Requirement> = vec!["requests[socks]>=2.31".parse().unwrap()];
    let (closed, _) = close(&roots, &targets[..1], deny);
    assert!(closed.selected().contains_key("pysocks"));
}

#[test]
fn what_cannot_be_followed_is_a_note() {
    let named = targets();
    let roots: Vec<Requirement> = vec![
        "requests<2".parse().unwrap(),
        "not-on-pypi>=1".parse().unwrap(),
        "click>=8.1; sys_platform == 'cygwin'".parse().unwrap(),
    ];
    let (closed, _) = close(&roots, &[named[0].1], ExtrasPolicy::default());
    assert!(closed.selected().is_empty());
    let notes: Vec<&str> = closed.notes.iter().map(String::as_str).collect();
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(
        notes[0].starts_with("not-on-pypi: not a project of PyPI"),
        "{notes:?}"
    );
    assert!(
        notes[1].starts_with("requests<2: no version fits"),
        "{notes:?}"
    );
}

/// A page of `project` with these files: name and whether it has
/// `.metadata`; every file `1.0`, no requirement on Python.
fn page_of(project: &str, files: &[(&str, bool)]) -> agm_src_pypi::SimplePage {
    let files: Vec<String> = files
        .iter()
        .map(|(filename, metadata)| {
            let metadata = if *metadata {
                format!("{{\"sha256\":\"{}\"}}", "a".repeat(64))
            } else {
                "false".to_string()
            };
            format!(
                "{{\"core-metadata\":{metadata},\"filename\":\"{filename}\",\
                 \"hashes\":{{\"sha256\":\"{}\"}},\"size\":1,\
                 \"url\":\"https://files.pythonhosted.org/packages/{filename}\",\"yanked\":false}}",
                "b".repeat(64)
            )
        })
        .collect();
    let text = format!(
        "{{\"files\":[{}],\"meta\":{{\"api-version\":\"1.1\"}},\"name\":\"{project}\",\"versions\":[\"1.0\"]}}",
        files.join(",")
    );
    parse_simple_json(&text).unwrap()
}

/// H20: a wheel whose page names no `.metadata` gives no dependencies;
/// another wheel of the version that has one does, whatever its tags.
#[test]
fn a_wheel_without_metadata_takes_another_wheels() {
    let target = targets()[0].1;
    let mut closure = Closure::new(&[target], ExtrasPolicy::default());
    closure.add_page(
        "demo",
        page_of(
            "demo",
            &[
                ("demo-1.0-cp312-cp312-manylinux_2_28_x86_64.whl", false),
                ("demo-1.0-cp312-cp312-win_amd64.whl", true),
            ],
        ),
    );
    closure.add_page("dep", page_of("dep", &[("dep-1.0-py3-none-any.whl", true)]));
    let roots: Vec<Requirement> = vec!["demo".parse().unwrap()];
    let Outcome::Need { metadata, .. } = closure.run(&roots) else {
        panic!("the closure needs the metadata");
    };
    let urls: Vec<&str> = metadata.iter().map(|needed| needed.url.as_str()).collect();
    assert_eq!(
        urls,
        ["https://files.pythonhosted.org/packages/demo-1.0-cp312-cp312-win_amd64.whl.metadata"]
    );
    let text = "Metadata-Version: 2.1\nName: demo\nVersion: 1.0\nRequires-Dist: dep\n";
    closure.add_metadata(urls[0], parse_core_metadata(text).unwrap());
    let dep = "Metadata-Version: 2.1\nName: dep\nVersion: 1.0\n";
    closure.add_metadata(
        "https://files.pythonhosted.org/packages/dep-1.0-py3-none-any.whl.metadata",
        parse_core_metadata(dep).unwrap(),
    );
    let Outcome::Done(closed) = closure.run(&roots) else {
        panic!("the closure ends");
    };
    let selected: Vec<String> = closed.selected().into_keys().collect();
    assert_eq!(selected, ["demo", "dep"]);
    assert!(closed.notes.is_empty(), "{:?}", closed.notes);
}

/// H20: a version with no wheel metadata and no sdist is selected, and
/// its dependencies, unknown, are a note.
#[test]
fn a_version_without_any_metadata_is_a_note() {
    let target = targets()[0].1;
    let mut closure = Closure::new(&[target], ExtrasPolicy::default());
    closure.add_page(
        "demo",
        page_of("demo", &[("demo-1.0-py3-none-any.whl", false)]),
    );
    let roots: Vec<Requirement> = vec!["demo".parse().unwrap()];
    let Outcome::Done(closed) = closure.run(&roots) else {
        panic!("nothing more to read");
    };
    assert!(closed.selected().contains_key("demo"));
    let notes: Vec<&str> = closed.notes.iter().map(String::as_str).collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].starts_with("demo 1.0: no wheel metadata and no sdist"),
        "{notes:?}"
    );
}
