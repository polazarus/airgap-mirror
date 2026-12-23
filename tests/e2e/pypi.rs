//! H4–H6: a `pypi` repository synced from a real `uv.lock` against a
//! loopback `PyPI` serving real pages and files
//! (`crates/agm-src-pypi/tests/fixtures/h4-lock-2026-12-22/README.md`),
//! its pins closed, and its snapshot exchanged.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use agm_core::root::{Kind, Root};
use agm_core::store::Hash;
use agm_import::ImportStore;
use agm_online::dir::Online;
use agm_online::release::{ExportKind, export, plan};

use super::serving::overlay_files;
use super::{CONFIG_FILE, SYNC_TIME, Upstream, copy_dir, get_host, import, sync};

/// The configuration of the lockfile tests: this machine, where `uv sync
/// --frozen` ran, and an Apple Silicon Mac.
const LOCK_CONFIG: &str = "[repository.pypi]\nkind = \"pypi\"\n\
    targets = [{ python = [\"3.13\"], platform = [\"manylinux_2_41_x86_64\"] },\n\
               { python = [\"3.12\"], platform = [\"macosx_14_0_arm64\"] }]\n\
    requirements = [\"inputs/*.lock\"]\n";

/// An online directory with the fixture's `uv.lock` and [`LOCK_CONFIG`].
pub(super) fn lock_online(dir: &Path) -> PathBuf {
    let online_dir = dir.join("online");
    fs::create_dir_all(online_dir.join("inputs")).unwrap();
    fs::copy(
        fixture_dir().join("uv.lock"),
        online_dir.join("inputs/uv.lock"),
    )
    .unwrap();
    fs::write(online_dir.join(CONFIG_FILE), LOCK_CONFIG).unwrap();
    online_dir
}

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("crates/agm-src-pypi/tests/fixtures/h4-lock-2026-12-22")
}

