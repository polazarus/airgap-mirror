//! uv's build list and a release's sums as upstream published them on
//! 2026-12-21 (`tests/fixtures/uv-0.14.0/README.md`, `docs/refs/uv.md` §2).

use agm_src_uv::{parse_download_metadata, parse_sha256sums};

fn fixture(name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/uv-0.14.0/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"))
}

#[test]
fn the_list_holds_builds_of_three_kinds_and_hosts() {
    let builds = parse_download_metadata(&fixture("download-metadata-cut.json")).unwrap();
    assert_eq!(builds.len(), 9);
    let names: Vec<&str> = builds.iter().map(|build| build.name.as_str()).collect();
    assert!(names.contains(&"pypy") && names.contains(&"graalpy"));
    let hosts: std::collections::BTreeSet<&str> = builds
        .iter()
        .map(|build| build.url.split('/').nth(2).unwrap())
        .collect();
    assert_eq!(
        hosts.into_iter().collect::<Vec<_>>(),
        ["downloads.python.org", "github.com"]
    );
    let free = builds
        .iter()
        .find(|build| build.variant.as_deref() == Some("freethreaded"))
        .unwrap();
    assert_eq!((free.minor, free.patch), (14, 11));
    let v2 = builds
        .iter()
        .find(|build| build.arch_variant.is_some())
        .unwrap();
    assert_eq!(v2.arch_variant.as_deref(), Some("v2"));
    assert_eq!(
        builds.iter().filter(|build| build.sha256.is_none()).count(),
        1
    );
}

#[test]
fn the_release_sums_agree_with_the_list() {
    let builds = parse_download_metadata(&fixture("download-metadata-cut.json")).unwrap();
    let sums = parse_sha256sums(&fixture("SHA256SUMS-20261215-cut")).unwrap();
    assert_eq!(sums.len(), 6);
    for build in builds
        .iter()
        .filter(|build| build.build == "20261215" && build.name == "cpython")
    {
        // The list's URL escapes the `+` of the file name.
        let file = build.url.rsplit('/').next().unwrap().replace("%2B", "+");
        assert_eq!(sums.get(&file), build.sha256.as_ref(), "{file}");
    }
}

/// What a repository of `CPython` 3.12 and 3.14t on `x86_64` Linux takes from
/// uv 0.14.0's list: the baseline glibc builds, not the `x86_64_v2` one,
/// the musl one or the other platforms', each at its decoded path.
#[test]
fn a_repository_takes_the_baseline_builds_of_its_triples() {
    let builds = parse_download_metadata(&fixture("download-metadata-cut.json")).unwrap();
    let pythons = ["3.12".parse().unwrap(), "3.14t".parse().unwrap()];
    let selected =
        agm_src_uv::select_builds(&builds, &pythons, &["x86_64-unknown-linux-gnu".to_string()]);
    assert_eq!(selected.notes, Vec::<String>::new());
    let paths: Vec<String> = selected
        .builds
        .iter()
        .map(|build| agm_src_uv::leaf_path(&build.url).unwrap())
        .collect();
    assert_eq!(
        paths,
        [
            "github.com/astral-sh/python-build-standalone/releases/download/20261215/cpython-3.12.16+20261215-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz",
            "github.com/astral-sh/python-build-standalone/releases/download/20261215/cpython-3.14.11+20261215-x86_64-unknown-linux-gnu-freethreaded-install_only_stripped.tar.gz",
        ]
    );
}
