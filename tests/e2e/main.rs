//! The end-to-end tests (DESIGN §11.3), by flow (R60), outside the binary
//! (R69): online directories and sites exchanging releases through
//! `agm-online` and `agm-site`, against an HTTPS upstream. This module
//! holds what they share: the fake upstream, a site, a release and an
//! import. The flows are its modules:
//! `git` (bundles and bare repositories), `releases` (weekly releases, split
//! volumes, holes, key rotation),
//! `landing` (the landing directory, media, bootstrap), `cargo`, `pypi`, `serving`
//! (the static tree, nginx, the proxy), `apt_site` and `apt_clients` (the
//! real `apt`). Beside them, run on purpose in release mode: the scale
//! checks (`scale`, C5, B9, B11), over the shrunk Debian suites
//! (`shrunk`), and the `agm serve` benchmark (`bench`).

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
mod apt_fetch;
mod apt_site;
mod bench;
mod cargo;
mod feedback;
mod git;
mod github_release;
mod landing;
mod popularity;
mod pypi;
mod pypi_clients;
mod pypi_holes;
mod releases;
mod replay;
mod rustup;
mod rustup_clients;
mod scale;
mod serving;
mod setup;
mod shrunk;
mod split;
mod uv;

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
    agm_site::site::init(&site, name).unwrap();
    agm_site::testing::trust(&site);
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
    agm_site::testing::sign(&built[0].path);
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
    let report = agm_site::import::run(volume, site, true).unwrap();
    assert!(report.ok(), "{:?}", report.notes);
}

/// Import the volume in `volume` into `site` as `agm import` does, ending
/// the run (protocol §6.3 step 8), and return how it ended.
fn import_run(volume: &Path, site: &Path) -> agm_site::import::Ended {
    let run = agm_site::import::run_all(
        &[volume.to_path_buf()],
        site,
        true,
        jiff::SignedDuration::from_hours(90 * 24),
        None,
        agm_site::DEFAULT_MAX_MANIFEST,
        jiff::Timestamp::now(),
    )
    .unwrap();
    for (_, report) in &run.volumes {
        let report = report.as_ref().unwrap();
        assert!(report.ok(), "{:?}", report.notes);
    }
    run.ended.unwrap()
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
    get_host(site, HOST, name)
}

/// [`get`] for another served host, used by the GitHub release flow.
fn get_host(site: &Path, host: &str, name: &str) -> Result<Vec<u8>, agm_src_http::FetchError> {
    let (view, resolver, _) = agm_site::site::open_site(site).unwrap();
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
        Some(&site.join(agm_site::site::CA_DIR).join("ca.pem")),
        Some(address),
    )
    .unwrap();
    let spec = FetchSpec {
        url: format!("https://{host}/{name}"),
        etag: None,
        last_modified: None,
        expected_sha256: None,
        range_from: 0,
        if_range: None,
        github: None,
        lfs: None,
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

/// Report an interop check skipped for a missing or too old tool, or fail
/// when `$AGM_REQUIRE_INTEROP` is set, as in CI.
fn interop_skipped(reason: &str) {
    assert!(
        std::env::var_os("AGM_REQUIRE_INTEROP").is_none(),
        "AGM_REQUIRE_INTEROP is set: {reason}"
    );
    eprintln!("{reason}");
}
