//! Sdists read and never run (H15) on recorded pages, metadata and sdists
//! (`tests/fixtures/h15-sdists-2026-12-22/README.md`): five projects that
//! publish only an sdist, closed for `CPython` 3.13 on this machine's Linux.
//! What the closure selects is what uv 0.13.9 installed and built with for
//! each, by its log; what it cannot read is a note.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use agm_src_pypi::{
    Closed, Closure, ExtrasPolicy, Outcome, Platform, Requirement, SdistFiles, Target, Version,
    parse_core_metadata, parse_simple_json, read_sdist,
};

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/h15-sdists-2026-12-22")
}

fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// This machine: `CPython` 3.13 on Debian 13 (glibc 2.41).
fn target() -> Target {
    Target::new("3.13", "manylinux_2_41_x86_64".parse::<Platform>().unwrap()).unwrap()
}

/// The recorded files of an sdist, by its file name.
fn sdist(filename: &str) -> Option<SdistFiles> {
    let at = dir().join("sdists").join(filename);
    at.is_dir().then(|| SdistFiles {
        pkg_info: read(&at.join("PKG-INFO")),
        pyproject: read(&at.join("pyproject.toml")),
        setup_cfg: read(&at.join("setup.cfg")),
        setup_py: read(&at.join("setup.py")),
    })
}

/// Close `pins` with no extras, feeding the recorded files. With
/// `AGM_H15_RECORD` set, what is not recorded is printed for the recorder
/// (`record.py`) instead of failing.
fn close(pins: &[Requirement]) -> Closed {
    let mut closure = Closure::new(
        &[target()],
        ExtrasPolicy {
            all: false,
            deny: BTreeSet::new(),
        },
    );
    for _ in 0..50 {
        let (pages, metadata, sdists) = match closure.run(pins) {
            Outcome::Done(closed) => return closed,
            Outcome::Need {
                pages,
                metadata,
                sdists,
            } => (pages, metadata, sdists),
        };
        let mut missing = Vec::new();
        for project in pages {
            match read(&dir().join("pages").join(format!("{project}.json"))) {
                Some(text) => closure.add_page(&project, parse_simple_json(&text).unwrap()),
                None => missing.push(format!("page {project}")),
            }
        }
        for needed in metadata {
            let sha256 = needed.sha256.expect("every page gives the hash");
            match read(&dir().join("metadata").join(&sha256)) {
                Some(text) => {
                    closure.add_metadata(&needed.url, parse_core_metadata(&text).unwrap());
                }
                None => missing.push(format!("metadata {} {sha256}", needed.url)),
            }
        }
        for needed in sdists {
            match sdist(&needed.filename) {
                Some(files) => closure.add_sdist(&needed.url, read_sdist(&files)),
                None => missing.push(format!("sdist {} {}", needed.url, needed.filename)),
            }
        }
        if !missing.is_empty() {
            if std::env::var_os("AGM_H15_RECORD").is_some() {
                println!("MISSING\n{}", missing.join("\n"));
            }
            panic!("not recorded: {missing:?}");
        }
    }
    panic!("the closure did not end");
}

/// uv's log for a pin: what it would install and what it built with.
fn uv(name: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let text = read(&dir().join("uv").join(format!("{name}.txt"))).unwrap();
    let mut installed = BTreeSet::new();
    let mut built = BTreeSet::new();
    for line in text.lines() {
        if let Some(package) = line.strip_prefix(" + ") {
            installed.insert(package.to_string());
        } else if let Some((_, packages)) = line.split_once("Installing build requirement") {
            let packages = packages.trim_start_matches('s').trim_start_matches(':');
            built.extend(
                packages
                    .split(',')
                    .map(|package| package.trim().to_string()),
            );
        }
    }
    (installed, built)
}

