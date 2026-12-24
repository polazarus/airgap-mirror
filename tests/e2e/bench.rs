//! The `agm serve` benchmark (task R22): requests a second for small files,
//! MB/s for a large blob, and TLS handshakes a second, with the node cache
//! (R21) and without it.
//!
//! It is an ignored test, run on purpose and in release mode:
//!
//! ```text
//! cargo test --release --test e2e bench -- --ignored --nocapture
//! ```
//!
//! The server is `agm serve`'s own stack (`agm_serve::server::serve` over a
//! `SiteView`-like view of a real store on disk), and the client is a
//! `hyper` HTTP/1.1 client over `tokio-rustls` in the same process, on its
//! own runtime. Client and server share the machine, so the figures are a
//! floor for the server alone. Tunable through the environment:
//!
//! - `AGM_BENCH_SECONDS`: the length of each run (default 5);
//! - `AGM_BENCH_CONNECTIONS`: concurrent connections (default 32);
//! - `AGM_BENCH_SERVER_THREADS`, `AGM_BENCH_CLIENT_THREADS`: worker threads
//!   (default half the cores each);
//! - `AGM_BENCH_FILES`: the number of small files (default 50,000);
//! - `AGM_BENCH_LARGE_MIB`: the size of the large blob (default 256).

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use agm_core::build::{SnapshotFile, SnapshotSpec, build_snapshot};
use agm_core::root::Kind;
use agm_core::store::{Hash, Store};
use agm_serve::http::RequestLog;
use agm_serve::server::CertResolver;
use agm_serve::{Lookup, NodeCache, TreeView};
use hyper::Request;
use hyper::body::Body as _;
use hyper_util::rt::TokioIo;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

const HOST: &str = "index.example";
const LARGE_HOST: &str = "static.example";

struct NoLog;

impl RequestLog for NoLog {
    fn wish(&self, _: &str, _: &str) {}
    fn blocked(&self, _: &str, _: &str, _: agm_serve::http::Blocked) {}
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// A small, fast, deterministic generator: the paths requested.
struct XorShift(u64);

impl XorShift {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % n as u64).unwrap()
    }
}

/// The small files, laid out like the cargo sparse index
/// (`index.example/se/rd/serde-<n>`), and one large blob.
fn build(store: &Store, files: usize, large_mib: usize) -> (Hash, Vec<String>) {
    let mut entries = Vec::new();
    let mut paths = Vec::new();
    for n in 0..files {
        let name = format!("crate{n:06}");
        let path = format!("{}/{}/{name}", &name[5..7], &name[7..9]);
        let body = format!("{{\"name\":\"{name}\",\"vers\":\"1.0.{n}\"}}\n").repeat(8);
        let bytes = body.as_bytes();
        entries.push(SnapshotFile {
            path: format!("{HOST}/{path}"),
            hash: store.insert(&Hash::of(bytes), bytes).unwrap(),
            size: bytes.len() as u64,
        });
        paths.push(format!("/{path}"));
    }
    let large: Vec<u8> = (0..large_mib * 1024 * 1024)
        .map(|index| u8::try_from(index % 251).unwrap())
        .collect();
    entries.push(SnapshotFile {
        path: format!("{LARGE_HOST}/large.bin"),
        hash: store.insert(&Hash::of(&large), &large).unwrap(),
        size: large.len() as u64,
    });
    let root = build_snapshot(
        store,
        &SnapshotSpec {
            repository: "bench".to_string(),
            kind: Kind::Http,
            seq: 1,
            created: "2026-12-11T00:00:00Z".to_string(),
            upstream_point: "bench".to_string(),
            parent: None,
            files: entries,
            view: None,
        },
    )
    .unwrap();
    (root, paths)
}

struct Server {
    /// Kept so that the server's threads run until the bench drops it.
    _runtime: tokio::runtime::Runtime,
    address: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    fn start(view: Arc<dyn Lookup>, ca: agm_pki::Ca, threads: usize) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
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
            _runtime: runtime,
            address,
            task,
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

type Sender = hyper::client::conn::http1::SendRequest<String>;

async fn connect(tls: &TlsConnector, address: SocketAddr, host: &str) -> Sender {
    let tcp = TcpStream::connect(address).await.unwrap();
    tcp.set_nodelay(true).unwrap();
    let name = ServerName::try_from(host.to_string()).unwrap();
    let stream = tls.connect(name, tcp).await.unwrap();
    let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    sender
}

/// GET `path`, read the whole body, and return its length.
async fn get(sender: &mut Sender, host: &str, path: &str) -> u64 {
    sender.ready().await.unwrap();
    let request = Request::get(path)
        .header("host", host)
        .body(String::new())
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), 200, "{host}{path}");
    let mut body = response.into_body();
    let mut length = 0;
    while let Some(frame) =
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx)).await
    {
        if let Ok(data) = frame.unwrap().into_data() {
            length += data.len() as u64;
        }
    }
    length
}

#[derive(Clone, Copy)]
enum Load {
    /// Random small files over keep-alive connections.
    Small,
    /// The large blob, over and over.
    Large,
    /// A small file over a new connection each time: handshakes.
    Handshakes,
}

struct Client {
    runtime: tokio::runtime::Runtime,
    tls: TlsConnector,
}

