//! Sdists read and never run (H15, H19) on recorded pages, metadata and
//! sdists (`tests/fixtures/h15-sdists-2026-12-22/README.md`,
//! `tests/fixtures/h19-setup-py-2026-12-23/README.md`): projects that
//! publish only an sdist, closed for `CPython` 3.13 on this machine's Linux.
//! What the closure selects is what uv 0.13.9 installed and built with for
//! each, by its log; what it cannot read is a note.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use agm_src_pypi::{
    Closed, Closure, ExtrasPolicy, Outcome, Platform, Requirement, SdistFiles, Target, Version,
    parse_core_metadata, parse_simple_json, read_sdist,
};

/// H15's fixture: sdists that state their dependencies without `setup.py`.
const H15: &str = "h15-sdists-2026-12-22";
/// H19's: sdists whose `setup.py` states them.
const H19: &str = "h19-setup-py-2026-12-23";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// This machine: `CPython` 3.13 on Debian 13 (glibc 2.41).
fn target() -> Target {
    Target::new("3.13", "manylinux_2_41_x86_64".parse::<Platform>().unwrap()).unwrap()
}

/// The recorded files of an sdist, by its file name: every file of its
/// directory, at its path below it. Recording, with `AGM_SDIST_ARCHIVES`
/// naming where the recorder put the archives, one not recorded is read
/// from its archive in passes and the files kept written there.
fn sdist(dir: &Path, filename: &str) -> Option<SdistFiles> {
    fn walk(root: &Path, at: &Path, files: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(at).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, files);
            } else {
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string();
                files.insert(relative, read(&path).unwrap());
            }
        }
    }
    let at = dir.join("sdists").join(filename);
    if !at.is_dir()
        && let Some(archives) = std::env::var_os("AGM_SDIST_ARCHIVES")
    {
        let archive = Path::new(&archives).join(filename);
        if archive.is_file() {
            let mut kept = SdistFiles::default();
            agm_src_pypi::read_sdist_passes(filename, |wanted| {
                let files = agm_src_pypi::sdist_files(
                    filename,
                    std::fs::File::open(&archive).unwrap(),
                    wanted,
                );
                if let Ok(files) = &files {
                    kept = files.clone();
                }
                Ok::<_, std::convert::Infallible>(files)
            })
            .unwrap();
            for (path, text) in &kept.files {
                let to = at.join(path);
                std::fs::create_dir_all(to.parent().unwrap()).unwrap();
                std::fs::write(to, text).unwrap();
            }
        }
    }
    at.is_dir().then(|| {
        let mut files = BTreeMap::new();
        walk(&at, &at, &mut files);
        SdistFiles::whole(files)
    })
}

/// Close `pins` with no extras, feeding the recorded files. With
/// `AGM_SDIST_RECORD` set, what is not recorded is printed for the
/// recorder (`record.py`) instead of failing.
fn close(dir: &Path, pins: &[Requirement]) -> Closed {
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
            match read(&dir.join("pages").join(format!("{project}.json"))) {
                Some(text) => closure.add_page(&project, parse_simple_json(&text).unwrap()),
                None => missing.push(format!("page {project}")),
            }
        }
        for needed in metadata {
            let sha256 = needed.sha256.expect("every page gives the hash");
            match read(&dir.join("metadata").join(&sha256)) {
                Some(text) => {
                    closure.add_metadata(&needed.url, parse_core_metadata(&text).unwrap());
                }
                None => missing.push(format!("metadata {} {sha256}", needed.url)),
            }
        }
        for needed in sdists {
            match sdist(dir, &needed.filename) {
                Some(files) => closure.add_sdist(&needed.url, read_sdist(&files)),
                None => missing.push(format!("sdist {} {}", needed.url, needed.filename)),
            }
        }
        if !missing.is_empty() {
            if std::env::var_os("AGM_SDIST_RECORD").is_some() {
                println!("MISSING\n{}", missing.join("\n"));
            }
            panic!("not recorded: {missing:?}");
        }
    }
    panic!("the closure did not end");
}

/// uv's log for a pin: what it would install and what it built with.
fn uv(dir: &Path, name: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let text = read(&dir.join("uv").join(format!("{name}.txt"))).unwrap();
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
        let dir = fixture(H15);
        let closed = close(&dir, &[pin.parse().unwrap()]);
        let (installed, built) = uv(&dir, name);
        let expected: BTreeSet<String> = installed.union(&built).cloned().collect();
        assert_eq!(pins_of(&closed), expected, "{pin}");
        notes.insert(name, closed.notes);
    }
    // Every dependency was stated statically: no note.
    for (name, notes) in &notes {
        assert!(notes.is_empty(), "{name}: {notes:?}");
    }
}

#[test]
fn a_setup_py_brings_what_uv_installs_and_builds_with() {
    let dir = fixture(H19);
    for (pin, name, more) in [
        ("googlemaps==4.10.0", "googlemaps", &[][..]),
        ("hdfs==2.7.3", "hdfs", &[]),
        ("promise==2.3", "promise", &[]),
        ("protobuf3-to-dict==0.1.5", "protobuf3-to-dict", &[]),
        ("rouge-score==0.1.2", "rouge-score", &[]),
        ("kfp-server-api==2.18.3", "kfp-server-api", &[]),
        ("pytest-dependency==0.6.1", "pytest-dependency", &[]),
        // Both branches of a `try`: `Py3DNS` when `import DNS` works in
        // the build, `dnspython` when it does not, as in uv's build.
        ("dkimpy==1.1.8", "dkimpy", &["py3dns==4.0.2"]),
    ] {
        let closed = close(&dir, &[pin.parse().unwrap()]);
        let (installed, built) = uv(&dir, name);
        let mut expected: BTreeSet<String> = installed.union(&built).cloned().collect();
        expected.extend(more.iter().map(|more| (*more).to_string()));
        assert_eq!(pins_of(&closed), expected, "{pin}");
        assert!(closed.notes.is_empty(), "{name}: {:?}", closed.notes);
    }
}