/// The closure's versions as `name==version`.
fn pins_of(closed: &Closed) -> BTreeSet<String> {
    closed
        .selected()
        .into_iter()
        .flat_map(|(project, versions)| {
            versions
                .into_iter()
                .map(move |version: Version| format!("{project}=={version}"))
        })
        .collect()
}

#[test]
fn an_sdist_brings_what_uv_installs_and_builds_with() {
    let mut notes = BTreeMap::new();
    for (pin, name) in [
        ("python-ldap==3.4.8", "python-ldap"),
        ("pgpy==0.6.0", "pgpy"),
        ("avro-python3==1.10.2", "avro-python3"),
        ("titlecase==2.4.1", "titlecase"),
        ("docopt==0.6.2", "docopt"),
    ] {
        let closed = close(&[pin.parse().unwrap()]);
        let (installed, built) = uv(name);
        let expected: BTreeSet<String> = installed.union(&built).cloned().collect();
        assert_eq!(pins_of(&closed), expected, "{pin}");
        notes.insert(name, closed.notes);
    }
    // Every dependency was stated statically: no note.
    for (name, notes) in &notes {
        assert!(notes.is_empty(), "{name}: {notes:?}");
    }
}

/// The H1 sample, read again (2026-12-22): the newest `.tar.gz` sdist of
/// each of the 300 most downloaded projects, under 3 MB, in
/// `AGM_SDIST_SAMPLE`, against `AGM_SDIST_REFERENCE`, what a reader
/// written apart in Python with `tomllib` and `configparser` found in
/// each by the same rules (the fixture's `README.md`).
#[test]
#[ignore = "needs AGM_SDIST_SAMPLE and AGM_SDIST_REFERENCE"]
fn a_sample_of_sdists_reads_as_the_reference_does() {
    let sample = PathBuf::from(std::env::var_os("AGM_SDIST_SAMPLE").expect("AGM_SDIST_SAMPLE"));
    let reference: BTreeMap<String, serde_json::Value> = serde_json::from_str(
        &read(Path::new(
            &std::env::var_os("AGM_SDIST_REFERENCE").expect("AGM_SDIST_REFERENCE"),
        ))
        .unwrap(),
    )
    .unwrap();
    let mut differ = Vec::new();
    let mut notes: BTreeMap<String, usize> = BTreeMap::new();
    let (mut static_deps, mut build_count) = (0, 0);
    for (filename, expected) in &reference {
        let file = std::fs::File::open(sample.join(filename)).unwrap();
        let read = match agm_src_pypi::sdist_files(filename, file) {
            Ok(files) => read_sdist(&files),
            Err(error) => {
                differ.push(format!("{filename}: {error}"));
                continue;
            }
        };
        // In any order: `configparser` keeps a section's keys in the file's
        // order, `agm` sorts them.
        let sorted = |mut list: Vec<String>| {
            list.sort();
            list
        };
        let deps = read
            .metadata
            .as_ref()
            .map(|metadata| sorted(metadata.requires_dist.clone()));
        let expected_deps: Option<Vec<String>> =
            serde_json::from_value::<Option<Vec<String>>>(expected["deps"].clone())
                .unwrap()
                .map(sorted);
        let expected_build: Vec<String> =
            serde_json::from_value(expected["build"].clone()).unwrap();
        if deps != expected_deps || read.build != expected_build {
            differ.push(format!(
                "{filename}: deps {deps:?} build {:?}, the reference deps {expected_deps:?} build {expected_build:?}",
                read.build
            ));
        }
        static_deps += usize::from(deps.is_some());
        build_count += read.build.len();
        for note in read.notes {
            // The kind of note, without what it names.
            let kind: String = note
                .split([':', '('])
                .next()
                .unwrap_or_default()
                .to_string();
            *notes.entry(kind).or_default() += 1;
        }
    }
    println!(
        "{} sdists, {static_deps} with static dependencies, {build_count} build requirements; notes {notes:#?}",
        reference.len()
    );
    assert!(differ.is_empty(), "{}", differ.join("\n"));
}