impl Client {
    fn new(ca_pem: &str, threads: usize) -> Self {
        let mut roots = rustls::RootCertStore::empty();
        for certificate in CertificateDer::pem_slice_iter(ca_pem.as_bytes()) {
            roots.add(certificate.unwrap()).unwrap();
        }
        #[allow(
            deprecated,
            reason = "ring's provider is deprecated only for lacking post-quantum key \
                      exchange; decision 21 keeps it (DESIGN §12), as client.rs does"
        )]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Self {
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(threads)
                .enable_all()
                .build()
                .unwrap(),
            tls: TlsConnector::from(Arc::new(config)),
        }
    }

    /// Run `load` with `connections` workers for `seconds`: requests and
    /// bytes a second.
    fn run(
        &self,
        load: Load,
        address: SocketAddr,
        paths: &Arc<Vec<String>>,
        connections: usize,
        seconds: u64,
    ) -> (f64, f64) {
        let requests = Arc::new(AtomicU64::new(0));
        let bytes = Arc::new(AtomicU64::new(0));
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let started = Instant::now();
        self.runtime.block_on(async {
            let mut workers = Vec::new();
            for worker in 0..connections {
                let tls = self.tls.clone();
                let paths = Arc::clone(paths);
                let requests = Arc::clone(&requests);
                let bytes = Arc::clone(&bytes);
                workers.push(tokio::spawn(async move {
                    let mut random = XorShift(0x9e37_79b9_7f4a_7c15 ^ (worker as u64 + 1));
                    let host = match load {
                        Load::Large => LARGE_HOST,
                        Load::Small | Load::Handshakes => HOST,
                    };
                    let mut sender = connect(&tls, address, host).await;
                    while Instant::now() < deadline {
                        let read = match load {
                            Load::Small => {
                                let path = &paths[random.below(paths.len())];
                                get(&mut sender, HOST, path).await
                            }
                            Load::Large => get(&mut sender, LARGE_HOST, "/large.bin").await,
                            Load::Handshakes => {
                                let mut fresh = connect(&tls, address, HOST).await;
                                let path = &paths[random.below(paths.len())];
                                get(&mut fresh, HOST, path).await
                            }
                        };
                        requests.fetch_add(1, Ordering::Relaxed);
                        bytes.fetch_add(read, Ordering::Relaxed);
                    }
                }));
            }
            for worker in workers {
                worker.await.unwrap();
            }
        });
        let elapsed = started.elapsed().as_secs_f64();
        #[allow(clippy::cast_precision_loss, reason = "rates for a report")]
        (
            requests.load(Ordering::Relaxed) as f64 / elapsed,
            bytes.load(Ordering::Relaxed) as f64 / elapsed,
        )
    }
}

#[test]
#[ignore = "a benchmark: run it with --release --ignored --nocapture"]
fn bench_serve() {
    let cores = std::thread::available_parallelism().map_or(2, std::num::NonZero::get);
    let half = u64::try_from((cores / 2).max(1)).unwrap();
    let seconds = setting("AGM_BENCH_SECONDS", 5);
    let connections = usize::try_from(setting("AGM_BENCH_CONNECTIONS", 32)).unwrap();
    let server_threads = usize::try_from(setting("AGM_BENCH_SERVER_THREADS", half)).unwrap();
    let client_threads = usize::try_from(setting("AGM_BENCH_CLIENT_THREADS", half)).unwrap();
    let files = usize::try_from(setting("AGM_BENCH_FILES", 50_000)).unwrap();
    let large_mib = usize::try_from(setting("AGM_BENCH_LARGE_MIB", 256)).unwrap();

    let dir = agm_testutil::TestDir::new("bench-serve");
    let store = Arc::new(Store::open(&dir).unwrap());
    let built = Instant::now();
    let (root, paths) = build(&store, files, large_mib);
    let paths = Arc::new(paths);
    println!(
        "store: {files} small files and {large_mib} MiB, built in {:.1} s",
        built.elapsed().as_secs_f64()
    );
    println!(
        "machine: {cores} cores; server {server_threads} threads, client {client_threads}, \
         {connections} connections, {seconds} s a run"
    );
    for (label, budget) in [
        (
            "node cache, the default budget",
            agm_serve::cache::DEFAULT_BUDGET,
        ),
        ("no node cache", 0),
    ] {
        let cache = Arc::new(NodeCache::new(budget));
        let view: Arc<dyn Lookup> = Arc::new(
            TreeView::open(Arc::clone(&store), root)
                .unwrap()
                .with_cache(Arc::clone(&cache)),
        );
        let ca = agm_pki::Ca::generate("bench CA", 30, None).unwrap();
        let client = Client::new(&ca.certificate_pem(), client_threads);
        let server = Server::start(view, ca, server_threads);
        let (rate, _) = client.run(Load::Small, server.address, &paths, connections, seconds);
        let stats = cache.stats();
        println!(
            "{label}: small files {rate:>9.0} requests/s  (cache: {} hits, {} misses, {} nodes)",
            stats.hits, stats.misses, stats.nodes
        );
        if budget != 0 {
            let large_connections = connections.min(4);
            let (rate, bytes) = client.run(
                Load::Large,
                server.address,
                &paths,
                large_connections,
                seconds,
            );
            println!(
                "{label}: large blob  {:>9.0} MB/s        ({rate:.1} requests/s, {large_connections} connections)",
                bytes / 1e6
            );
            let (rate, _) = client.run(
                Load::Handshakes,
                server.address,
                &paths,
                connections,
                seconds,
            );
            println!("{label}: handshakes  {rate:>9.0} /s");
        }
        drop(server);
    }
}
