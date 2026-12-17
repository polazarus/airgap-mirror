//! The phase 1a end-to-end test (DESIGN §11.3): one online directory, two
//! offline stores and a third that joins by a seed, exchanging weekly
//! releases through the commands' own functions, against an HTTPS upstream.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agm_core::build::{SnapshotFile, SnapshotSpec, build_snapshot};
use agm_core::root::{Kind, Root};
use agm_core::store::{Hash, Store};
use agm_core::tree::{EntryKind, Node};
use agm_import::ImportStore;
use agm_serve::http::RequestLog;
use agm_serve::server::CertResolver;
use agm_serve::{Lookup, Response, TreeView};
use agm_src_http::{FetchSpec, fetch};

use agm_fetch::{Engine, HttpFetcher};
use agm_online::config::CONFIG_FILE;
use agm_online::dir::Online;
use agm_online::release::{ExportKind, export, plan};
use agm_online::sync::sync;

mod apt_clients;

/// The time every sync in these tests runs at (A7's refresh window is
/// measured against it).
const SYNC_TIME: &str = "2026-12-07T00:00:00Z";

const HOST: &str = "files.test";

/// The upstream: an `agm-serve` server with its own CA, serving `files`
/// at `files.test`, on a runtime of its own.
struct Upstream {
    #[allow(dead_code, reason = "owned so that the server keeps running")]
    runtime: tokio::runtime::Runtime,
    address: SocketAddr,
    ca_file: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

/// Logs nothing: the upstream's misses are of no interest.
struct NoLog;

impl RequestLog for NoLog {
    fn wish(&self, _: &str, _: &str) {}
    fn blocked(&self, _: &str, _: &str, _: agm_serve::http::Blocked) {}
}

impl Upstream {
    fn start(dir: &Path, generation: u64, files: &[(&str, Vec<u8>)]) -> Self {
        let files: Vec<(String, Vec<u8>)> = files
            .iter()
            .map(|(name, bytes)| (format!("{HOST}/{name}"), bytes.clone()))
            .collect();
        Self::start_paths(dir, generation, &files)
    }

    /// An upstream serving files at the given snapshot paths, which start
    /// with the host they are served from: a `cargo` sync asks
    /// `index.crates.io` and `static.crates.io` (A5).
    fn start_paths(dir: &Path, generation: u64, files: &[(String, Vec<u8>)]) -> Self {
        let store_dir = dir.join(format!("upstream-{generation}"));
        let store = Arc::new(Store::open(&store_dir).unwrap());
        let files = files
            .iter()
            .map(|(path, bytes)| SnapshotFile {
                path: path.clone(),
                hash: store.insert(&Hash::of(bytes), bytes).unwrap(),
                size: bytes.len() as u64,
            })
            .collect();
        let root = build_snapshot(
            &store,
            &SnapshotSpec {
                repository: "upstream".to_string(),
                kind: Kind::Http,
                seq: 1,
                created: "2026-12-01T00:00:00Z".to_string(),
                upstream_point: "test".to_string(),
                parent: None,
                files,
                view: None,
            },
        )
        .unwrap();
        let view: Arc<dyn Lookup> = Arc::new(TreeView::open(Arc::clone(&store), root).unwrap());
        let ca = agm_pki::Ca::generate("upstream test CA", 30, None).unwrap();
        let ca_file = dir.join("upstream-ca.pem");
        fs::write(&ca_file, ca.certificate_pem()).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let address = listener.local_addr().unwrap();
        let task = runtime.spawn(async move {
            let _ = agm_serve::server::serve(
                listener,
                Arc::new(CertResolver::new(ca, 30)),
                view,
                Arc::new(NoLog),
            )
            .await;
        });
        Self {
            runtime,
            address,
            ca_file,
            task,
        }
    }

