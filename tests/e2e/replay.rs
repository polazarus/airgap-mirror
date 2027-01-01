//! A sync recorded on a fetch host and replayed on a sign host writes the
//! same files (J2; DESIGN §11.3, "The study of split hosts"), for the kinds
//! whose fixtures are end to end: `pypi`, `cargo` by popularity, `uv`.

use agm_online::record::Outcome;
use agm_online::testing::assert_replays;

use super::github_release::Recorded;
use super::popularity::{Fake, dump, registry};
use super::*;

/// Two online directories, each made by `make` below its own directory.
fn two_hosts(dir: &Path, make: impl Fn(&Path) -> PathBuf) -> (Online, Online) {
    let fetch_host = make(&dir.join("fetch"));
    let sign_host = make(&dir.join("sign"));
    (
        Online::open(&fetch_host).unwrap(),
        Online::open(&sign_host).unwrap(),
    )
}

#[test]
fn a_pypi_sync_replays_from_its_record() {
    let dir = agm_testutil::TestDir::new("e2e-replay-pypi");
    let (fetch_host, sign_host) = two_hosts(&dir, super::pypi::lock_online);
    let upstream = Upstream::start_paths(&dir, 1, &super::pypi::pypi_upstream());
    let record = assert_replays(
        &fetch_host,
        &sign_host,
        &upstream.fetcher(),
        SYNC_TIME.parse().unwrap(),
    );
    assert!(
        record
            .requests()
            .keys()
            .any(|url| url.starts_with("https://pypi.org/simple/")),
        "{:?}",
        record.requests().keys()
    );
}

#[test]
fn a_cargo_popularity_sync_replays_with_the_lists_derived_from_the_dump() {
    let dir = agm_testutil::TestDir::new("e2e-replay-popularity");
    let (fetch_host, sign_host) = two_hosts(&dir, |at| {
        fs::create_dir_all(at).unwrap();
        fs::write(
            at.join(CONFIG_FILE),
            "[repository.crates-top]\nkind = \"cargo\"\nnames_refresh = \"1d\"\n\
             roots = [{ rank = \"recent\", top = 2 }]\nversions = { policy = \"latest\" }\n",
        )
        .unwrap();
        at.to_path_buf()
    });
    let fake = |name, size, downloads| Fake {
        name,
        versions: &["1.0.0"],
        size,
        downloads,
        yanked: &[],
    };
    let crates = [
        fake("alpha", 100, 300),
        fake("beta", 100, 200),
        fake("gamma", 100, 100),
    ];
    let upstream = Upstream::start_paths(&dir, 1, &registry(&crates, dump("2026-12-17", &crates)));
    let record = assert_replays(
        &fetch_host,
        &sign_host,
        &upstream.fetcher(),
        "2026-12-17T03:00:00Z".parse().unwrap(),
    );
    // The dump is not in the record; what cargo derived from it is.
    let derived: Vec<_> = record
        .requests()
        .values()
        .filter(|outcome| matches!(outcome, Outcome::CratesDump(dump) if dump.popularity.is_some()))
        .collect();
    assert_eq!(derived.len(), 1, "{:?}", record.requests().keys());
}

#[test]
fn a_uv_sync_replays_with_its_github_answers() {
    use super::uv::{API, ARCHIVE, BUILD, CONFIG, LIST_OLD, RELEASES, list_json, release_json};
    let dir = agm_testutil::TestDir::new("e2e-replay-uv");
    let (fetch_host, sign_host) = two_hosts(&dir, |at| {
        fs::create_dir_all(at).unwrap();
        fs::write(at.join(CONFIG_FILE), CONFIG).unwrap();
        at.to_path_buf()
    });
    let build = b"a python build".to_vec();
    let assets: Vec<(&str, &[u8])> = vec![
        (ARCHIVE, b"uv archive"),
        ("uv-x86_64-unknown-linux-gnu.tar.gz.sha256", b"sum"),
        ("uv-installer.sh", b"#!/bin/sh\n"),
        ("sha256.sum", b"sums"),
        ("dist-manifest.json", b"{}"),
    ];
    let mut recorded = BTreeMap::from([
        (API.to_string(), release_json(&assets)),
        (LIST_OLD.to_string(), list_json(&build)),
        (
            format!("https://github.com/{}", BUILD.replace('+', "%2B")),
            build,
        ),
    ]);
    for (name, bytes) in &assets {
        recorded.insert(format!("{RELEASES}/{name}"), bytes.to_vec());
    }
    let record = assert_replays(
        &fetch_host,
        &sign_host,
        &Engine::new(Recorded(recorded)).unwrap(),
        SYNC_TIME.parse().unwrap(),
    );
    assert!(matches!(
        record.requests().get(API),
        Some(Outcome::Response { status: 200, .. })
    ));
}