/// The H1 sample, read again (2026-12-22, 2026-12-23): the newest `.tar.gz`
/// sdist of each of the 300 most downloaded projects, under 3 MB, in
/// `AGM_SDIST_SAMPLE`, against `AGM_SDIST_REFERENCE`, what a reader
/// written apart in Python with `tomllib` and `configparser` found in each
/// by H15's rules, and with `AGM_SETUP_PY_REFERENCE`, what Python's own
/// parser finds of `setup.py`'s `setup_requires` and `install_requires`
/// (the fixtures' `README.md`). Where H15's reference reads the
/// dependencies, `agm` reads the same; where it does not, `agm` may, from
/// `setup.py` or an in-tree backend; its build requirements are H15's and
/// maybe more. What the `ast` reference finds, `agm` finds too.
#[test]
#[ignore = "needs AGM_SDIST_SAMPLE and AGM_SDIST_REFERENCE"]
fn a_sample_of_sdists_reads_as_the_reference_does() {
    let sample = PathBuf::from(std::env::var_os("AGM_SDIST_SAMPLE").expect("AGM_SDIST_SAMPLE"));
    let json = |variable: &str| -> BTreeMap<String, serde_json::Value> {
        std::env::var_os(variable).map_or_else(BTreeMap::new, |path| {
            serde_json::from_str(&read(Path::new(&path)).unwrap()).unwrap()
        })
    };
    let reference = json("AGM_SDIST_REFERENCE");
    assert!(!reference.is_empty(), "AGM_SDIST_REFERENCE");
    let setup_py = json("AGM_SETUP_PY_REFERENCE");
    let mut differ = Vec::new();
    let mut notes: BTreeMap<String, usize> = BTreeMap::new();
    let (mut static_deps, mut more_deps, mut build_count) = (0, 0, 0);
    for (filename, expected) in &reference {
        let read = agm_src_pypi::read_sdist_passes(filename, |wanted| {
            let file = std::fs::File::open(sample.join(filename)).unwrap();
            Ok::<_, std::convert::Infallible>(agm_src_pypi::sdist_files(filename, file, wanted))
        })
        .unwrap();
        if let Some(note) = read
            .notes
            .iter()
            .find(|note| note.contains(" is not read: "))
        {
            differ.push(note.clone());
            continue;
        }
        differ.extend(against_h15(filename, &read, expected));
        if let Some(found) = setup_py.get(filename) {
            differ.extend(against_ast(filename, &read, found));
        }
        let expected_deps = !expected["deps"].is_null();
        static_deps += usize::from(expected_deps);
        more_deps += usize::from(!expected_deps && read.metadata.is_some());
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
        "{} sdists, {static_deps} with static dependencies and {more_deps} more read, \
         {build_count} build requirements; notes {notes:#?}",
        reference.len()
    );
    assert!(differ.is_empty(), "{}", differ.join("\n"));
}

/// A string without its spaces, to compare requirements.
fn squeezed(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// The differences from H15's reference: its dependencies, when it reads
/// them, in any order (`configparser` keeps a section's order, `agm` sorts),
/// and each of its build requirements.
fn against_h15(
    filename: &str,
    read: &agm_src_pypi::SdistRead,
    expected: &serde_json::Value,
) -> Option<String> {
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
    let expected_build: Vec<String> = serde_json::from_value(expected["build"].clone()).unwrap();
    let deps_differ = expected_deps.is_some() && deps != expected_deps;
    let build_lacks = expected_build
        .iter()
        .any(|requirement| !read.build.contains(requirement));
    (deps_differ || build_lacks).then(|| {
        format!(
            "{filename}: deps {deps:?} build {:?}, the reference deps {expected_deps:?} build {expected_build:?}",
            read.build
        )
    })
}

/// What `agm` lacks of what Python's `ast` finds in `setup.py`.
fn against_ast(
    filename: &str,
    read: &agm_src_pypi::SdistRead,
    found: &serde_json::Value,
) -> Vec<String> {
    let strings =
        |key: &str| -> Vec<String> { serde_json::from_value(found[key].clone()).unwrap() };
    let build: BTreeSet<String> = read.build.iter().map(|text| squeezed(text)).collect();
    let deps: BTreeSet<String> = read
        .metadata
        .iter()
        .flat_map(|metadata| metadata.requires_dist.iter().map(|text| squeezed(text)))
        .collect();
    let mut lacks = Vec::new();
    for requirement in strings("setup_requires") {
        if !build.contains(&squeezed(&requirement)) {
            lacks.push(format!(
                "{filename}: setup_requires {requirement:?} not in {:?}",
                read.build
            ));
        }
    }
    if found["static"] != serde_json::Value::Bool(true) {
        for requirement in strings("install_requires") {
            if !deps.contains(&squeezed(&requirement)) {
                lacks.push(format!(
                    "{filename}: install_requires {requirement:?} not in {:?}",
                    read.metadata
                        .as_ref()
                        .map(|metadata| &metadata.requires_dist)
                ));
            }
        }
    }
    lacks
}