    fn fetcher(&self) -> Engine<HttpFetcher> {
        Engine::new(HttpFetcher::new(Some(&self.ca_file), Some(self.address)).unwrap()).unwrap()
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A file large enough to live under `objects/` and stream in chunks.
fn big(seed: u8) -> Vec<u8> {
    (0..200_000_u32)
        .map(|index| (index % 251) as u8 ^ seed)
        .collect()
}

/// An offline site: initialised, trusting the test signer, subscribed.
fn site(dir: &Path, name: &str) -> PathBuf {
    let site = dir.join(name);
    crate::site::init(&site, name).unwrap();
    crate::test_signing::trust(&site);
    ImportStore::open(&site)
        .unwrap()
        .set_structural_missing("misc", &[])
        .unwrap();
    site
}

/// Export the next weekly release, sign it and return the volume.
fn release(online: &Online, dir: &Path, n: u32, time: &str) -> PathBuf {
    let built = export(
        online,
        &ExportKind::Channel("weekly".to_string()),
        &dir.join(format!("media-{n}")),
        time,
        0,
    )
    .unwrap();
    assert_eq!(built.len(), 1);
    crate::test_signing::sign(&built[0].path);
    built[0].path.clone()
}

fn seq(site: &Path) -> u64 {
    ImportStore::open(site)
        .unwrap()
        .state("misc")
        .unwrap()
        .map_or(0, |state| state.seq)
}

fn import(volume: &Path, site: &Path) {
    let report = crate::import::run(volume, site, true).unwrap();
    assert!(report.ok(), "{:?}", report.notes);
}

#[test]
fn weekly_releases_reach_two_sites_and_a_seeded_one() {
    let dir = std::env::temp_dir().join(format!("agm-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!(
            "[repository.misc]\nkind = \"http\"\nurls = [\"https://{HOST}/a.txt\", \"https://{HOST}/big.bin\"]\n\n\
             [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n"
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let site_a = site(&dir, "a");
    let site_b = site(&dir, "b");

    // Week 1: both sites import release 1.
    let upstream = Upstream::start(&dir, 1, &[("a.txt", b"one".to_vec()), ("big.bin", big(0))]);
    let report = sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    assert_eq!(
        (report.fetched, report.failed.len()),
        (2, 0),
        "{:?}",
        report.failed
    );
    drop(upstream);
    let lines = plan(&online, "2026-12-07T00:00:00Z").unwrap();
    assert!(lines[0].starts_with("misc: #1 "), "{lines:?}");
    assert_eq!(
        plan(&online, "2026-12-07T00:00:01Z").unwrap(),
        vec!["misc: unchanged at #1".to_string()]
    );
    let week1 = release(&online, &dir, 1, "2026-12-07T00:00:00Z");
    import(&week1, &site_a);
    import(&week1, &site_b);
    assert_eq!((seq(&site_a), seq(&site_b)), (1, 1));
    // Nothing changed: no release.
    assert!(
        export(
            &online,
            &ExportKind::Channel("weekly".to_string()),
            &dir.join("none"),
            "2026-12-07T00:00:02Z",
            0
        )
        .is_err()
    );

    // Week 2: only `a.txt` changes; site B misses the release.
    let upstream = Upstream::start(&dir, 2, &[("a.txt", b"two".to_vec()), ("big.bin", big(0))]);
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(&online, "2026-12-14T00:00:00Z").unwrap();
    let week2 = release(&online, &dir, 2, "2026-12-14T00:00:00Z");
    import(&week2, &site_a);
    assert_eq!(seq(&site_a), 2);

    // Week 3: `a.txt` changes again; release 3 has bases #1 and #2, so B
    // goes from #1 to #3 directly.
    let upstream = Upstream::start(
        &dir,
        3,
        &[("a.txt", b"three".to_vec()), ("big.bin", big(0))],
    );
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(&online, "2026-12-21T00:00:00Z").unwrap();
    let week3 = release(&online, &dir, 3, "2026-12-21T00:00:00Z");
    let manifest = fs::read_to_string(week3.join(crate::VOLUME_FILE)).unwrap();
    let volume = agm_core::volume::Volume::from_cjson(&manifest).unwrap();
    let transition = &volume.transitions[0];
    assert_eq!(
        transition
            .bases
            .iter()
            .map(|base| base.map(|base| base.seq))
            .collect::<Vec<_>>(),
        vec![Some(1), Some(2)]
    );
    // `keep` holds #3 and the fallback #2, and a site at #1 lacks #2's
    // `a.txt`, so both versions travel (protocol §5.1); `big.bin`, which
    // every base has, does not.
    let carried: std::collections::BTreeSet<Hash> =
        transition.files.iter().map(|file| file.sha256).collect();
    assert_eq!(
        carried,
        [Hash::of(b"two"), Hash::of(b"three")].into_iter().collect()
    );
    import(&week3, &site_a);
    import(&week3, &site_b);
    assert_eq!((seq(&site_a), seq(&site_b)), (3, 3));

    // A seed brings a new site straight to #3.
    let seed = export(
        &online,
        &ExportKind::Seed,
        &dir.join("media-seed"),
        "2026-12-21T00:00:00Z",
        0,
    )
    .unwrap();
    crate::test_signing::sign(&seed[0].path);
    let site_c = site(&dir, "c");
    import(&seed[0].path, &site_c);
    assert_eq!(seq(&site_c), 3);

    serve_and_fetch(&site_b);

    let _ = fs::remove_dir_all(&dir);
}

/// Site C: the volumes of two releases in one `agm import`, backwards;
/// returns the site. Site D: the same with a digest, which names one
/// volume, so nothing is imported.
fn import_backwards(dir: &Path, week1: &[PathBuf], week2: &[PathBuf]) -> PathBuf {
    let backwards: Vec<PathBuf> = week1.iter().chain(week2).rev().cloned().collect();
    let volumes = backwards.as_slice();
    let site_c = site(dir, "c");
    assert_eq!(
        crate::run_import(
            volumes,
            &site_c,
            true,
            jiff::SignedDuration::from_hours(24),
            None
        ),
        std::process::ExitCode::SUCCESS
    );
    assert_eq!(seq(&site_c), 2);
    // A digest names one volume: with several, nothing is imported.
    let site_d = site(dir, "d");
    assert_eq!(
        crate::run_import(
            volumes,
            &site_d,
            true,
            jiff::SignedDuration::from_hours(24),
            Some("6AVP5-YA34C-KY7AK-V6NGQ")
        ),
        std::process::ExitCode::FAILURE
    );
    assert_eq!(seq(&site_d), 0);
    site_c
}

#[test]
fn a_release_split_across_volumes_applies_in_any_order() {
    let dir = std::env::temp_dir().join(format!("agm-e2e-split-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!(
            "[repository.misc]\nkind = \"http\"\n\
             urls = [\"https://{HOST}/a.txt\", \"https://{HOST}/one.bin\", \"https://{HOST}/two.bin\"]\n\n\
             [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n"
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let weekly = ExportKind::Channel("weekly".to_string());
    let release = |n: u32, files: &[(&str, Vec<u8>)], time: &str, size: u64| {
        let upstream = Upstream::start(&dir, u64::from(n), files);
        let report = sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        drop(upstream);
        plan(&online, time).unwrap();
        let built = export(
            &online,
            &weekly,
            &dir.join(format!("media-{n}")),
            time,
            size,
        )
        .unwrap();
        built
            .iter()
            .map(|volume| {
                crate::test_signing::sign(&volume.path);
                volume.path.clone()
            })
            .collect::<Vec<_>>()
    };

    // Release 1 is two 200 kB files on volumes of 300 kB: it travels as
    // carries, with the transition beside the last one.
    let week1 = release(
        1,
        &[
            ("a.txt", b"one".to_vec()),
            ("one.bin", big(1)),
            ("two.bin", big(2)),
        ],
        "2026-12-07T00:00:00Z",
        300_000,
    );
    assert_eq!(week1.len(), 2, "{week1:?}");
    // The history records a split transition whole: its files are the
    // release's, not the pieces that travel (check C5).
    let history = online.store.history("misc").unwrap().unwrap();
    assert_eq!(history.transitions.len(), 1);
    let recorded = &history.transitions[0];
    for name in ["-a.txt", "-one.bin", "-two.bin"] {
        assert!(
            recorded.files.iter().any(|file| file.path.ends_with(name)),
            "{name}: {:?}",
            recorded.files
        );
    }
    // Release 2 changes `a.txt` only, and fits in one volume.
    let week2 = release(
        2,
        &[
            ("a.txt", b"two".to_vec()),
            ("one.bin", big(1)),
            ("two.bin", big(2)),
        ],
        "2026-12-14T00:00:00Z",
        300_000,
    );
    assert_eq!(week2.len(), 1, "{week2:?}");

    // Site A: in order.
    let site_a = site(&dir, "a");
    let report = crate::import::run(&week1[0], &site_a, true).unwrap();
    assert!(
        report.lines.iter().all(|line| line.ends_with(" carried")),
        "{report:?}"
    );
    assert_eq!(seq(&site_a), 0);
    import(&week1[1], &site_a);
    import(&week2[0], &site_a);
    assert_eq!(seq(&site_a), 2);

    // Site B: release 2 first, then the volumes of release 1 backwards.
    let site_b = site(&dir, "b");
    let report = crate::import::run(&week2[0], &site_b, true).unwrap();
    assert_eq!(report.waiting, 1, "{report:?}");
    let report = crate::import::run(&week1[1], &site_b, true).unwrap();
    assert_eq!((report.applied, report.waiting), (0, 1), "{report:?}");
    // The last piece: release 1 applies with its carries, then release 2
    // from staging, in one run.
    let report = crate::import::run(&week1[0], &site_b, true).unwrap();
    assert!(report.ok(), "{:?}", report.notes);
    assert_eq!(report.applied, 2, "{report:?}");
    assert_eq!(seq(&site_b), 2);

    let site_c = import_backwards(&dir, &week1, &week2);

    for site in [&site_a, &site_b, &site_c] {
        let store = ImportStore::open(site).unwrap();
        let state = store.state("misc").unwrap().unwrap();
        assert!(state.missing.is_empty(), "{:?}", state.missing);
        for bytes in [big(1), big(2), b"two".to_vec()] {
            assert!(store.store().contains(&Hash::of(&bytes)).unwrap());
        }
        // Every staged manifest is spent and forgotten.
        assert_eq!(store.staged_volumes().unwrap(), Vec::new());
    }
    let _ = fs::remove_dir_all(&dir);
}

/// Serve what `site` imported over HTTPS, fetch both files back, and check
/// that a miss lands on the wishlist.
fn serve_and_fetch(site_b: &Path) {
    // The names a resolver must point at the mirror (DESIGN §5.2).
    let (hosts, skipped) = crate::site::dns(
        site_b,
        agm_serve::dns::DnsFormat::Hosts,
        "10.0.0.5".parse().unwrap(),
    )
    .unwrap();
    assert!(hosts.ends_with(&format!("10.0.0.5\t{HOST}\n")), "{hosts}");
    assert_eq!(skipped, Vec::<String>::new());
    let (view, resolver, names) = crate::site::open_site(site_b).unwrap();
    assert_eq!(names, vec!["misc".to_string()]);
    let log = crate::site::FileLog::open(site_b, view.hosts().unwrap(), true).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = runtime.spawn(agm_serve::server::serve(
        listener,
        Arc::new(resolver),
        Arc::new(view),
        Arc::new(log),
    ));
    let client = Engine::new(
        HttpFetcher::new(
            Some(&site_b.join(crate::site::CA_DIR).join("ca.pem")),
            Some(address),
        )
        .unwrap(),
    )
    .unwrap();
    for (name, expected) in [("a.txt", b"three".to_vec()), ("big.bin", big(0))] {
        let mut body = Vec::new();
        let spec = FetchSpec {
            url: format!("https://{HOST}/{name}"),
            etag: None,
            last_modified: None,
            expected_sha256: Some(Hash::of(&expected)),
            range_from: 0,
            if_range: None,
        };
        client
            .block_on(fetch(client.fetcher(), &spec, &mut body))
            .unwrap();
        assert_eq!(body, expected, "{name}");
    }
    // A resumed download continues from the offset it asks for.
    let whole = big(0);
    let held = &whole[..1000];
    let spec = FetchSpec {
        url: format!("https://{HOST}/big.bin"),
        etag: None,
        last_modified: None,
        expected_sha256: Some(Hash::of(&whole)),
        range_from: 1000,
        if_range: None,
    };
    let mut body = held.to_vec();
    let resumed = client
        .block_on(agm_src_http::fetch_resumable(
            client.fetcher(),
            &spec,
            held,
            &mut body,
            |_| Ok(()),
        ))
        .unwrap();
    assert_eq!(
        (resumed.headers.status, resumed.headers.range_start),
        (206, Some(1000))
    );
    assert_eq!(body, whole);
    let spec = FetchSpec {
        url: format!("https://{HOST}/missing.txt"),
        etag: None,
        last_modified: None,
        expected_sha256: None,
        range_from: 0,
        if_range: None,
    };
    let error = client
        .block_on(fetch(client.fetcher(), &spec, &mut Vec::new()))
        .unwrap_err();
    assert_eq!(error, agm_src_http::FetchError::Status { status: 404 });
    server.abort();
    let wishes =
        fs::read_to_string(site_b.join(crate::site::LOGS_DIR).join("wishlist.log")).unwrap();
    assert_eq!(wishes, format!("https://{HOST}/missing.txt\n"));
}

/// Copy the directory `from` to `to`, as a second copy of a medium.
fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Every regular file below `dir`, sorted.
fn files_below(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(files_below(&path));
        } else {
            files.push(path);
        }
    }
    files.sort();
    files
}

/// Serve `site` for one request of `https://files.test/<name>`: the body,
/// or the fetch error.
fn get(site: &Path, name: &str) -> Result<Vec<u8>, agm_src_http::FetchError> {
    let (view, resolver, _) = crate::site::open_site(site).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let address = listener.local_addr().unwrap();
    runtime.spawn(agm_serve::server::serve(
        listener,
        Arc::new(resolver),
        Arc::new(view),
        Arc::new(NoLog),
    ));
    let client = HttpFetcher::new(
        Some(&site.join(crate::site::CA_DIR).join("ca.pem")),
        Some(address),
    )
    .unwrap();
    let spec = FetchSpec {
        url: format!("https://{HOST}/{name}"),
        etag: None,
        last_modified: None,
        expected_sha256: None,
        range_from: 0,
        if_range: None,
    };
    let mut body = Vec::new();
    let result = runtime
        .block_on(fetch(&client, &spec, &mut body))
        .map(|_| body);
    // Dropping the runtime stops the server and closes the store.
    drop(runtime);
    result
}

fn missing(site: &Path) -> usize {
    ImportStore::open(site)
        .unwrap()
        .state("misc")
        .unwrap()
        .map_or(0, |state| state.missing.len())
}

#[test]
fn holes_late_copies_replays_and_a_resumed_export() {
    let dir = std::env::temp_dir().join(format!("agm-e2e-holes-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!(
            "[repository.misc]\nkind = \"http\"\nurls = [\"https://{HOST}/a.txt\", \"https://{HOST}/big.bin\"]\n\n\
             [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n"
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let upstream = Upstream::start(&dir, 1, &[("a.txt", b"one".to_vec()), ("big.bin", big(0))]);
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(&online, "2026-12-07T00:00:00Z").unwrap();

    // An export straight to a directory, interrupted after its archives:
    // no manifest, and the release not recorded. The re-run writes what is
    // missing and leaves the complete archives alone (protocol §5.5).
    let week1 = release(&online, &dir, 1, "2026-12-07T00:00:00Z");
    for name in [crate::VOLUME_FILE, crate::SIGNATURE_FILE, "README.txt"] {
        let _ = fs::remove_file(week1.join(name));
    }
    let archives: Vec<PathBuf> = files_below(&week1);
    assert!(archives.len() >= 2, "{archives:?}");
    let (lost, kept) = archives.split_last().unwrap();
    fs::remove_file(lost).unwrap();
    let before: Vec<_> = kept
        .iter()
        .map(|path| fs::metadata(path).unwrap().modified().unwrap())
        .collect();
    let mut releases = online.releases("weekly").unwrap();
    releases.releases.pop();
    online.save_releases(&releases).unwrap();
    let again = release(&online, &dir, 1, "2026-12-07T00:00:00Z");
    assert_eq!(
        again, week1,
        "the same release resumes in the same directory"
    );
    let after: Vec<_> = kept
        .iter()
        .map(|path| fs::metadata(path).unwrap().modified().unwrap())
        .collect();
    assert_eq!(before, after, "a complete archive was rewritten");
    assert!(lost.is_file() && week1.join(crate::VOLUME_FILE).is_file());
    assert_eq!(online.releases("weekly").unwrap().releases.len(), 1);

    // A copy of the medium that lost its payload: the files become holes,
    // served `410` (protocol §6.1).
    let damaged = dir.join("damaged").join(week1.file_name().unwrap());
    copy_dir(&week1, &damaged);
    for path in files_below(&damaged) {
        if path.to_string_lossy().contains("/payload/") {
            fs::remove_file(path).unwrap();
        }
    }
    let site_a = site(&dir, "a");
    import(&damaged, &site_a);
    assert_eq!((seq(&site_a), missing(&site_a)), (1, 2));
    static_tree_answers_as_serve(&site_a, &dir.join("static-a"));
    assert_eq!(
        get(&site_a, "a.txt"),
        Err(agm_src_http::FetchError::Status { status: 410 })
    );

    // The intact copy, imported late, fills the holes.
    import(&week1, &site_a);
    assert_eq!((seq(&site_a), missing(&site_a)), (1, 0));
    // A second generation, sharing the pool with the first.
    static_tree_answers_as_serve(&site_a, &dir.join("static-a"));
    static_generations_are_switched_and_pruned(&site_a, &dir.join("static-a"));
    assert_eq!(get(&site_a, "a.txt").unwrap(), b"one");
    assert_eq!(get(&site_a, "big.bin").unwrap(), big(0));

    // Release 2; then release 1 again, replayed: it is ignored and the
    // site stays at #2.
    let upstream = Upstream::start(&dir, 2, &[("a.txt", b"two".to_vec()), ("big.bin", big(0))]);
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(&online, "2026-12-14T00:00:00Z").unwrap();
    let week2 = release(&online, &dir, 2, "2026-12-14T00:00:00Z");
    import(&week2, &site_a);
    assert_eq!(seq(&site_a), 2);
    let report = crate::import::run(&week1, &site_a, true).unwrap();
    assert!(report.ok(), "{:?}", report.notes);
    assert!(
        report.lines.iter().all(|line| line.ends_with(" ignored")),
        "{:?}",
        report.lines
    );
    assert_eq!(seq(&site_a), 2);
    assert_eq!(get(&site_a, "a.txt").unwrap(), b"two");

    let _ = fs::remove_dir_all(&dir);
}

/// Export the next weekly release and return the volume, unsigned.
fn release_unsigned(online: &Online, dir: &Path, n: u32, time: &str) -> PathBuf {
    let built = export(
        online,
        &ExportKind::Channel("weekly".to_string()),
        &dir.join(format!("media-{n}")),
        time,
        0,
    )
    .unwrap();
    built[0].path.clone()
}

/// A new release of `a.txt` with `body`, planned at `time`.
fn new_upstream(online: &Online, dir: &Path, generation: u64, body: &[u8], time: &str) {
    let upstream = Upstream::start(dir, generation, &[("a.txt", body.to_vec())]);
    sync(online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(online, time).unwrap();
}

#[test]
fn a_key_rotation_travels_in_volumes() {
    use agm_sign::{Action, Policy, Statement};

    let dir = std::env::temp_dir().join(format!("agm-e2e-rotation-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!(
            "[repository.misc]\nkind = \"http\"\nurls = [\"https://{HOST}/a.txt\"]\n\n\
             [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n"
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let old = crate::test_signing::key();
    let new = agm_sign::SigningKey::generate("New <new@example.org>").unwrap();
    let site_a = site(&dir, "a");
    let site_b = site(&dir, "b");
    let epoch = |site: &Path| crate::read_trust(site).unwrap().epoch();

    // Epoch 1, signed by the old key: trust the new one. Release 1 carries
    // it, and is still signed by the old key.
    let mut add = Statement::new(0, Action::Add);
    add.cert = Some(new.certificate_armored().unwrap());
    agm_online::statements::add(&online_dir, add).unwrap();
    agm_online::statements::sign(&online_dir, 1, old).unwrap();
    new_upstream(&online, &dir, 1, b"one", "2026-12-07T00:00:00Z");
    let week1 = release_unsigned(&online, &dir, 1, "2026-12-07T00:00:00Z");
    crate::test_signing::sign_with(&week1, old);
    import(&week1, &site_a);
    assert_eq!(epoch(&site_a), 1);

    // Epoch 2, signed by the new key: revoke the old one. Release 2 is
    // signed by the new key only.
    let mut revoke = Statement::new(0, Action::Revoke);
    revoke.cert = Some(old.certificate_armored().unwrap());
    agm_online::statements::add(&online_dir, revoke).unwrap();
    agm_online::statements::sign(&online_dir, 2, &new).unwrap();
    new_upstream(&online, &dir, 2, b"two", "2026-12-14T00:00:00Z");
    let week2 = release_unsigned(&online, &dir, 2, "2026-12-14T00:00:00Z");
    crate::test_signing::sign_with(&week2, &new);
    import(&week2, &site_a);
    assert_eq!((epoch(&site_a), seq(&site_a)), (2, 2));
    let trust = crate::read_trust(&site_a).unwrap();
    assert!(trust.get(&old.fingerprint()).unwrap().revoked_at.is_some());

    // Site B missed release 1: release 2 brings it through both epochs.
    import(&week2, &site_b);
    assert_eq!(epoch(&site_b), 2);

    // Release 1 replayed at A: its statement is skipped, and its signer
    // is revoked now.
    let error = crate::import::run(&week1, &site_a, true).unwrap_err();
    assert!(error.starts_with("untrusted-signer: "), "{error}");
    assert_eq!(epoch(&site_a), 2);

    // Epoch 3 tightens the policy to two signers: immediate. Epoch 4
    // loosens it back, which waits for the operator at the site.
    let third = agm_sign::SigningKey::generate("Third <third@example.org>").unwrap();
    let policy = |signers: u32| {
        Policy::from_json(&format!(
            r#"{{"agm":"trust-policy/1","accept":[{{"all":[{{"signers":{signers},"algorithms":[30]}}]}}]}}"#
        ))
        .unwrap()
    };
    let mut add = Statement::new(0, Action::Add);
    add.cert = Some(third.certificate_armored().unwrap());
    agm_online::statements::add(&online_dir, add).unwrap();
    agm_online::statements::sign(&online_dir, 3, &new).unwrap();
    let mut tighten = Statement::new(0, Action::SetPolicy);
    tighten.policy = Some(policy(2));
    agm_online::statements::add(&online_dir, tighten).unwrap();
    agm_online::statements::sign(&online_dir, 4, &new).unwrap();
    let mut loosen = Statement::new(0, Action::SetPolicy);
    loosen.policy = Some(policy(1));
    agm_online::statements::add(&online_dir, loosen).unwrap();
    // Epoch 5 is under the two-signer policy of epoch 4.
    agm_online::statements::sign(&online_dir, 5, &new).unwrap();
    agm_online::statements::sign(&online_dir, 5, &third).unwrap();
    assert!(
        agm_online::statements::sign(&online_dir, 5, &third).is_err(),
        "signed twice"
    );
    new_upstream(&online, &dir, 3, b"three", "2026-12-21T00:00:00Z");
    let week3 = release_unsigned(&online, &dir, 3, "2026-12-21T00:00:00Z");
    crate::test_signing::sign_with(&week3, &new);
    // One signer is not enough under the policy of epoch 4.
    let error = crate::import::run(&week3, &site_a, true).unwrap_err();
    assert!(error.starts_with("policy-not-met: "), "{error}");
    assert_eq!(epoch(&site_a), 2, "nothing is kept from a refused volume");
    let path = week3.join(crate::SIGNATURE_FILE);
    let mut file = fs::read(&path).unwrap();
    file.extend(
        third
            .sign_detached(&fs::read(week3.join(crate::VOLUME_FILE)).unwrap())
            .unwrap(),
    );
    fs::write(&path, file).unwrap();
    let report = crate::import::run(&week3, &site_a, true).unwrap();
    assert!(report.ok(), "{:?}", report.notes);
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("accept-policy")),
        "{:?}",
        report.notes
    );
    assert_eq!(epoch(&site_a), 4, "the loosening waits");
    let (epoch_now, _) = crate::trust_chain::accept_policy(&site_a).unwrap();
    assert_eq!(epoch_now, 5);
    assert_eq!(crate::read_policy(&site_a).unwrap().1, policy(1));

    let _ = fs::remove_dir_all(&dir);
}

/// Copy the files of `from` that `pick` selects into `to`, keeping their
/// paths, as a one-way link delivers them.
fn deliver(from: &Path, to: &Path, pick: impl Fn(&str) -> bool) {
    for file in files_below(from) {
        let relative = file.strip_prefix(from).unwrap();
        if pick(&relative.to_string_lossy()) {
            let target = to.join(relative);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::copy(&file, target).unwrap();
        }
    }
}

#[test]
fn a_watched_landing_directory_settles_and_takes_late_files() {
    use crate::watch::{Event, pass};

    let dir = std::env::temp_dir().join(format!("agm-e2e-watch-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!(
            "[repository.misc]\nkind = \"http\"\nurls = [\"https://{HOST}/a.txt\", \"https://{HOST}/big.bin\"]\n\n\
             [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n"
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let site = site(&dir, "site");
    let landing = dir.join("landing");
    fs::create_dir_all(&landing).unwrap();
    let settle = jiff::SignedDuration::from_hours(24);
    let t0: jiff::Timestamp = "2026-12-07T12:00:00Z".parse().unwrap();
    let at = |minutes: i64| t0 + jiff::SignedDuration::from_mins(minutes);
    let only = |events: Vec<(String, Event)>| {
        assert_eq!(events.len(), 1, "{events:?}");
        events.into_iter().next().unwrap().1
    };

    let upstream = Upstream::start(&dir, 1, &[("a.txt", b"one".to_vec()), ("big.bin", big(0))]);
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(&online, "2026-12-07T00:00:00Z").unwrap();
    let week1 = release(&online, &dir, 1, "2026-12-07T00:00:00Z");
    let name = week1.file_name().unwrap();
    let landed = landing.join(name);

    // The manifest arrives first, then the structural archive: not yet.
    deliver(&week1, &landed, |path| {
        path.starts_with("volume.json") || path == "README.txt"
    });
    assert_eq!(
        only(pass(&landing, &site, settle, at(0)).unwrap()),
        Event::Settling
    );
    deliver(&week1, &landed, |path| path.starts_with("meta"));
    assert_eq!(
        only(pass(&landing, &site, settle, at(1)).unwrap()),
        Event::Settling
    );
    assert_eq!(seq(&site), 0);
    // The payload arrives; one more quiet pass and the volume settles.
    deliver(&week1, &landed, |path| path.starts_with("payload"));
    assert_eq!(
        only(pass(&landing, &site, settle, at(2)).unwrap()),
        Event::Settling
    );
    let event = only(pass(&landing, &site, settle, at(3)).unwrap());
    assert!(matches!(event, Event::Imported(_)), "{event:?}");
    assert_eq!((seq(&site), missing(&site)), (1, 0));
    // A second pass of the carousel delivers the same files: nothing to do.
    deliver(&week1, &landed, |_| true);
    assert_eq!(pass(&landing, &site, settle, at(4)).unwrap(), Vec::new());

    // Release 2 loses its payload on the way: it settles by the timeout,
    // with holes, and the next pass of the carousel fills them.
    let upstream = Upstream::start(&dir, 2, &[("a.txt", b"two".to_vec()), ("big.bin", big(0))]);
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(&online, "2026-12-14T00:00:00Z").unwrap();
    let week2 = release(&online, &dir, 2, "2026-12-14T00:00:00Z");
    let landed2 = landing.join(week2.file_name().unwrap());
    deliver(&week2, &landed2, |path| !path.starts_with("payload"));
    assert_eq!(
        only(pass(&landing, &site, settle, at(10)).unwrap()),
        Event::Settling
    );
    assert_eq!(
        only(pass(&landing, &site, settle, at(20)).unwrap()),
        Event::Settling
    );
    let event = only(pass(&landing, &site, settle, at(10 + 24 * 60)).unwrap());
    assert!(matches!(event, Event::Imported(_)), "{event:?}");
    assert_eq!((seq(&site), missing(&site)), (2, 1));
    deliver(&week2, &landed2, |path| path.starts_with("payload"));
    assert_eq!(
        only(pass(&landing, &site, settle, at(11 + 24 * 60)).unwrap()),
        Event::Settling
    );
    let event = only(pass(&landing, &site, settle, at(12 + 24 * 60)).unwrap());
    assert!(matches!(event, Event::Repaired(_)), "{event:?}");
    assert_eq!((seq(&site), missing(&site)), (2, 0));
    assert_eq!(get(&site, "a.txt").unwrap(), b"two");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_export_for_a_medium_is_sized_and_checked_for_it() {
    use agm_export::media::Media;

    let dir = std::env::temp_dir().join(format!("agm-e2e-media-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!(
            "[repository.misc]\nkind = \"http\"\nurls = [\"https://{HOST}/a.txt\", \"https://{HOST}/big.bin\"]\n\n\
             [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n"
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let upstream = Upstream::start(&dir, 1, &[("a.txt", b"one".to_vec()), ("big.bin", big(0))]);
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(&online, "2026-12-07T00:00:00Z").unwrap();
    let kind = ExportKind::Channel("weekly".to_string());

    // A capacity too small for the release's biggest file is refused
    // before anything is written.
    let tiny = Media::Iso { capacity: 1000 };
    let error = agm_online::release::export_to(
        &online,
        &kind,
        &dir.join("tiny"),
        "2026-12-07T00:00:00Z",
        0,
        Some(tiny),
    )
    .unwrap_err();
    assert!(matches!(error, agm_online::Error::Export(_)), "{error:?}");
    assert!(error.to_string().contains("planning"), "{error}");

    // A CD holds it; exFAT is sized by the free space at the destination.
    let cd = Media::parse("iso:cd", |size| {
        agm_online::config::parse_size(size).map_err(|error| error.to_string())
    })
    .unwrap();
    let on_cd = agm_online::release::export_to(
        &online,
        &kind,
        &dir.join("cd"),
        "2026-12-07T00:00:00Z",
        0,
        Some(cd),
    )
    .unwrap();
    assert_eq!(on_cd.len(), 1);
    crate::test_signing::sign(&on_cd[0].path);
    let site = site(&dir, "site");
    import(&on_cd[0].path, &site);
    assert_eq!((seq(&site), missing(&site)), (1, 0));

    // The release is recorded now; a seed always has something to carry.
    let on_exfat = agm_online::release::export_to(
        &online,
        &ExportKind::Seed,
        &dir.join("exfat"),
        "2026-12-07T00:00:00Z",
        0,
        Some(Media::Exfat),
    )
    .unwrap();
    assert_eq!(on_exfat.len(), 1);

    iso_round_trip(&dir, &on_cd[0].path);
    let _ = fs::remove_dir_all(&dir);
}

/// `agm iso` of the volume in `volume_dir`, with a bootstrap directory
/// beside it, extracted again and imported into a new site below `dir`.
fn iso_round_trip(dir: &Path, volume_dir: &Path) {
    // Through xorriso when it is installed, with the bootstrap
    // directory of a new site beside the volume.
    let error =
        crate::media_cmds::iso(volume_dir, None, None, "agm-test-no-such-xorriso").unwrap_err();
    assert!(error.contains("is not installed"), "{error}");
    let error = crate::media_cmds::iso(volume_dir, None, Some(dir), "xorriso").unwrap_err();
    assert!(error.contains("is not a bootstrap directory"), "{error}");
    let platform = crate::bootstrap::platform();
    let binary = crate::bootstrap::binary_name(&platform);
    let agm = dir.join("agm-binary");
    fs::write(&agm, b"#!/bin/sh\necho agm\n").unwrap();
    let written =
        crate::bootstrap::write(dir, crate::test_signing::key(), &[(platform, agm)]).unwrap();
    let boot = dir.join(crate::bootstrap::BOOTSTRAP_DIR);
    let installed = std::process::Command::new("xorriso")
        .arg("-version")
        .output()
        .is_ok();
    if installed {
        let image = crate::media_cmds::iso(volume_dir, None, Some(&boot), "xorriso").unwrap();
        let image_bytes = fs::metadata(&image).unwrap().len();
        assert!(
            image_bytes > 0 && image_bytes < 737_280_000,
            "{image_bytes}"
        );
        // The round trip: extract the image and import what it held.
        let extracted = dir.join("extracted");
        let status = std::process::Command::new("xorriso")
            .args(["-osirrox", "on", "-indev"])
            .arg(&image)
            .args(["-extract", "/"])
            .arg(&extracted)
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        check_bootstrap_dir(
            &extracted.join(crate::bootstrap::BOOTSTRAP_DIR),
            &written,
            &binary,
        );
        let volume = extracted.join(volume_dir.file_name().unwrap());
        let from_iso = crate::e2e::site(dir, "from-iso");
        import(&volume, &from_iso);
        assert_eq!((seq(&from_iso), missing(&from_iso)), (1, 0));
    } else {
        interop_skipped("xorriso is not installed: the ISO image is not made");
    }
}

/// Report an interop check skipped for a missing or too old tool, or fail
/// when `$AGM_REQUIRE_INTEROP` is set, as in CI.
fn interop_skipped(reason: &str) {
    assert!(
        std::env::var_os("AGM_REQUIRE_INTEROP").is_none(),
        "AGM_REQUIRE_INTEROP is set: {reason}"
    );
    eprintln!("{reason}");
}

/// Check a bootstrap directory: its sums, modes, README and signature,
/// and with `sqv` when one that knows ML-DSA is at hand.
fn check_bootstrap_dir(boot: &Path, written: &crate::bootstrap::Written, binary: &str) {
    let sums = fs::read_to_string(boot.join("SHA256SUMS")).unwrap();
    assert_eq!(sums.lines().count(), written.sums.len(), "{sums}");
    assert!(sums.contains(&format!("  {binary}\n")), "{sums}");
    for (name, hash) in &written.sums {
        let (actual, _) = Hash::of_reader(fs::File::open(boot.join(name)).unwrap()).unwrap();
        assert_eq!(actual, *hash, "{name}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(boot.join(binary))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
    }
    let readme = fs::read_to_string(boot.join("README.txt")).unwrap();
    assert!(readme.contains(&written.fingerprint), "{readme}");
    // The signed sums verify as an OpenPGP detached signature.
    let sigs = fs::read(boot.join("SHA256SUMS.sig")).unwrap();
    let certificate = fs::read_to_string(boot.join("signer.pgp")).unwrap();
    agm_sign::verify_detached(&sigs, sums.as_bytes(), &certificate, &[]).unwrap();
    let sqv = std::env::var("AGM_SQV").unwrap_or_else(|_| "sqv".to_string());
    if let Ok(output) = std::process::Command::new(&sqv)
        .current_dir(boot)
        .args(["--keyring", "signer.pgp", "SHA256SUMS.sig", "SHA256SUMS"])
        .output()
    {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("No binding signature") {
            interop_skipped(&format!(
                "{sqv} cannot check ML-DSA: the sqv cross-check is skipped"
            ));
        } else {
            assert!(output.status.success(), "{stderr}");
        }
    } else {
        interop_skipped(&format!(
            "{sqv} is not installed: the sqv cross-check is skipped"
        ));
    }
}

#[test]
fn a_fresh_site_bootstraps_from_the_first_medium_and_updates_agm() {
    use crate::bootstrap::{self, Updated};

    let dir = std::env::temp_dir().join(format!("agm-e2e-bootstrap-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let key = crate::test_signing::key();
    let platform = bootstrap::platform();
    let binary = bootstrap::binary_name(&platform);
    let old_agm = dir.join("agm-old");
    fs::create_dir_all(&dir).unwrap();
    fs::write(&old_agm, b"#!/bin/sh\necho agm 1\n").unwrap();

    // Online: the first medium's bootstrap directory, for two platforms.
    let medium = dir.join("medium");
    let written = bootstrap::write(
        &medium,
        key,
        &[
            (platform.clone(), old_agm.clone()),
            ("aarch64-linux".to_string(), old_agm.clone()),
        ],
    )
    .unwrap();
    let boot = medium.join(bootstrap::BOOTSTRAP_DIR);
    check_bootstrap_dir(&boot, &written, &binary);

    // Offline: a fresh site trusts the signer from the medium.
    let site = dir.join("site");
    crate::site::init(&site, "site").unwrap();
    let code = crate::run_trust_add(
        &boot.join("signer.pgp"),
        "release",
        "2026-12-01T00:00:00Z",
        &[],
        &site,
    );
    assert_eq!(code, std::process::ExitCode::SUCCESS);
    assert_eq!(crate::read_trust(&site).unwrap().fingerprints().len(), 1);
    ImportStore::open(&site)
        .unwrap()
        .set_structural_missing("agm", &[])
        .unwrap();

    // A new agm travels as the http repository `agm`.
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!(
            "[repository.agm]\nkind = \"http\"\nurls = [\"https://{HOST}/{binary}\"]\n\n\
             [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n"
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let new_agm = b"#!/bin/sh\necho agm 2\n".to_vec();
    let upstream = Upstream::start(&dir, 1, &[(binary.as_str(), new_agm.clone())]);
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(&online, "2026-12-07T00:00:00Z").unwrap();
    let week1 = release(&online, &dir, 1, "2026-12-07T00:00:00Z");
    import(&week1, &site);

    let installed = dir.join("installed-agm");
    fs::copy(&old_agm, &installed).unwrap();
    let updated = bootstrap::self_update(&site, "agm", None, &platform, &installed).unwrap();
    assert!(
        matches!(&updated, Updated::Replaced { path, .. } if path == &format!("{HOST}/{binary}")),
        "{updated:?}"
    );
    assert_eq!(fs::read(&installed).unwrap(), new_agm);
    assert!(matches!(
        bootstrap::self_update(&site, "agm", None, &platform, &installed).unwrap(),
        Updated::Current(_)
    ));
    let error =
        bootstrap::self_update(&site, "agm", None, "riscv64-plan9", &installed).unwrap_err();
    assert!(error.contains("no file named agm-riscv64-plan9"), "{error}");
    let error = bootstrap::self_update(&site, "nothing", None, &platform, &installed).unwrap_err();
    assert!(error.contains("no live snapshot"), "{error}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_bundle_landing_shuffled_and_duplicated_settles_whole() {
    use crate::watch::{Event, pass};

    let dir = std::env::temp_dir().join(format!("agm-e2e-shuffled-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!(
            "[repository.misc]\nkind = \"http\"\nurls = [\"https://{HOST}/a.bin\", \"https://{HOST}/b.bin\"]\n\n\
             [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n"
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let upstream = Upstream::start(&dir, 1, &[("a.bin", big(1)), ("b.bin", big(2))]);
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(&online, "2026-12-07T00:00:00Z").unwrap();
    // Two files of 200 kB under a 250 kB limit: the release travels as
    // carry transitions over several volumes (protocol §5.3).
    let built = export(
        &online,
        &ExportKind::Channel("weekly".to_string()),
        &dir.join("media"),
        "2026-12-07T00:00:00Z",
        250_000,
    )
    .unwrap();
    assert!(built.len() >= 2, "{} volumes", built.len());
    for volume in &built {
        crate::test_signing::sign(&volume.path);
    }
    let site = site(&dir, "site");
    let landing = dir.join("landing");
    fs::create_dir_all(&landing).unwrap();
    let settle = jiff::SignedDuration::from_hours(24);
    let t0: jiff::Timestamp = "2026-12-07T12:00:00Z".parse().unwrap();
    let mut minute = 0;
    let mut next_pass = |landing: &Path| {
        minute += 1;
        pass(
            landing,
            &site,
            settle,
            t0 + jiff::SignedDuration::from_mins(minute),
        )
        .unwrap()
    };

    // The payload of every volume first, last volume first; then the
    // structural archives; then the manifests; each file twice, in the
    // same pass of the link.
    let into = |volume: &agm_export::BuiltVolume| landing.join(volume.path.file_name().unwrap());
    let stages: [&dyn Fn(&str) -> bool; 3] = [
        &|path: &str| path.starts_with("payload") || path.starts_with("files"),
        &|path: &str| path.starts_with("meta"),
        &|path: &str| path.starts_with("volume.json") || path == "README.txt",
    ];
    for stage in stages {
        for volume in built.iter().rev() {
            deliver(&volume.path, &into(volume), stage);
            deliver(&volume.path, &into(volume), stage);
        }
        assert!(
            next_pass(&landing)
                .iter()
                .all(|(_, event)| *event == Event::Settling),
            "nothing is imported before a manifest arrives and settles"
        );
    }
    // Two quiet passes: every volume settles and imports, in whatever
    // order the directory lists them.
    let mut events = next_pass(&landing);
    events.extend(next_pass(&landing));
    let imported = events
        .iter()
        .filter(|(_, event)| matches!(event, Event::Imported(_)))
        .count();
    assert_eq!(imported, built.len(), "{events:?}");
    assert!(
        !events
            .iter()
            .any(|(_, event)| matches!(event, Event::Refused(_))),
        "{events:?}"
    );
    assert_eq!((seq(&site), missing(&site)), (1, 0));
    assert_eq!(get(&site, "a.bin").unwrap(), big(1));
    assert_eq!(get(&site, "b.bin").unwrap(), big(2));
    // A third copy of everything changes nothing.
    for volume in &built {
        deliver(&volume.path, &into(volume), |_| true);
    }
    assert_eq!(next_pass(&landing), Vec::new());
    let _ = fs::remove_dir_all(&dir);
}

/// A file of `tests/fixtures/cargo`, as bytes.
fn cargo_fixture(name: &str) -> Vec<u8> {
    let path = format!("{}/tests/fixtures/cargo/{name}", env!("CARGO_MANIFEST_DIR"));
    fs::read(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"))
}

/// The upstream of the cargo tests: the A1 index files and the four real
/// `.crate` files of `syn`'s closure, at the paths their hosts serve.
fn cargo_upstream_files() -> Vec<(String, Vec<u8>)> {
    [
        ("index.crates.io/config.json", "config.json"),
        ("index.crates.io/3/s/syn", "syn.json"),
        ("index.crates.io/pr/oc/proc-macro2", "proc-macro2.json"),
        ("index.crates.io/qu/ot/quote", "quote.json"),
        ("index.crates.io/un/ic/unicode-ident", "unicode-ident.json"),
        ("static.crates.io/db-dump.tar.gz", "db-dump.tar.gz"),
        (
            "static.crates.io/crates/syn/3.0.10/download",
            "syn-3.0.10.crate",
        ),
        (
            "static.crates.io/crates/proc-macro2/1.0.107/download",
            "proc-macro2-1.0.107.crate",
        ),
        (
            "static.crates.io/crates/quote/1.0.47/download",
            "quote-1.0.47.crate",
        ),
        (
            "static.crates.io/crates/unicode-ident/1.0.27/download",
            "unicode-ident-1.0.27.crate",
        ),
    ]
    .iter()
    .map(|(path, fixture)| (path.to_string(), cargo_fixture(fixture)))
    .collect()
}

/// The paths the A5 selection's snapshot must carry (A6).
const CARGO_PATHS: [&str; 10] = [
    "index.crates.io/.agm-names",
    "index.crates.io/3/s/syn",
    "index.crates.io/config.json",
    "index.crates.io/pr/oc/proc-macro2",
    "index.crates.io/qu/ot/quote",
    "index.crates.io/un/ic/unicode-ident",
    "static.crates.io/crates/proc-macro2/1.0.107/download",
    "static.crates.io/crates/quote/1.0.47/download",
    "static.crates.io/crates/syn/3.0.10/download",
    "static.crates.io/crates/unicode-ident/1.0.27/download",
];

/// A small upstream for the closure rules: `a` needs `b ^1`, and `big`
/// with a feature; `b 1.1.0` needs `gone`, whose only version is yanked,
/// and `b 1.0.0` needs nothing.
fn cargo_closure_upstream() -> Vec<(String, Vec<u8>)> {
    let krate = |name: &str, version: &str| format!("{name} {version} crate").into_bytes();
    let line = |name: &str, version: &str, deps: &str, yanked: bool| {
        format!(
            "{{\"name\":\"{name}\",\"vers\":\"{version}\",\"deps\":[{deps}],\"cksum\":\"{}\",\"features\":{{}},\"yanked\":{yanked}}}\n",
            Hash::of(&krate(name, version)).to_hex()
        )
    };
    let dep_of = |name: &str, req: &str, optional: bool| {
        format!(
            "{{\"name\":\"{name}\",\"req\":\"{req}\",\"features\":[],\"optional\":{optional},\"default_features\":true,\"target\":null,\"kind\":\"normal\"}}"
        )
    };
    let dep = |name: &str, req: &str| dep_of(name, req, false);
    let mut files = vec![
        (
            "index.crates.io/config.json".to_string(),
            cargo_fixture("config.json"),
        ),
        (
            "index.crates.io/1/a".to_string(),
            line(
                "a",
                "1.0.0",
                &format!("{},{}", dep("b", "^1"), dep_of("big", "^1", true)),
                false,
            )
            .into_bytes(),
        ),
        (
            "index.crates.io/1/b".to_string(),
            (line("b", "1.0.0", "", false) + &line("b", "1.1.0", &dep("gone", "^1"), false))
                .into_bytes(),
        ),
        (
            "index.crates.io/3/b/big".to_string(),
            line("big", "1.0.0", "", false).into_bytes(),
        ),
        (
            "index.crates.io/go/ne/gone".to_string(),
            line("gone", "1.0.0", "", true).into_bytes(),
        ),
    ];
    for (name, version) in [
        ("a", "1.0.0"),
        ("b", "1.0.0"),
        ("b", "1.1.0"),
        ("big", "1.0.0"),
    ] {
        files.push((
            format!("static.crates.io/crates/{name}/{version}/download"),
            krate(name, version),
        ));
    }
    files
}

#[test]
fn a_cargo_sync_leaves_out_what_a_yanked_dependency_breaks() {
    // b 1.1.0 cannot be served (its dependency is yanked), so a takes
    // b 1.0.0 and the sync says what it left out. A pin on b 1.1.0 itself
    // fails, naming it. This looped for ever before R42. A lockfile's
    // entries are taken as they are, with no closure (R43).
    let dir = agm_testutil::TestDir::new("e2e-cargo-yanked");
    let files = cargo_closure_upstream();
    let upstream = Upstream::start_paths(&dir, 1, &files);
    let sync = |tag: &str, selection: &str| {
        let online_dir = dir.join(tag);
        fs::create_dir_all(&online_dir).unwrap();
        fs::write(
            online_dir.join(CONFIG_FILE),
            format!("[repository.crates-io]\nkind = \"cargo\"\n{selection}\n"),
        )
        .unwrap();
        let mut lockfile = String::new();
        for name in ["a", "b"] {
            let _ = std::fmt::Write::write_fmt(
                &mut lockfile,
                format_args!(
                    "[[package]]\nname = \"{name}\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{}\"\n\n",
                    Hash::of(format!("{name} 1.0.0 crate").as_bytes()).to_hex()
                ),
            );
        }
        fs::write(
            online_dir.join("Cargo.lock"),
            format!("version = 4\n\n{lockfile}"),
        )
        .unwrap();
        let online = Online::open(&online_dir).unwrap();
        let repository = online.config.repositories["crates-io"]
            .cargo()
            .unwrap()
            .clone();
        let result = agm_online::cargo::sync(
            &online,
            &[&repository],
            SYNC_TIME.parse().unwrap(),
            &upstream.fetcher(),
        );
        let selection = fs::read_to_string(online.selection_path("crates-io")).ok();
        (result, selection)
    };

    let (report, selection) = sync("a", "pins = [\"a@1\"]");
    let report = report.expect("the closure settles without b 1.1.0");
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("left out") && note.contains("gone")),
        "{:?}",
        report.notes
    );
    let selection = selection.unwrap();
    assert!(
        selection.contains("\"name\":\"b\",\"version\":\"1.0.0\""),
        "{selection}"
    );
    assert!(!selection.contains("1.1.0"), "{selection}");

    // A pin is closed over its optional dependencies (DESIGN §7.3).
    assert!(selection.contains("\"name\":\"big\""), "{selection}");

    let (report, selection) = sync("b", "pins = [\"b@=1.1.0\"]");
    let report = report.expect("the view's failure is in the report");
    let error = report.failed.join("\n");
    assert!(
        error.contains("Not selected (1)") && error.contains("b =1.1.0"),
        "{error}"
    );
    assert!(selection.is_none(), "nothing is saved");

    // A lockfile is taken exactly: a and b 1.0.0, and not big, whose index
    // file is never even fetched (config.json, a and b only).
    let (report, selection) = sync("lock", "lockfiles = [\"Cargo.lock\"]");
    let report = report.expect("the lockfile is selected");
    assert_eq!((report.index_files, report.selected), (3, 2), "{report:?}");
    let selection = selection.unwrap();
    assert!(!selection.contains("big"), "{selection}");

    // B19: both as views of one upstream, synced together. The lockfile
    // view's index files and crates are the pin view's, so nothing is asked
    // twice: the same fetches as the pin view alone, two selections.
    let (alone, _) = sync("alone", "pins = [\"a@1\"]");
    let alone = alone.unwrap();
    cargo_views_share_one_download(&dir, &upstream, alone.index_files + alone.crates);
}

/// B19: a pin view and a lockfile view of one upstream, synced together,
/// ask what the pin view alone asks: `alone` fetches.
fn cargo_views_share_one_download(dir: &Path, upstream: &Upstream, alone: u64) {
    let online_dir = dir.join("views");
    fs::create_dir_all(&online_dir).unwrap();
    fs::copy(dir.join("lock/Cargo.lock"), online_dir.join("Cargo.lock")).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.crates-io]\nkind = \"cargo\"\npins = [\"a@1\"]\n\n\
         [repository.crates-lock]\nfrom = \"crates-io\"\nlockfiles = [\"Cargo.lock\"]\n",
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let report =
        agm_online::sync::sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!(report.fetched, alone, "{:?}", report.notes);
    assert!(
        report
            .notes
            .iter()
            .any(|note| note == "crates-lock: 2 versions selected"),
        "{:?}",
        report.notes
    );
    assert!(online.selection_path("crates-io").exists());
    assert!(online.selection_path("crates-lock").exists());
    assert!(!online.dir.join("fetch-index/crates-lock.json").exists());

    // B20: the view's root names its upstream (snapshot/2); the upstream's
    // own repository keeps snapshot/1.
    agm_online::release::plan(&online, "2026-12-08T19:47:50Z").unwrap();
    for (repository, upstream) in [("crates-io", None), ("crates-lock", Some("crates-io"))] {
        let root = online
            .store
            .snapshots(repository)
            .unwrap()
            .and_then(|history| history.latest().map(|snapshot| snapshot.root))
            .expect("a snapshot");
        let text = online.store.get(&root).unwrap().expect("the root");
        let root = Root::from_cjson(std::str::from_utf8(&text).unwrap()).unwrap();
        assert_eq!(
            root.view.as_ref().map(|view| view.upstream.as_str()),
            upstream,
            "{repository}"
        );
        assert_eq!(root.upstream(), "crates-io");
    }
}

#[test]
fn a_cargo_sync_fetches_the_closure_then_only_asks() {
    // A5 end to end: the A1 index files and the four real `.crate` files of
    // `syn`'s closure, served over HTTPS, with the real client.
    let dir = std::env::temp_dir().join(format!("agm-e2e-cargo-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.crates-io]\nkind = \"cargo\"\npins = [\"syn@3\"]\n",
    )
    .unwrap();
    let files = cargo_upstream_files();
    let upstream = Upstream::start_paths(&dir, 1, &files);
    let online = Online::open(&online_dir).unwrap();
    let repository = online.config.repositories["crates-io"]
        .cargo()
        .expect("a cargo repository")
        .clone();
    let fetcher = upstream.fetcher();

    let report = agm_online::cargo::sync(
        &online,
        &[&repository],
        SYNC_TIME.parse().unwrap(),
        &fetcher,
    )
    .unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    // config.json and four index files; four crates.
    assert_eq!(
        (report.index_files, report.crates, report.selected),
        (5, 4, 4),
        "{report:?}"
    );
    // The selection document names the four selected versions.
    let selection = fs::read_to_string(online.selection_path("crates-io")).unwrap();
    for needle in [
        "\"name\":\"syn\",\"version\":\"3.0.10\"",
        "\"name\":\"proc-macro2\",\"version\":\"1.0.107\"",
        "\"name\":\"quote\",\"version\":\"1.0.47\"",
        "\"name\":\"unicode-ident\",\"version\":\"1.0.27\"",
    ] {
        assert!(selection.contains(needle), "{needle}: {selection}");
    }

    // A second sync asks for the index files with validators and changes
    // nothing, and finds the crates in the store by their cksum without
    // asking (B19); the dump is inside its refresh window, so it is not
    // read again (A7).
    let report = agm_online::cargo::sync(
        &online,
        &[&repository],
        SYNC_TIME.parse().unwrap(),
        &fetcher,
    )
    .unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert!(!report.names, "the names are still fresh");
    assert_eq!((report.index_files, report.crates), (0, 0), "{report:?}");
    assert_eq!(
        (report.unchanged, report.known),
        (5, 4),
        "config.json and the index files asked, the crates not"
    );

    // A6: the snapshot of that selection.
    let lines = agm_online::release::plan(&online, "2026-12-08T19:47:50Z").unwrap();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("#1 "), "{lines:?}");
    assert!(lines[0].contains("names from the db dump"), "{lines:?}");
    let history = online
        .store
        .snapshots("crates-io")
        .unwrap()
        .expect("a history");
    let root = history.latest().expect("a snapshot").root;
    let mut paths = snapshot_paths(&online.store, root);
    paths.sort();
    assert_eq!(paths, CARGO_PATHS);
    // The name list is the dump's, not the four crates'.
    let names = index_named(&online, root, "index.crates.io/.agm-names");
    assert_eq!(
        std::str::from_utf8(&names).unwrap(),
        "cc\nserde\nsyn\ntokio\nunicode-ident\n"
    );

    // The same inputs and the same store give the same tree: nothing new.
    let lines = agm_online::release::plan(&online, "2026-12-09T00:00:00Z").unwrap();
    assert!(lines[0].contains("unchanged at #1"), "{lines:?}");

    a_cargo_seed_carries_its_index_as_structural(&online, &dir, root);

    // Eight days later the dump is due again (default `names_refresh`).
    let later: jiff::Timestamp = "2026-12-15T00:00:00Z".parse().unwrap();
    let report = agm_online::cargo::sync(&online, &[&repository], later, &fetcher).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert!(report.names, "the dump is read again after eight days");
    let _ = fs::remove_dir_all(&dir);
}

/// A15: a seed of the A6 snapshot carries the index host's leaves as
/// structural, in `meta/`, and only the `.crate` files as payload; a site
/// that receives it without its payload still goes live, with holes.
fn a_cargo_seed_carries_its_index_as_structural(online: &Online, dir: &Path, root: Hash) {
    let built = export(
        online,
        &ExportKind::Seed,
        &dir.join("seed"),
        "2026-12-09T00:00:00Z",
        0,
    )
    .unwrap();
    assert_eq!(built.len(), 1);
    let manifest = &built[0].manifest;
    let mut payload: Vec<&str> = manifest.transitions[0]
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    payload.sort_unstable();
    assert_eq!(payload.len(), 4, "{payload:?}");
    assert!(
        payload
            .iter()
            .all(|path| Path::new(path).extension() == Some("crate".as_ref())),
        "{payload:?}"
    );
    let index_leaves = CARGO_PATHS
        .iter()
        .filter(|path| path.starts_with("index.crates.io/"))
        .count();
    let nodes = agm_export::structure(&online.store, root).unwrap().len();
    let structural: u64 = manifest.meta.iter().map(|archive| archive.blobs).sum();
    assert_eq!(structural, (nodes + index_leaves) as u64);
    crate::test_signing::sign(&built[0].path);

    // A site imports it whole, and the snapshot goes live with no hole.
    let site_a = site(dir, "a");
    import(&built[0].path, &site_a);
    let state = ImportStore::open(&site_a)
        .unwrap()
        .state("crates-io")
        .unwrap()
        .expect("a state");
    assert_eq!((state.live, state.missing.len()), (Some(root), 0));

    // A scanner removes every payload file: the index still arrives, so
    // the snapshot goes live with the four crates as holes.
    let stripped = dir
        .join("stripped")
        .join(built[0].path.file_name().unwrap());
    copy_dir(&built[0].path, &stripped);
    fs::remove_dir_all(stripped.join("payload")).unwrap();
    let site_b = site(dir, "b");
    let report = crate::import::run(&stripped, &site_b, true).unwrap();
    assert!(report.ok(), "{:?}", report.notes);
    let state = ImportStore::open(&site_b)
        .unwrap()
        .state("crates-io")
        .unwrap()
        .expect("a state");
    assert_eq!((state.live, state.missing.len()), (Some(root), 4));

    a_cargo_overlay_lists_what_the_site_can_install(root, &built[0], &site_a, &site_b);
    a_real_cargo_resolves_and_fetches_from_the_site(&site_a, dir);
}

/// A11: the real `cargo` resolves and fetches a project against the site,
/// with no network: a CONNECT proxy in the test sends every host to the
/// site's `agm serve`, and cargo trusts the site's CA. A requirement the
/// mirror cannot meet fails at resolution, not at download.
fn a_real_cargo_resolves_and_fetches_from_the_site(site: &Path, dir: &Path) {
    let Some(cargo) = std::env::var_os("CARGO") else {
        interop_skipped("cargo is not at hand ($CARGO is unset): the cargo client test is skipped");
        return;
    };
    let (view, resolver, _) = crate::site::open_site(site).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let server = listener.local_addr().unwrap();
    runtime.spawn(agm_serve::server::serve(
        listener,
        Arc::new(resolver),
        Arc::new(view),
        Arc::new(NoLog),
    ));
    let proxy = connect_proxy(server);

    let home = dir.join("cargo-home");
    fs::create_dir_all(&home).unwrap();
    let ca = site.join(crate::site::CA_DIR).join("ca.pem");
    fs::write(
        home.join("config.toml"),
        format!(
            "[http]\nproxy = \"http://{proxy}\"\ncainfo = {:?}\n\n[registries.crates-io]\nprotocol = \"sparse\"\n",
            ca.display().to_string()
        ),
    )
    .unwrap();
    let project = |name: &str, dependency: &str| {
        let path = dir.join(name);
        fs::create_dir_all(path.join("src")).unwrap();
        fs::write(
            path.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n{dependency}\n"
            ),
        )
        .unwrap();
        fs::write(path.join("src/lib.rs"), "").unwrap();
        path
    };
    let run = |project: &Path, args: &[&str]| {
        std::process::Command::new(&cargo)
            .args(args)
            .current_dir(project)
            .env("CARGO_HOME", &home)
            .env_remove("CARGO_NET_OFFLINE")
            .env_remove("CARGO_REGISTRIES_CRATES_IO_PROTOCOL")
            .env_remove("CARGO_HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("https_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("http_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .env_remove("RUSTFLAGS")
            .output()
            .unwrap()
    };

    // Resolution through the filtered index, then the downloads, checked
    // against the index checksums by cargo itself.
    let good = project("probe", "syn = \"3\"");
    let output = run(&good, &["generate-lockfile"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lock = fs::read_to_string(good.join("Cargo.lock")).unwrap();
    for needle in [
        "name = \"syn\"\nversion = \"3.0.10\"",
        "name = \"proc-macro2\"\nversion = \"1.0.107\"",
        "name = \"quote\"\nversion = \"1.0.47\"",
        "name = \"unicode-ident\"\nversion = \"1.0.27\"",
    ] {
        assert!(lock.contains(needle), "{needle}: {lock}");
    }
    let output = run(&good, &["fetch", "--locked"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // A version the mirror lacks, and a crate it does not have, fail when
    // cargo resolves, before any download.
    for (name, dependency, says) in [
        ("old-syn", "syn = \"=2.0.19\"", "failed to select a version"),
        (
            "serde-user",
            "serde = \"1\"",
            "no matching package named `serde`",
        ),
    ] {
        let path = project(name, dependency);
        let output = run(&path, &["generate-lockfile"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{name}: {stderr}");
        assert!(stderr.contains(says), "{name}: {stderr}");
    }
    drop(runtime);
}

/// A CONNECT proxy on a free local port that tunnels every connection to
/// `to`, whatever host it names, on threads of its own; its address.
fn connect_proxy(to: SocketAddr) -> SocketAddr {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let Ok(client) = client else { continue };
            std::thread::spawn(move || {
                let mut reader = BufReader::new(client.try_clone().unwrap());
                let mut line = String::new();
                // The request line and the headers, up to the blank line.
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let Ok(upstream) = std::net::TcpStream::connect(to) else {
                    return;
                };
                let mut client_out = client;
                if client_out
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .is_err()
                {
                    return;
                }
                let mut upstream_in = upstream.try_clone().unwrap();
                let mut upstream_out = upstream;
                let client_in = client_out.try_clone().unwrap();
                let up = std::thread::spawn(move || {
                    // Bytes the reader already buffered go first.
                    let buffered = reader.buffer().to_vec();
                    let _ = upstream_out.write_all(&buffered);
                    let _ = std::io::copy(reader.get_mut(), &mut upstream_out);
                    let _ = upstream_out.shutdown(std::net::Shutdown::Write);
                });
                let _ = std::io::copy(&mut upstream_in, &mut client_out);
                let _ = client_in.shutdown(std::net::Shutdown::Write);
                let _ = up.join();
            });
        }
    });
    address
}

/// A8: the overlay of a cargo root, built at import, lists the versions
/// the site holds and whose dependencies it holds, and follows the holes.
fn a_cargo_overlay_lists_what_the_site_can_install(
    root: Hash,
    built: &agm_export::BuiltVolume,
    site_a: &Path,
    site_b: &Path,
) {
    let crate_hash = |name: &str| {
        built.manifest.transitions[0]
            .files
            .iter()
            .find(|file| file.path.ends_with(&format!("-{name}.crate")))
            .expect("the crate file")
            .sha256
    };
    let index_paths: Vec<&str> = CARGO_PATHS
        .iter()
        .copied()
        .filter(|path| path.starts_with("index.crates.io/") && !path.ends_with("config.json"))
        .filter(|path| !path.ends_with(".agm-names"))
        .collect();

    // The whole closure arrived: one line per crate, the selected version,
    // byte for byte as upstream wrote it.
    let a = ImportStore::open(site_a).unwrap();
    let state = a.state("crates-io").unwrap().expect("a state");
    let overlay = overlay_files(a.store(), state.overlay.expect("a cargo overlay"));
    let paths: Vec<&str> = overlay.keys().map(String::as_str).collect();
    assert_eq!(paths, index_paths);
    for (path, version) in [
        ("index.crates.io/3/s/syn", "3.0.10"),
        ("index.crates.io/pr/oc/proc-macro2", "1.0.107"),
        ("index.crates.io/qu/ot/quote", "1.0.47"),
        ("index.crates.io/un/ic/unicode-ident", "1.0.27"),
    ] {
        let text = std::str::from_utf8(&overlay[path]).unwrap();
        assert_eq!(text.lines().count(), 1, "{path}: {text}");
        assert!(
            text.contains(&format!("\"vers\":\"{version}\"")),
            "{path}: {text}"
        );
        let raw = a
            .store()
            .get(&leaf(a.store(), root, path))
            .unwrap()
            .unwrap();
        assert!(
            std::str::from_utf8(&raw)
                .unwrap()
                .lines()
                .any(|line| format!("{line}\n") == text),
            "{path}: the kept line is the upstream one"
        );
    }

    // Without its payload, nothing is installable, so nothing is listed.
    let b = ImportStore::open(site_b).unwrap();
    let state = b.state("crates-io").unwrap().expect("a state");
    assert!(overlay_files(b.store(), state.overlay.expect("an overlay")).is_empty());
    let raw_syn = leaf(a.store(), root, "index.crates.io/3/s/syn");

    // Without quote, only quote goes: syn depends on it optionally, which
    // does not count (DESIGN §7.1); a required dependency would take syn
    // with it, as the filter's own tests check.
    let missing: BTreeSet<Hash> = [crate_hash("quote-1.0.47")].into();
    let without_quote = agm_import::overlay::build(a.store(), &root, &missing)
        .unwrap()
        .expect("an overlay");
    let paths: Vec<String> = overlay_files(a.store(), without_quote)
        .into_keys()
        .collect();
    assert_eq!(
        paths,
        [
            "index.crates.io/3/s/syn",
            "index.crates.io/pr/oc/proc-macro2",
            "index.crates.io/un/ic/unicode-ident"
        ]
    );

    drop((a, b));
    a_cargo_site_serves_its_overlay(root, site_a, site_b, &overlay, &index_paths, raw_syn);
    let a = ImportStore::open(site_a).unwrap();

    // A late copy, the whole volume again, fills site b's holes and its
    // overlay becomes site a's, node for node.
    let report = crate::import::run(&built.path, site_b, true).unwrap();
    let b = ImportStore::open(site_b).unwrap();
    assert!(report.ok(), "{:?}", report.notes);
    let state = b.state("crates-io").unwrap().expect("a state");
    assert_eq!(state.missing.len(), 0);
    let full = a.state("crates-io").unwrap().expect("a state").overlay;
    assert_eq!(state.overlay, full);

    // Activation builds the overlay before it switches: with the state's
    // overlay cleared by hand, `activate` brings it back.
    let directory = site_b.join(agm_import::import::STATE_DIR);
    let text = fs::read_to_string(directory.join("crates-io.json")).unwrap();
    let mut cleared = agm_import::RepoState::from_cjson(&text).unwrap();
    cleared.overlay = None;
    fs::write(
        directory.join("crates-io.json"),
        cleared.to_cjson().unwrap(),
    )
    .unwrap();
    b.activate("crates-io", &root).unwrap();
    assert_eq!(
        b.state("crates-io").unwrap().expect("a state").overlay,
        full
    );

    a_cargo_site_verifies_its_closure(&a, &b, raw_syn, &directory);
}

/// A10: `agm verify` checks the closure rule on the overlays: sites a and
/// b keep it, and an overlay that serves syn's raw index file breaks it.
fn a_cargo_site_verifies_its_closure(
    a: &ImportStore,
    b: &ImportStore,
    raw_syn: Hash,
    directory: &Path,
) {
    // A10: both sites keep the closure rule.
    for site in [a, b] {
        assert_eq!(site.verify().unwrap().problems, Vec::<String>::new());
    }
    // An overlay that serves syn's raw index file breaks it: versions the
    // site lacks are listed, and so are dependencies no listed version
    // meets.
    let raw = b.store().get(&raw_syn).unwrap().expect("the raw file");
    let broken = agm_core::build::build_tree(
        b.store(),
        &[SnapshotFile {
            path: "index.crates.io/3/s/syn".to_string(),
            hash: raw_syn,
            size: raw.len() as u64,
        }],
    )
    .unwrap();
    let mut state = b.state("crates-io").unwrap().expect("a state");
    state.overlay = Some(broken);
    fs::write(directory.join("crates-io.json"), state.to_cjson().unwrap()).unwrap();
    let problems = b.verify().unwrap().problems;
    let has = |needle: &str| problems.iter().any(|problem| problem.contains(needle));
    assert!(
        has("is listed but its .crate file is not on the site"),
        "{problems:?}"
    );
    assert!(has("which no listed version meets"), "{problems:?}");
    assert!(
        problems
            .iter()
            .all(|problem| problem.starts_with("crates-io: ")),
        "{problems:?}"
    );
}

/// A9: every path of the snapshot, served as `agm serve` would. Site a
/// answers the index from its overlay, never the raw file; site b, with no
/// payload, has no index to serve and the crates are holes.
fn a_cargo_site_serves_its_overlay(
    root: Hash,
    site_a: &Path,
    site_b: &Path,
    overlay: &BTreeMap<String, Vec<u8>>,
    index_paths: &[&str],
    raw_syn: Hash,
) {
    // A12: the static trees answer as `agm serve` does.
    static_tree_answers_as_serve(site_a, &site_a.with_extension("static"));
    static_tree_answers_as_serve(site_b, &site_b.with_extension("static"));
    for (path, response) in served(site_a, root) {
        match (index_paths.contains(&path.as_str()), response) {
            (true, Response::File { hash, .. }) => {
                assert_eq!(hash, Hash::of(&overlay[&path]), "{path}");
            }
            (false, Response::File { .. }) if !path.ends_with(".agm-names") => {}
            (false, Response::NotFound) if path.ends_with(".agm-names") => {}
            (_, response) => panic!("{path}: {response:?}"),
        }
    }
    assert_ne!(raw_syn, Hash::of(&overlay["index.crates.io/3/s/syn"]));
    for (path, response) in served(site_b, root) {
        match (index_paths.contains(&path.as_str()), response) {
            (true, Response::NotFound) => {}
            (false, Response::Gone(_)) if path.ends_with("/download") => {}
            (false, Response::File { .. }) if path.ends_with("config.json") => {}
            (false, Response::NotFound) if path.ends_with(".agm-names") => {}
            (_, response) => panic!("{path}: {response:?}"),
        }
    }
}

/// A12: write the static tree of `site` into `to` and check that, for
/// every path of every live snapshot and overlay and a few more, a plain
/// file server over `to/current` gives the status, bytes and content type
/// `agm serve` gives.
fn static_tree_answers_as_serve(site: &Path, to: &Path) {
    let written =
        crate::static_tree::write(site, to, crate::static_tree::Link::Hardlink, 2).unwrap();
    assert!(written.files + written.holes > 0, "{written:?}");
    // Every served path: the leaves of the live roots and the overlays,
    // as URLs, a `.` entry as its directory URL.
    let mut urls = BTreeSet::new();
    {
        let store = ImportStore::open(site).unwrap();
        for repository in store.repositories().unwrap() {
            let Some(state) = store.state(&repository).unwrap() else {
                continue;
            };
            let Some(root) = state.live else { continue };
            let mut trees = vec![
                Root::from_cjson(
                    std::str::from_utf8(&store.store().get(&root).unwrap().unwrap()).unwrap(),
                )
                .unwrap()
                .tree,
            ];
            trees.extend(state.overlay);
            for tree in trees {
                for path in tree_paths(store.store(), tree) {
                    urls.insert(
                        path.strip_suffix("/.")
                            .map_or(path.clone(), |dir| format!("{dir}/")),
                    );
                    // The directory itself, without its slash, redirects.
                    if let Some((dir, _)) = path.rsplit_once('/')
                        && dir.contains('/')
                    {
                        urls.insert(dir.to_string());
                    }
                }
                urls.insert("index.crates.io/no/such/file".to_string());
            }
        }
    }
    let hosts: BTreeSet<String> = urls
        .iter()
        .filter_map(|url| url.split_once('/').map(|(host, _)| host.to_string()))
        .collect();
    for host in &hosts {
        urls.insert(format!("{host}/"));
        urls.insert(format!("{host}/.agm-names"));
        urls.insert(format!("{host}/missing.txt"));
    }
    let (view, _, _) = crate::site::open_site(site).unwrap();
    let current = to.join("current");
    let mut answers = Vec::new();
    for url in urls {
        let (host, path) = url.split_once('/').unwrap();
        let expected = match view.lookup(host, path).unwrap() {
            Response::File {
                hash,
                size,
                content_type,
                ..
            } => {
                let mut body = Vec::new();
                std::io::Read::read_to_end(&mut view.open_range(hash, 0, size).unwrap(), &mut body)
                    .unwrap();
                (200, body, content_type)
            }
            Response::Redirect { .. } => (301, Vec::new(), None),
            Response::Gone(_) => (410, Vec::new(), None),
            // The static tree has no blocked log: a plain `404` (B28).
            Response::NotFound | Response::NotCarried { .. } => (404, Vec::new(), None),
            Response::BadRequest => (400, Vec::new(), None),
        };
        assert_eq!(file_server(&current, host, path), expected, "{url}");
        answers.push((url, expected));
    }
    drop(view);
    nginx_answers_as_serve(site, to, &answers);
}

/// A17: nginx, with the configuration `agm static web-config --nginx`
/// writes, gives the status of `agm serve` for every URL of `answers`,
/// and its bytes and content type for a `200`. Skipped when nginx is not
/// installed, unless `AGM_REQUIRE_INTEROP` is set.
fn nginx_answers_as_serve(site: &Path, to: &Path, answers: &[(String, Answer)]) {
    let Some(nginx) = ["nginx", "/usr/sbin/nginx"].into_iter().find(|name| {
        std::process::Command::new(name)
            .arg("-v")
            .output()
            .is_ok_and(|output| output.status.success())
    }) else {
        interop_skipped("nginx is not installed: the static tree was not checked against it");
        return;
    };
    let work = to.with_extension("nginx");
    fs::create_dir_all(work.join("tmp")).unwrap();
    // The log of this run only.
    let _ = fs::remove_file(work.join("access.log"));
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let config = crate::web_config::nginx(&crate::web_config::Nginx {
        store: site,
        to,
        certs: &work.join("certs"),
        listen: &format!("127.0.0.1:{port}"),
        listen_http: None,
        access_log: Some(&work.join("access.log")),
    })
    .unwrap();
    fs::write(work.join("agm.conf"), &config.text).unwrap();
    let (server, log) = start_nginx(nginx, &work, port);
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let tls = tls_client(&site.join(crate::site::CA_DIR).join("ca.pem"));
    let mut failures = Vec::new();
    let hosts = fs::read_to_string(to.join("current/.agm/hosts.txt")).unwrap();
    for (url, (status, body, content_type)) in answers {
        let (host, path) = url.split_once('/').unwrap();
        let Some((got_status, got_body, got_type)) = https_get(&tls, address, host, path) else {
            // nginx has no certificate for a name the site does not serve,
            // and refuses the handshake where agm serve answers 404.
            if *status != 404 || hosts.lines().any(|served| served == host) {
                failures.push(format!(
                    "{url}: agm serve {status}, nginx refused the handshake"
                ));
            }
            continue;
        };
        let same = got_status == *status
            && (*status != 200
                || (got_body == *body
                    && got_type.as_deref()
                        == Some(
                            content_type
                                .as_deref()
                                .unwrap_or(agm_serve::DEFAULT_CONTENT_TYPE),
                        )));
        if !same {
            failures.push(format!(
                "{url}: agm serve {status} {content_type:?}, nginx {got_status} {got_type:?}"
            ));
        }
    }
    drop(server);
    assert!(
        failures.is_empty(),
        "{failures:#?}\n{}\n{}",
        config.text,
        log()
    );
    wishlist_from_nginx_log(site, &work.join("access.log"), &hosts, answers);
}

/// A18: `agm wishlist --from-log` on nginx's access log adds to the
/// wishlist the lines `agm serve` would have written for the same
/// requests: each `404` on a mirrored host.
fn wishlist_from_nginx_log(site: &Path, log: &Path, hosts: &str, answers: &[(String, Answer)]) {
    let wishlist = site.join(crate::site::LOGS_DIR).join("wishlist.log");
    let before = fs::read_to_string(&wishlist).unwrap_or_default();
    let read = crate::site::wishlist_from_log(site, log, None).unwrap();
    let added = fs::read_to_string(&wishlist).unwrap()[before.len()..].to_string();
    let expected: Vec<String> = answers
        .iter()
        .filter(|(url, (status, _, _))| {
            *status == 404
                && hosts
                    .lines()
                    .any(|host| url.starts_with(&format!("{host}/")))
        })
        .map(|(url, _)| {
            let (host, path) = url.split_once('/').unwrap();
            format!("https://{host}{}", request_target(path))
        })
        .collect();
    assert!(!expected.is_empty(), "the requests include misses");
    assert_eq!(
        added.lines().collect::<Vec<_>>(),
        expected,
        "{}",
        read.summary()
    );
    assert_eq!(
        (read.unreadable, read.hostless),
        (0, 0),
        "{}",
        read.summary()
    );
}

/// The request target of the URL path `path`: a `/`, then the path with
/// every byte but the unreserved ones and `/` percent-encoded.
fn request_target(path: &str) -> String {
    let mut target = String::from("/");
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            target.push(char::from(byte));
        } else {
            let _ = std::fmt::Write::write_fmt(&mut target, format_args!("%{byte:02X}"));
        }
    }
    target
}

/// Start `nginx` on `port` with a main configuration in `work` that
/// includes `work/agm.conf`, and wait until it listens; the server, and a
/// reader of its error log.
fn start_nginx(nginx: &str, work: &Path, port: u16) -> (Nginx, impl Fn() -> String) {
    let w = work.display();
    // One process, which a kill stops whole; nothing outside `work`.
    let main = format!(
        "daemon off;\nmaster_process off;\npid {w}/nginx.pid;\nerror_log {w}/error.log;\n\
         events {{}}\nhttp {{\n    access_log off;\n    \
         client_body_temp_path {w}/tmp/body;\n    proxy_temp_path {w}/tmp/proxy;\n    \
         fastcgi_temp_path {w}/tmp/fastcgi;\n    uwsgi_temp_path {w}/tmp/uwsgi;\n    \
         scgi_temp_path {w}/tmp/scgi;\n    include {w}/agm.conf;\n}}\n"
    );
    fs::write(work.join("nginx.conf"), main).unwrap();
    let server = Nginx(
        std::process::Command::new(nginx)
            .arg("-e")
            .arg(work.join("error.log"))
            .arg("-p")
            .arg(work)
            .arg("-c")
            .arg(work.join("nginx.conf"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(std::sync::Mutex::new)
            .unwrap(),
    );
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let error_log = work.join("error.log");
    let log = move || fs::read_to_string(&error_log).unwrap_or_default();
    while std::net::TcpStream::connect(address).is_err() {
        let mut child = server.0.lock().unwrap();
        assert!(
            child.try_wait().unwrap().is_none(),
            "nginx stopped: {}",
            log()
        );
        assert!(
            std::time::Instant::now() < deadline,
            "nginx did not listen: {}",
            log()
        );
        drop(child);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    (server, log)
}

/// An nginx the test started, stopped when the test ends, panic or not.
struct Nginx(std::sync::Mutex<std::process::Child>);

impl Drop for Nginx {
    fn drop(&mut self) {
        let child = self
            .0
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// What `agm serve` answers: status, body and content type.
type Answer = (u16, Vec<u8>, Option<String>);

/// A TLS client that trusts the PEM certificates of `ca`.
fn tls_client(ca: &Path) -> std::sync::Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    for certificate in rustls::pki_types::pem::PemObject::pem_slice_iter(&fs::read(ca).unwrap()) {
        roots.add(certificate.unwrap()).unwrap();
    }
    std::sync::Arc::new(
        rustls::ClientConfig::builder_with_provider(agm_fetch::client::provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

/// One `GET https://{host}/{path}` sent to `address`: the status, the body
/// and the content type.
fn https_get(
    tls: &std::sync::Arc<rustls::ClientConfig>,
    address: std::net::SocketAddr,
    host: &str,
    path: &str,
) -> Option<Answer> {
    use std::io::{Read, Write};
    let name = rustls::pki_types::ServerName::try_from(host.to_string()).unwrap();
    let mut connection = rustls::ClientConnection::new(std::sync::Arc::clone(tls), name).unwrap();
    let mut tcp = std::net::TcpStream::connect(address).unwrap();
    let mut stream = rustls::Stream::new(&mut connection, &mut tcp);
    let target = request_target(path);
    if stream.conn.complete_io(stream.sock).is_err() {
        return None;
    }
    stream
        .write_all(
            format!("GET {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .unwrap();
    let mut raw = Vec::new();
    if let Err(error) = stream.read_to_end(&mut raw) {
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::UnexpectedEof,
            "{host}/{path}: {error}"
        );
    }
    if raw.is_empty() {
        return None;
    }
    let end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap();
    let head = std::str::from_utf8(&raw[..end]).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut content_type = None;
    let mut length = None;
    for line in lines {
        let (name, value) = line.split_once(':').unwrap();
        match name.to_ascii_lowercase().as_str() {
            "content-type" => content_type = Some(value.trim().to_string()),
            "content-length" => length = Some(value.trim().parse::<usize>().unwrap()),
            _ => {}
        }
    }
    let mut body = raw[end + 4..].to_vec();
    if let Some(length) = length {
        body.truncate(length);
    }
    Some((status, body, content_type))
}

/// A12: `current` names the newest generation; `--keep` removes older
/// ones and the pool files only they linked; copies serve the same.
fn static_generations_are_switched_and_pruned(site: &Path, to: &Path) {
    use crate::static_tree::{Link, write};
    let name = |path: &Path| fs::read_link(path).unwrap().display().to_string();
    assert_eq!(name(&to.join("current")), "g000002");
    assert_eq!(
        fs::read_to_string(to.join("current.txt")).unwrap(),
        "g000002\n"
    );
    assert!(to.join("g000001").is_dir(), "two generations are kept");
    let written = write(site, to, Link::Copy, 1).unwrap();
    assert_eq!((written.generation, written.removed), (3, 2), "{written:?}");
    assert_eq!(name(&to.join("current")), "g000003");
    assert!(!to.join("g000001").exists() && !to.join("g000002").exists());
    // The pool holds exactly what the kept generation lists.
    let listed: BTreeSet<String> = fs::read_to_string(to.join("g000003/.agm/blobs.txt"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let pooled: BTreeSet<String> = files_below(&to.join("pool"))
        .iter()
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(pooled, listed);
    // A copy is a file of its own, not a link into the pool.
    let any = to.join("g000003").join(HOST).join("a.txt");
    assert_eq!(fs::read(&any).unwrap(), b"one");
    assert_eq!(
        std::os::unix::fs::MetadataExt::nlink(&fs::metadata(&any).unwrap()),
        1
    );
}

/// A plain file server over a static tree's `current` directory, as the
/// nginx example configures one: `.agm` names denied, holes `410`, a
/// directory URL's `.agm-index`, a directory without its slash
/// redirected, types from `types.txt` or protocol §12.
fn file_server(current: &Path, host: &str, path: &str) -> (u16, Vec<u8>, Option<String>) {
    let list = |name: &str| fs::read_to_string(current.join(".agm").join(name)).unwrap();
    let names: Vec<&str> = path.split('/').filter(|name| !name.is_empty()).collect();
    if names.iter().any(|name| name.starts_with(".agm")) {
        return (404, Vec::new(), None);
    }
    let directory_url = path.is_empty() || path.ends_with('/');
    let mut relative = vec![host];
    relative.extend(&names);
    if directory_url {
        relative.push(crate::static_tree::INDEX_NAME);
    }
    let relative = relative.join("/");
    if list("holes.txt").lines().any(|line| line == relative) {
        return (410, Vec::new(), None);
    }
    let file = current.join(&relative);
    if !directory_url && file.is_dir() {
        return (301, Vec::new(), None);
    }
    match fs::read(&file) {
        Ok(body) => {
            let listed = list("types.txt").lines().find_map(|line| {
                line.strip_prefix(&format!("{relative} "))
                    .map(str::to_string)
            });
            (200, body, listed.or_else(|| agm_serve::content_type(path)))
        }
        Err(_) => (404, Vec::new(), None),
    }
}

/// Every leaf path below the tree `tree`, a `.` entry kept as `.`.
fn tree_paths(store: &Store, tree: Hash) -> Vec<String> {
    let mut paths = Vec::new();
    let mut stack = vec![(tree, String::new())];
    while let Some((hash, prefix)) = stack.pop() {
        match Node::decode(&store.get(&hash).unwrap().expect("a node")).unwrap() {
            Node::Directory(entries) => {
                for entry in entries {
                    let path = if prefix.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{prefix}/{}", entry.name)
                    };
                    match entry.kind {
                        EntryKind::File => paths.push(path),
                        EntryKind::Tree => stack.push((entry.hash, path)),
                    }
                }
            }
            Node::Bucket { children, .. } => {
                stack.extend(
                    children
                        .into_iter()
                        .map(|child| (child.hash, prefix.clone())),
                );
            }
        }
    }
    paths
}

/// Every path of the snapshot `root`, with the answer the site at `site`
/// gives it through the views `agm serve` builds.
fn served(site: &Path, root: Hash) -> Vec<(String, Response)> {
    let paths = snapshot_paths(ImportStore::open(site).unwrap().store(), root);
    let (view, _, _) = crate::site::open_site(site).unwrap();
    paths
        .into_iter()
        .map(|path| {
            let (host, rest) = path.split_once('/').expect("a host");
            let response = view.lookup(host, rest).unwrap();
            (path, response)
        })
        .collect()
}

/// Every file below the tree `tree`, by path, with its content.
fn overlay_files(store: &Store, tree: Hash) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut stack = vec![(tree, String::new())];
    while let Some((hash, prefix)) = stack.pop() {
        let bytes = store.get(&hash).unwrap().expect("a node");
        match Node::decode(&bytes).expect("a node decodes") {
            Node::Directory(entries) => {
                for entry in entries {
                    let path = if prefix.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{prefix}/{}", entry.name)
                    };
                    match entry.kind {
                        EntryKind::File => {
                            let content = store.get(&entry.hash).unwrap().expect("a file");
                            files.insert(path, content);
                        }
                        EntryKind::Tree => stack.push((entry.hash, path)),
                    }
                }
            }
            Node::Bucket { children, .. } => {
                for child in children {
                    stack.push((child.hash, prefix.clone()));
                }
            }
        }
    }
    files
}

/// The hash of the leaf at `path` in the snapshot `root`.
fn leaf(store: &Store, root: Hash, path: &str) -> Hash {
    let bytes = store.get(&root).unwrap().expect("the root");
    let tree = Root::from_cjson(std::str::from_utf8(&bytes).unwrap())
        .unwrap()
        .tree;
    let files = overlay_files(store, tree);
    Hash::of(&files[path])
}

#[test]
fn without_a_dump_the_names_come_from_the_index_files() {
    // A7: a missing db dump is not fatal; the plan names the crates the
    // index files know and says so.
    let dir = std::env::temp_dir().join(format!("agm-e2e-cargo-nodump-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.crates-io]\nkind = \"cargo\"\npins = [\"syn@3\"]\n",
    )
    .unwrap();
    let files: Vec<(String, Vec<u8>)> = cargo_upstream_files()
        .into_iter()
        .filter(|(path, _)| !path.ends_with("db-dump.tar.gz"))
        .collect();
    let upstream = Upstream::start_paths(&dir, 1, &files);
    let online = Online::open(&online_dir).unwrap();
    let repository = online.config.repositories["crates-io"]
        .cargo()
        .expect("a cargo repository")
        .clone();
    let fetcher = upstream.fetcher();
    let synced = agm_online::cargo::sync(
        &online,
        &[&repository],
        SYNC_TIME.parse().unwrap(),
        &fetcher,
    )
    .unwrap();
    assert!(synced.failed.is_empty(), "{:?}", synced.failed);
    assert!(!synced.names, "no dump was read");
    assert!(
        synced.notes.iter().any(|note| note.contains("index files")),
        "{:?}",
        synced.notes
    );
    let lines = agm_online::release::plan(&online, SYNC_TIME).unwrap();
    assert!(lines[0].contains("names from the index files"), "{lines:?}");
    let history = online
        .store
        .snapshots("crates-io")
        .unwrap()
        .expect("a history");
    let root = history.latest().expect("a snapshot").root;
    let names = index_named(&online, root, "index.crates.io/.agm-names");
    assert_eq!(
        std::str::from_utf8(&names).unwrap(),
        "proc-macro2\nquote\nsyn\nunicode-ident\n"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// The bytes of the file at snapshot path `path` in the snapshot `root`.
fn index_named(online: &Online, root: Hash, path: &str) -> Vec<u8> {
    let mut current = {
        let bytes = online.store.get(&root).unwrap().expect("the root");
        let text = std::str::from_utf8(&bytes).expect("CJSON text");
        Root::from_cjson(text).expect("the root parses").tree
    };
    for segment in path.split('/') {
        let bytes = online.store.get(&current).unwrap().expect("a node");
        let node = match Node::decode(&bytes).expect("a node decodes") {
            Node::Directory(entries) => entries
                .into_iter()
                .find(|entry| entry.name == segment)
                .unwrap_or_else(|| panic!("no {segment} in {path}")),
            Node::Bucket { children, .. } => {
                // The bucket layout is keyed by name hash; a lookup walks
                // every child, which is fine for a test-sized tree.
                let found = children.iter().find_map(|child| {
                    let bytes = online.store.get(&child.hash).unwrap().expect("a node");
                    match Node::decode(&bytes).expect("decodes") {
                        Node::Directory(entries) => {
                            entries.into_iter().find(|entry| entry.name == segment)
                        }
                        Node::Bucket { .. } => None,
                    }
                });
                found.unwrap_or_else(|| panic!("no {segment} in {path}"))
            }
        };
        if segment == path.split('/').next_back().unwrap() {
            return online.store.get(&node.hash).unwrap().expect("the leaf");
        }
        current = node.hash;
    }
    unreachable!("the loop returns at the last segment")
}

/// Every file path of the snapshot `root`, in tree order.
fn snapshot_paths(store: &Store, root: Hash) -> Vec<String> {
    let bytes = store.get(&root).unwrap().expect("the root");
    let text = std::str::from_utf8(&bytes).expect("CJSON text");
    let document = Root::from_cjson(text).expect("the root parses");
    let mut paths = Vec::new();
    let mut stack = vec![(document.tree, String::new())];
    while let Some((hash, prefix)) = stack.pop() {
        let bytes = store.get(&hash).unwrap().expect("a node");
        match Node::decode(&bytes).expect("a node decodes") {
            Node::Directory(entries) => {
                for entry in entries {
                    let path = if prefix.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{prefix}/{}", entry.name)
                    };
                    match entry.kind {
                        EntryKind::File => paths.push(path),
                        EntryKind::Tree => stack.push((entry.hash, path)),
                    }
                }
            }
            Node::Bucket { children, .. } => {
                for child in children {
                    stack.push((child.hash, prefix.clone()));
                }
            }
        }
    }
    paths
}

/// B27, the apt grace period (protocol §12): a site that moves from
/// snapshot 1 to 2, where 2 drops a `.deb`, still serves it, from `agm
/// serve` and from the static tree, while `keep` retains 1; never an index
/// of 1; and no longer once 3 arrives and 1 leaves `keep`.
#[test]
fn an_apt_site_serves_a_dropped_deb_while_the_root_that_had_it_is_kept() {
    let dir = agm_testutil::TestDir::new("e2e-grace");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.deb]\nkind = \"apt\"\nmode = \"full\"\n\
         archives = [{ url = \"https://deb.example.org/debian/\", suites = [\"stable\"] }]\n\
         components = [\"main\"]\narch = [\"amd64\"]\nkeyring = \"keyring.asc\"\n\n\
         [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n",
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let site = site(&dir, "a");
    let host = "deb.example.org";
    let dists = "debian/dists/stable";
    let curl_1 = "debian/pool/main/c/curl/curl_1_amd64.deb";
    let curl_2 = "debian/pool/main/c/curl/curl_2_amd64.deb";
    let hello = "debian/pool/main/h/hello/hello_1_amd64.deb";
    let packages_1 = format!("{dists}/main/binary-amd64/Packages-1");
    // One snapshot of `files`, released and imported.
    let mut week = 0;
    let mut next = |files: &[(&str, Vec<u8>)]| {
        week += 1;
        let files = files
            .iter()
            .map(|(path, bytes)| {
                let hash = online.store.insert(&Hash::of(bytes), bytes).unwrap();
                SnapshotFile {
                    path: format!("{host}/{path}"),
                    hash,
                    size: bytes.len() as u64,
                }
            })
            .collect();
        let time = format!("2026-12-{:02}T00:00:00Z", 6 + 7 * week);
        let line = agm_online::release::record(
            &online,
            &time,
            "deb",
            agm_online::release::Planned {
                files,
                upstream_point: format!("week {week}"),
                note: String::new(),
                kind: Kind::Apt,
                view: Some(agm_core::root::View {
                    upstream: "deb".to_string(),
                    suites: vec![format!("https://{host}/{dists}")],
                }),
            },
        )
        .unwrap();
        assert!(line.starts_with(&format!("deb: #{week} ")), "{line}");
        import(&release(&online, &dir, week, &time), &site);
    };
    next(&[
        (&format!("{dists}/InRelease"), b"release 1".to_vec()),
        (&packages_1, b"packages 1".to_vec()),
        (curl_1, b"curl 1".to_vec()),
        (hello, b"hello 1".to_vec()),
    ]);
    next(&[
        (&format!("{dists}/InRelease"), b"release 2".to_vec()),
        (curl_2, b"curl 2".to_vec()),
        (hello, b"hello 1".to_vec()),
    ]);
    let state = ImportStore::open(&site)
        .unwrap()
        .state("deb")
        .unwrap()
        .unwrap();
    assert_eq!((state.seq, state.keep.len()), (2, 2), "1 is kept");
    let to = dir.join("static");
    let check = |expected: &[(&str, Option<&[u8]>)]| grace_answers(&site, &to, host, expected);
    let inrelease = format!("{dists}/InRelease");
    check(&[
        (curl_1, Some(b"curl 1")),
        (curl_2, Some(b"curl 2")),
        (hello, Some(b"hello 1")),
        (&inrelease, Some(b"release 2")),
        (&packages_1, None),
    ]);
    next(&[
        (&format!("{dists}/InRelease"), b"release 3".to_vec()),
        (curl_2, b"curl 2".to_vec()),
        (hello, b"hello 1".to_vec()),
    ]);
    check(&[
        (curl_1, None),
        (curl_2, Some(b"curl 2")),
        (&inrelease, Some(b"release 3")),
        (&packages_1, None),
    ]);
    // And `agm gc` collects the blob only 1 reached.
    let store = ImportStore::open(&site).unwrap();
    store.gc().unwrap();
    assert!(!store.store().contains(&Hash::of(b"curl 1")).unwrap());
    assert!(store.store().contains(&Hash::of(b"curl 2")).unwrap());
}

/// Whether `agm serve` and the static tree of `site`, written to `to`,
/// answer each path of `expected` below `host` with its bytes, or `404`
/// for `None`.
fn grace_answers(site: &Path, to: &Path, host: &str, expected: &[(&str, Option<&[u8]>)]) {
    crate::static_tree::write(site, to, crate::static_tree::Link::Hardlink, 1).unwrap();
    let (view, _, _) = crate::site::open_site(site).unwrap();
    for (path, body) in expected {
        let served = match view.lookup(host, path).unwrap() {
            Response::File { hash, size, .. } => {
                let mut bytes = Vec::new();
                std::io::Read::read_to_end(
                    &mut view.open_range(hash, 0, size).unwrap(),
                    &mut bytes,
                )
                .unwrap();
                Some(bytes)
            }
            Response::NotFound => None,
            other => panic!("{path}: {other:?}"),
        };
        assert_eq!(served.as_deref(), *body, "agm serve: {path}");
        let (status, bytes, _) = file_server(&to.join("current"), host, path);
        match body {
            Some(body) => assert_eq!((status, bytes.as_slice()), (200, *body), "static: {path}"),
            None => assert_eq!(status, 404, "static: {path}"),
        }
    }
}