/// The upstream's files at their served paths, as `served.txt` lists them.
pub(super) fn pypi_upstream() -> Vec<(String, Vec<u8>)> {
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
    let online_dir = lock_online(&dir);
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

/// A site subscribed to the `pypi` repository.
pub(super) fn pypi_site(dir: &Path, name: &str) -> PathBuf {
    let site = dir.join(name);
    agm_site::site::init(&site, name).unwrap();
    agm_site::testing::trust(&site);
    ImportStore::open(&site)
        .unwrap()
        .set_structural_missing("pypi", &[])
        .unwrap();
    site
}

#[test]
fn a_pypi_snapshot_crosses_whole_and_with_a_hole() {
    // H6: the snapshot is the selection's leaves and the name list; pages
    // are structural, files and `.metadata` files payload.
    let dir = agm_testutil::TestDir::new("e2e-pypi-exchange");
    let online_dir = lock_online(&dir);
    let files = pypi_upstream();
    let upstream = Upstream::start_paths(&dir, 1, &files);
    let online = Online::open(&online_dir).unwrap();
    let report = sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    let lines = plan(&online, SYNC_TIME).unwrap();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("pypi: #1 "), "{lines:?}");
    let root = online
        .store
        .snapshots("pypi")
        .unwrap()
        .unwrap()
        .latest()
        .unwrap()
        .root;
    let bytes = online.store.get(&root).unwrap().unwrap();
    let document = Root::from_cjson(std::str::from_utf8(&bytes).unwrap()).unwrap();
    assert_eq!(document.kind, Kind::Pypi);
    let contents = overlay_files(&online.store, document.tree);

    // Every leaf of the selection at its path, with the upstream's bytes,
    // and the name list; the root is an online input only.
    let upstream_files: BTreeMap<&str, &[u8]> = files
        .iter()
        .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
        .collect();
    let mut paths = BTreeSet::new();
    for (path, bytes) in &contents {
        let served = path.strip_suffix('.').unwrap_or(path);
        paths.insert(served.to_string());
        if served != "pypi.org/.agm-names" {
            assert_eq!(upstream_files[served], bytes.as_slice(), "{path}");
        }
    }
    let mut expected = leaf_paths(&online);
    expected.insert("pypi.org/.agm-names".to_string());
    assert_eq!(paths, expected);
    let names = String::from_utf8(contents["pypi.org/.agm-names"].clone()).unwrap();
    let names: Vec<&str> = names.lines().collect();
    assert!(names.is_sorted() && names.contains(&"markupsafe") && names.contains(&"six"));
    // Normalized (PEP 503): lower case, runs of `-_.` one `-`.
    assert!(names.iter().all(|name| {
        name.bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            && !name.contains("--")
    }));

    let built = export(&online, &ExportKind::Seed, &dir.join("seed"), SYNC_TIME, 0).unwrap();
    assert_eq!(built.len(), 1);
    let declared = agm_export::declared_structural(&online.store, root).unwrap();
    let mut payload = BTreeSet::new();
    for (path, bytes) in &contents {
        let structural = path.starts_with("pypi.org/");
        assert_eq!(declared.contains(&Hash::of(bytes)), structural, "{path}");
        if !structural {
            payload.insert(Hash::of(bytes));
        }
    }
    // Five files and three `.metadata` files, two of which are the same
    // bytes: markupsafe's wheels for both targets.
    assert_eq!(payload.len(), 7);
    agm_site::testing::sign(&built[0].path);

    let wheel = contents
        .keys()
        .find(|path| path.contains("/six-1.17.0-py2.py3-none-any.whl"))
        .unwrap()
        .clone();
    let (host, name) = wheel.split_once('/').unwrap();
    let whole = pypi_site(&dir, "whole");
    import(&built[0].path, &whole);
    let state = ImportStore::open(&whole)
        .unwrap()
        .state("pypi")
        .unwrap()
        .unwrap();
    assert_eq!(state.live, Some(root));
    assert!(state.missing.is_empty(), "{:?}", state.missing);
    assert_eq!(get_host(&whole, host, name).unwrap(), contents[&wheel]);

    // Without its payload the snapshot still goes live, every file a hole.
    let stripped = dir
        .join("stripped")
        .join(built[0].path.file_name().unwrap());
    copy_dir(&built[0].path, &stripped);
    fs::remove_dir_all(stripped.join("payload")).unwrap();
    let holed = pypi_site(&dir, "holed");
    import(&stripped, &holed);
    let state = ImportStore::open(&holed)
        .unwrap()
        .state("pypi")
        .unwrap()
        .unwrap();
    assert_eq!(state.live, Some(root));
    assert_eq!(
        state.missing.iter().copied().collect::<BTreeSet<_>>(),
        payload
    );
    let error = get_host(&holed, host, name).unwrap_err();
    assert!(error.to_string().contains("410"), "{error}");

    // `verify --online` fetches a lost file again from the selection.
    let lost = Hash::of(&contents[&wheel]);
    online.store.remove(&lost).unwrap();
    let scrub = agm_online::verify::verify(&online, &upstream.fetcher()).unwrap();
    assert!(scrub.ok(), "{:?}", scrub.problems);
    assert_eq!(scrub.repaired, [lost]);
    assert!(online.store.contains(&lost).unwrap());
}

