//! H4: a `pypi` repository synced from a real `uv.lock` against a loopback
//! `PyPI` serving real pages and files
//! (`crates/agm-src-pypi/tests/fixtures/h4-lock-2026-12-22/README.md`).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use agm_online::dir::Online;

use super::{CONFIG_FILE, SYNC_TIME, Upstream, sync};

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("crates/agm-src-pypi/tests/fixtures/h4-lock-2026-12-22")
}

/// The upstream's files at their served paths, as `served.txt` lists them.
fn pypi_upstream() -> Vec<(String, Vec<u8>)> {
    let dir = fixture_dir().join("upstream");
    fs::read_to_string(dir.join("served.txt"))
        .unwrap()
        .lines()
        .map(|line| {
            let (path, file) = line.split_once(' ').unwrap();
            (path.to_string(), fs::read(dir.join(file)).unwrap())
        })
        .collect()
}

/// The paths of a selection's leaves.
fn leaf_paths(online: &Online) -> BTreeSet<String> {
    let text = fs::read_to_string(online.selection_path("pypi")).unwrap();
    let selection: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(selection["agm"], "pypi-selection/1");
    selection["leaves"]
        .as_array()
        .unwrap()
        .iter()
        .map(|leaf| leaf["path"].as_str().unwrap().to_string())
        .collect()
}

/// Replace `from` by `to` in the file served at `path`.
fn edit(files: &mut [(String, Vec<u8>)], path: &str, from: &str, to: &str) {
    let (_, bytes) = files.iter_mut().find(|(at, _)| at == path).unwrap();
    let text = String::from_utf8(bytes.clone()).unwrap();
    assert!(text.contains(from), "{path}: {from}");
    *bytes = text.replace(from, to).into_bytes();
}

#[test]
fn a_pypi_sync_fetches_what_a_lockfile_needs_then_only_changed_pages() {
    let dir = agm_testutil::TestDir::new("e2e-pypi");
    let online_dir = dir.join("online");
    fs::create_dir_all(online_dir.join("inputs")).unwrap();
    fs::copy(
        fixture_dir().join("uv.lock"),
        online_dir.join("inputs/uv.lock"),
    )
    .unwrap();
    // This machine, where `uv sync --frozen` ran, and an Apple Silicon Mac.
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.pypi]\nkind = \"pypi\"\n\
         targets = [{ python = [\"3.13\"], platform = [\"manylinux_2_41_x86_64\"] },\n\
                    { python = [\"3.12\"], platform = [\"macosx_14_0_arm64\"] }]\n\
         requirements = [\"inputs/*.lock\"]\n",
    )
    .unwrap();
    let mut files = pypi_upstream();
    let upstream = Upstream::start_paths(&dir, 1, &files);
    let online = Online::open(&online_dir).unwrap();
    let time = SYNC_TIME.parse().unwrap();

    let report = sync(&online, time, &upstream.fetcher()).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    // The root, two pages, two JSON API pages, five files, three
    // `.metadata` files: everything the upstream serves.
    assert_eq!((report.fetched, report.unchanged), (13, 0), "{report:?}");
    // The leaves are every file served but the root, which is an online
    // input: colorama, for Windows only, is not there, and the wheels of
    // other targets are not either.
    let expected: BTreeSet<String> = files
        .iter()
        .map(|(path, _)| path.clone())
        .filter(|path| path != "pypi.org/simple/")
        .collect();
    assert_eq!(leaf_paths(&online), expected);
    // What `uv sync --frozen` downloaded on this machine is among them.
    let downloads = fs::read_to_string(fixture_dir().join("uv-sync-downloads.txt")).unwrap();
    for url in downloads.lines() {
        assert!(
            expected.contains(url.trim_start_matches("https://")),
            "{url}"
        );
    }
    // Planning waits for H6.
    let lines = agm_online::release::plan(&online, "2026-12-08T00:00:00Z").unwrap();
    assert!(lines[0].contains("synced only"), "{lines:?}");

    // Nothing changed: the root is asked and is the same, no page is asked,
    // and the files are in the store by their hashes.
    let report = sync(&online, time, &upstream.fetcher()).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!((report.fetched, report.unchanged), (0, 1), "{report:?}");
    let before = fs::read(online.selection_path("pypi")).unwrap();
    drop(upstream);

    // six changed: a new serial in the root and on its page. Its page is
    // fetched, its JSON API page asked and the same; markupsafe's are not
    // asked.
    edit(&mut files, "pypi.org/simple/", "26356948", "26356949");
    edit(&mut files, "pypi.org/simple/six/", "26356948", "26356949");
    let upstream = Upstream::start_paths(&dir, 2, &files);
    let report = sync(&online, time, &upstream.fetcher()).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!((report.fetched, report.unchanged), (2, 1), "{report:?}");
    assert_ne!(fs::read(online.selection_path("pypi")).unwrap(), before);
    assert_eq!(leaf_paths(&online), expected);
    let kept = fs::read(online.selection_path("pypi")).unwrap();
    drop(upstream);

    // A page that no longer lists a locked file fails the view, which
    // keeps its selection whole.
    edit(&mut files, "pypi.org/simple/", "26356949", "26356950");
    edit(
        &mut files,
        "pypi.org/simple/six/",
        "six-1.17.0-py2.py3-none-any.whl\"",
        "six-1.17.0-py2.py3-none-any.wheel\"",
    );
    let upstream = Upstream::start_paths(&dir, 3, &files);
    let report = sync(&online, time, &upstream.fetcher()).unwrap();
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert!(
        report.failed[0].contains("not on the page of six"),
        "{:?}",
        report.failed
    );
    assert!(
        report.failed[0].contains("previous selection stays"),
        "{:?}",
        report.failed
    );
    assert_eq!(fs::read(online.selection_path("pypi")).unwrap(), kept);
}

#[test]
fn a_pypi_sync_closes_its_pins_into_the_same_files() {
    // H5: pins with no lockfile; markupsafe and six depend on nothing, so
    // the closure takes what the lockfile names for the same targets.
    let dir = agm_testutil::TestDir::new("e2e-pypi-pins");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.pypi]\nkind = \"pypi\"\n\
         targets = [{ python = [\"3.13\"], platform = [\"manylinux_2_41_x86_64\"] },\n\
                    { python = [\"3.12\"], platform = [\"macosx_14_0_arm64\"] }]\n\
         pins = [\"markupsafe>=3\", \"six\"]\n",
    )
    .unwrap();
    let files = pypi_upstream();
    let upstream = Upstream::start_paths(&dir, 1, &files);
    let online = Online::open(&online_dir).unwrap();
    let time = SYNC_TIME.parse().unwrap();
    let report = sync(&online, time, &upstream.fetcher()).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!((report.fetched, report.unchanged), (13, 0), "{report:?}");
    let expected: BTreeSet<String> = files
        .iter()
        .map(|(path, _)| path.clone())
        .filter(|path| path != "pypi.org/simple/")
        .collect();
    assert_eq!(leaf_paths(&online), expected);
    // Again: the root alone is asked; pages and metadata are kept.
    let report = sync(&online, time, &upstream.fetcher()).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!((report.fetched, report.unchanged), (0, 1), "{report:?}");
}
