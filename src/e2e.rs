//! The phase 1a end-to-end test (DESIGN §11.3): one online directory, two
//! offline stores and a third that joins by a seed, exchanging weekly
//! releases through the commands' own functions, against an HTTPS upstream.

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agm_core::build::{SnapshotFile, SnapshotSpec, build_snapshot};
use agm_core::root::Kind;
use agm_core::store::{Hash, Store};
use agm_import::ImportStore;
use agm_serve::http::RequestLog;
use agm_serve::server::CertResolver;
use agm_serve::{Lookup, TreeView};
use agm_src_http::{FetchSpec, fetch};

use crate::client::HttpFetcher;
use crate::online::{CONFIG_FILE, Online};
use crate::online_cmds::{ExportKind, export, plan, sync};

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
    fn blocked(&self, _: &str, _: &str, _: &Hash) {}
}

impl Upstream {
    fn start(dir: &Path, generation: u64, files: &[(&str, Vec<u8>)]) -> Self {
        let store_dir = dir.join(format!("upstream-{generation}"));
        let store = Arc::new(Store::open(&store_dir).unwrap());
        let files = files
            .iter()
            .map(|(name, bytes)| SnapshotFile {
                path: format!("{HOST}/{name}"),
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

    fn fetcher(&self) -> HttpFetcher {
        HttpFetcher::new(Some(&self.ca_file), Some(self.address)).unwrap()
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
    let report = sync(&online, &mut upstream.fetcher()).unwrap();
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
    sync(&online, &mut upstream.fetcher()).unwrap();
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
    sync(&online, &mut upstream.fetcher()).unwrap();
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
        let report = sync(&online, &mut upstream.fetcher()).unwrap();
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

    for site in [&site_a, &site_b] {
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
    let log = crate::site::FileLog::open(site_b, view.hosts().unwrap()).unwrap();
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
    let mut client = HttpFetcher::new(
        Some(&site_b.join(crate::site::CA_DIR).join("ca.pem")),
        Some(address),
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
        fetch(&mut client, &spec, &mut body).unwrap();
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
    let resumed =
        agm_src_http::fetch_resumable(&mut client, &spec, held, &mut body, |_| Ok(())).unwrap();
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
    let error = fetch(&mut client, &spec, &mut Vec::new()).unwrap_err();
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
    let mut client = HttpFetcher::new(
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
    let result = fetch(&mut client, &spec, &mut body).map(|_| body);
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
    sync(&online, &mut upstream.fetcher()).unwrap();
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
    assert_eq!(
        get(&site_a, "a.txt"),
        Err(agm_src_http::FetchError::Status { status: 410 })
    );

    // The intact copy, imported late, fills the holes.
    import(&week1, &site_a);
    assert_eq!((seq(&site_a), missing(&site_a)), (1, 0));
    assert_eq!(get(&site_a, "a.txt").unwrap(), b"one");
    assert_eq!(get(&site_a, "big.bin").unwrap(), big(0));

    // Release 2; then release 1 again, replayed: it is ignored and the
    // site stays at #2.
    let upstream = Upstream::start(&dir, 2, &[("a.txt", b"two".to_vec()), ("big.bin", big(0))]);
    sync(&online, &mut upstream.fetcher()).unwrap();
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