#[test]
fn a_pypi_popularity_view_takes_what_fits_its_budget() {
    // H10: the list ranks markupsafe first, but its three files for the
    // two targets (115,313 bytes) do not fit 60,000 bytes; six's two
    // (45,081) do.
    let dir = agm_testutil::TestDir::new("e2e-pypi-popular");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.pypi]\nkind = \"pypi\"\n\
         targets = [{ python = [\"3.13\"], platform = [\"manylinux_2_41_x86_64\"] },\n\
                    { python = [\"3.12\"], platform = [\"macosx_14_0_arm64\"] }]\n\
         roots = [{ rank = \"recent\", top = 3 }]\n\
         versions = { policy = \"latest\" }\n\
         exclude = [\"types-*\"]\n\
         budget = \"60000B\"\n",
    )
    .unwrap();
    let mut files = pypi_upstream();
    files.push((
        "hugovk.dev/top-pypi-packages/top-pypi-packages.min.json".to_string(),
        br#"{"last_update":"2026-12-01 06:58:41","rows":[
            {"download_count":1000,"project":"MarkupSafe"},
            {"download_count":900,"project":"types-six"},
            {"download_count":10,"project":"six"},
            {"download_count":5,"project":"not-on-pypi"}]}"#
            .to_vec(),
    ));
    let upstream = Upstream::start_paths(&dir, 1, &files);
    let online = Online::open(&online_dir).unwrap();
    let time = SYNC_TIME.parse().unwrap();
    let report = sync(&online, time, &upstream.fetcher()).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    let notes = report.notes.join("\n");
    assert!(
        notes.contains("2 roots, 1 excluded, 0 not on PyPI"),
        "{notes}"
    );
    assert!(
        notes.contains("1 roots taken, 1 cut by the budget (markupsafe)"),
        "{notes}"
    );
    assert!(
        notes.contains("45081 bytes of files of a budget of 60000"),
        "{notes}"
    );
    let leaves = leaf_paths(&online);
    let named = |name: &str| leaves.iter().filter(|path| path.contains(name)).count();
    // six's files, its metadata and pages; of markupsafe, cut, only the
    // metadata files its closure read (H17).
    assert!(leaves.contains("pypi.org/simple/six/"), "{leaves:?}");
    assert_eq!(named("/six-1.17.0"), 3, "{leaves:?}");
    let markupsafe: Vec<&String> = leaves
        .iter()
        .filter(|path| path.contains("/markupsafe-"))
        .collect();
    assert!(
        markupsafe.iter().all(|path| {
            Path::new(path.as_str())
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("metadata"))
        }),
        "{markupsafe:?}"
    );
    // The list is an online input, beside the root.
    let text = fs::read_to_string(online.selection_path("pypi")).unwrap();
    let selection: serde_json::Value = serde_json::from_str(&text).unwrap();
    let inputs: Vec<&str> = selection["online_inputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|input| input["url"].as_str().unwrap())
        .collect();
    assert_eq!(
        inputs,
        [
            "https://pypi.org/simple/?format=application/vnd.pypi.simple.v1+json",
            "https://hugovk.dev/top-pypi-packages/top-pypi-packages.min.json"
        ]
    );
}

/// A `.tar.gz` sdist of these files, below `<top>/`.
fn sdist(top: &str, files: &[(&str, &str)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    for (name, text) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(0);
        header.set_cksum();
        builder
            .append_data(&mut header, format!("{top}/{name}"), text.as_bytes())
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// H5's upstream with `demo` 1.0 added, which publishes only `archive`,
/// an sdist whose dependency is markupsafe.
fn sdist_upstream(archive: Vec<u8>) -> Vec<(String, Vec<u8>)> {
    let sha256 = Hash::of(&archive).to_hex();
    let url_path = "files.pythonhosted.org/packages/de/mo/demo-1.0.tar.gz";
    let mut files = pypi_upstream();
    edit(
        &mut files,
        "pypi.org/simple/",
        r#""projects":["#,
        r#""projects":[{"_last-serial":7,"name":"demo"},"#,
    );
    let file = serde_json::json!({
        "core-metadata": false, "filename": "demo-1.0.tar.gz",
        "hashes": {"sha256": sha256}, "requires-python": null, "size": archive.len(),
        "upload-time": "2026-12-22T00:00:00Z", "url": format!("https://{url_path}"), "yanked": false,
    });
    let page = serde_json::json!({
        "files": [file], "meta": {"_last-serial": 7, "api-version": "1.4"}, "name": "demo",
        "project-status": {"status": "active"}, "versions": ["1.0"],
    });
    files.push((
        "pypi.org/simple/demo/".to_string(),
        page.to_string().into_bytes(),
    ));
    let release = {
        let (_, six) = files
            .iter()
            .find(|(path, _)| path == "pypi.org/pypi/six/1.17.0/json")
            .unwrap();
        let mut release: serde_json::Value = serde_json::from_slice(six).unwrap();
        release["info"]["name"] = "demo".into();
        release["info"]["version"] = "1.0".into();
        release["info"]["requires_dist"] = serde_json::json!(["markupsafe>=3"]);
        let mut sdist_url = release["urls"]
            .as_array()
            .unwrap()
            .iter()
            .find(|url| url["packagetype"] == "sdist")
            .unwrap()
            .clone();
        sdist_url["filename"] = "demo-1.0.tar.gz".into();
        sdist_url["url"] = format!("https://{url_path}").into();
        sdist_url["digests"]["sha256"] = sha256.clone().into();
        sdist_url["size"] = archive.len().into();
        release["urls"] = serde_json::json!([sdist_url]);
        release.to_string().into_bytes()
    };
    files.push(("pypi.org/pypi/demo/1.0/json".to_string(), release));
    files.push((url_path.to_string(), archive));
    files
}

/// Sync `demo`'s sdist for two targets: it brings markupsafe, and six to
/// build with, which every target needs, as no wheel of it fits any; then
/// again, reading the sdist from the store and fetching nothing.
fn sync_demo_sdist(name: &str, archive: Vec<u8>) {
    let dir = agm_testutil::TestDir::new(name);
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.pypi]\nkind = \"pypi\"\n\
         targets = [{ python = [\"3.13\"], platform = [\"manylinux_2_41_x86_64\"] },\n\
                    { python = [\"3.12\"], platform = [\"macosx_14_0_arm64\"] }]\n\
         pins = [\"demo\"]\n",
    )
    .unwrap();
    let files = sdist_upstream(archive);
    let upstream = Upstream::start_paths(&dir, 1, &files);
    let online = Online::open(&online_dir).unwrap();
    let time = SYNC_TIME.parse().unwrap();
    let report = sync(&online, time, &upstream.fetcher()).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert!(
        !report.notes.iter().any(|note| note.contains("demo")),
        "{:?}",
        report.notes
    );
    // demo's page, JSON API page and sdist; everything of six and
    // markupsafe the H4 lockfile takes for the same targets.
    let expected: BTreeSet<String> = files
        .iter()
        .map(|(path, _)| path.clone())
        .filter(|path| path != "pypi.org/simple/")
        .collect();
    assert_eq!(leaf_paths(&online), expected);
    // Again: the sdist is read from the store, nothing is fetched.
    let report = sync(&online, time, &upstream.fetcher()).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!((report.fetched, report.unchanged), (0, 1), "{report:?}");
}

#[test]
fn a_pypi_sync_reads_an_sdist_and_follows_what_it_declares() {
    // H15: `demo`'s `[project]` depends on markupsafe, and its build on six.
    let archive = sdist(
        "demo-1.0",
        &[
            (
                "PKG-INFO",
                "Metadata-Version: 2.1\nName: demo\nVersion: 1.0\n",
            ),
            (
                "pyproject.toml",
                "[build-system]\nrequires = [\"six\"]\nbuild-backend = \"poetry.core.masonry.api\"\n\
                 [project]\nname = \"demo\"\nversion = \"1.0\"\ndependencies = [\"markupsafe>=3\"]\n",
            ),
        ],
    );
    sync_demo_sdist("e2e-pypi-sdist", archive);
}

#[test]
fn a_pypi_sync_reads_a_setup_py_and_the_files_it_names() {
    // H19: `demo`'s setup.py reads its dependencies from requirements.txt
    // and its build requirements from a module beside it, files a first
    // pass over the archive does not keep: a second pass, from the store,
    // reads them.
    let archive = sdist(
        "demo-1.0",
        &[
            (
                "PKG-INFO",
                "Metadata-Version: 2.1\nName: demo\nVersion: 1.0\n",
            ),
            (
                "setup.py",
                "from setuptools import setup\nfrom demo_build import BUILD\n\
                 with open('requirements.txt') as f:\n    requires = [line.strip() for line in f]\n\
                 setup(name='demo', install_requires=requires, setup_requires=BUILD)\n",
            ),
            ("demo_build.py", "BUILD = ['six']\n"),
            ("requirements.txt", "# what demo needs\nmarkupsafe>=3\n"),
        ],
    );
    sync_demo_sdist("e2e-pypi-setup-py", archive);
}
