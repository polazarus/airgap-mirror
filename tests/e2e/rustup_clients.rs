//! Real rustup, over loopback only. F6: against a site synced, exported and
//! imported by agm, whole and with holes. R81: the fixture proof, a tiny
//! artificial v2 manifest and valid rust-installer-v3 component archives are
//! served as a generic HTTP snapshot. Real rustup uses its default
//! `static.rust-lang.org` URL through the loopback CONNECT proxy and trusts
//! the snapshot CA; no distribution-server override or fixture cache exists.

use std::sync::Mutex;

use agm_core::store::BlobReader;

use super::serving::connect_proxy;
use super::*;

const HOST: &str = "x86_64-unknown-linux-gnu";
const TARGET: &str = "wasm32-unknown-unknown";
const VERSION: &str = "1.0.0";
const DATE: &str = "2026-01-02";
const DIST_HOST: &str = "static.rust-lang.org";

/// Lookup URLs and the actual blob-body bytes opened for them. HEAD/304
/// responses never reach `open_range` and add nothing; a range adds only its
/// length. One total avoids misattributing concurrent requests for one blob.
#[derive(Default)]
struct RequestStats {
    requests: Vec<String>,
    served_bytes: u64,
}

/// A generic HTTP snapshot whose lookups and response bodies are measured.
struct Counted {
    view: TreeView,
    requests: Arc<Mutex<RequestStats>>,
}

impl Lookup for Counted {
    fn lookup(&self, host: &str, path: &str) -> Result<Response, agm_serve::Error> {
        let response = self.view.lookup(host, path)?;
        self.requests
            .lock()
            .unwrap()
            .requests
            .push(format!("{host}/{}", path.trim_start_matches('/')));
        Ok(response)
    }

    fn open_range(
        &self,
        hash: Hash,
        offset: u64,
        len: u64,
    ) -> Result<std::io::Take<BlobReader>, agm_serve::Error> {
        let reader = self.view.open_range(hash, offset, len)?;
        self.requests.lock().unwrap().served_bytes += len;
        Ok(reader)
    }
}

/// The loopback generic HTTP site and its request log.
struct Site {
    address: SocketAddr,
    ca_file: PathBuf,
    requests: Arc<Mutex<RequestStats>>,
    _runtime: tokio::runtime::Runtime,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Site {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Serve `files`, whose paths start with their host, as one `http` snapshot.
fn serve(dir: &Path, files: &[(String, Vec<u8>)]) -> Site {
    let store = Arc::new(Store::open(&dir.join("store")).unwrap());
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
            repository: "rustup-fixture".to_string(),
            kind: Kind::Http,
            seq: 1,
            created: "2026-01-02T00:00:00Z".to_string(),
            upstream_point: "R81 artificial fixture".to_string(),
            parent: None,
            files,
            view: None,
        },
    )
    .unwrap();
    let view = TreeView::open(Arc::clone(&store), root).unwrap();
    let requests = Arc::new(Mutex::new(RequestStats::default()));
    let counted = Counted {
        view,
        requests: Arc::clone(&requests),
    };
    let ca = agm_pki::Ca::generate("R81 rustup fixture CA", 30, None).unwrap();
    let ca_file = dir.join("ca.pem");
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
            Arc::new(agm_serve::server::CertResolver::new(ca, 30)),
            Arc::new(counted),
            Arc::new(NoLog),
        )
        .await;
    });
    Site {
        address,
        ca_file,
        requests,
        _runtime: runtime,
        task,
    }
}

/// The first line of `rustup --version`, or `None`, the test skipped, when
/// rustup is not installed.
fn rustup_version() -> Option<String> {
    match std::process::Command::new("rustup")
        .arg("--version")
        .output()
    {
        Ok(output) if output.status.success() => Some(
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .next()
                .unwrap_or("rustup")
                .to_string(),
        ),
        Ok(output) => panic!("rustup --version failed: {output:?}"),
        Err(_) => {
            interop_skipped("rustup is not installed: the tiny rustup client test is skipped");
            None
        }
    }
}

/// Run real rustup with its own home below `dir`, trusting only `ca` and
/// reaching every host name through `proxy`. No mirror variable is set.
fn rustup(dir: &Path, ca: &Path, proxy: SocketAddr, args: &[&str]) -> std::process::Output {
    let empty_certs = dir.join("empty-certs");
    fs::create_dir_all(&empty_certs).unwrap();
    let proxy = format!("http://{proxy}");
    let mut command = std::process::Command::new("rustup");
    command
        .args(args)
        .env("RUSTUP_HOME", dir.join("rustup-home"))
        .env("CARGO_HOME", dir.join("cargo-home"))
        .env("NO_PROXY", "")
        .env("no_proxy", "")
        .env("SSL_CERT_FILE", ca)
        .env("SSL_CERT_DIR", &empty_certs)
        .env("CURL_CA_BUNDLE", ca);
    for name in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        command.env(name, &proxy);
    }
    for name in [
        "HTTP_PROXY",
        "http_proxy",
        "RUSTUP_DIST_SERVER",
        "RUSTUP_DIST_ROOT",
        "RUSTUP_UPDATE_ROOT",
        "RUSTUP_VERSION",
        "RUSTUP_TOOLCHAIN",
    ] {
        command.env_remove(name);
    }
    command.output().unwrap()
}

/// Assert `output` succeeded, with what it printed.
fn assert_success(output: &std::process::Output) {
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// F6: real rustup against a site that a rustup repository was synced,
/// planned, exported, signed and imported into, by the commands its setup
/// page shows. Then with holes: what `agm holes --affected` reports broken
/// fails, and what it does not report still installs.
#[test]
fn real_rustup_uses_an_imported_site_from_its_setup_page() {
    if rustup_version().is_none() {
        return;
    }
    let dir = agm_testutil::TestDir::new("e2e-rustup-client-site");
    let generated = agm_src_rustup::testing::pipeline_fixture();
    assert!(generated.total_bytes < 64 * 1024, "the fixture stays tiny");
    let (online, _, _) = super::rustup::sync_plan(dir.path(), "online", &generated.files);
    let built = export(
        &online,
        &ExportKind::Seed,
        &dir.path().join("seed"),
        SYNC_TIME,
        0,
    )
    .unwrap();
    agm_site::testing::sign(&built[0].path);
    let site = super::rustup::site(dir.path(), "site");
    import(&built[0].path, &site);
    let ca = site.join(agm_site::site::CA_DIR).join("ca.pem");

    let (https, _http, runtime) = super::setup::serve_site(&site);
    let proxy = connect_proxy(https);
    let page = super::serving::https_get(
        &super::serving::tls_client(&ca),
        https,
        "static.rust-lang.org",
        ".agm/",
    )
    .unwrap()
    .1;
    let page = String::from_utf8(page).unwrap();
    let shown = page
        .split("<pre>rustup ")
        .nth(1)
        .and_then(|rest| rest.split("</pre>").next())
        .expect("the page shows a rustup command");
    let mut install: Vec<&str> = shown.split(' ').collect();
    assert_eq!(install[..3], ["toolchain", "install", "stable"], "{shown}");
    install.push("--no-self-update");
    let client = dir.path().join("client");
    assert_success(&rustup(&client, &ca, proxy, &install));
    let add = ["target", "add", TARGET, "--toolchain", "stable"];
    assert_success(&rustup(&client, &ca, proxy, &add));
    let toolchain = client.join(format!("rustup-home/toolchains/stable-{HOST}"));
    assert!(toolchain.join("bin/rustc").is_file());
    let target = toolchain.join("lib/rustlib").join(TARGET);
    assert!(target.join("lib/libstd.rlib").is_file());
    drop(runtime);

    // The newer release loses its target, the older one its compiler.
    let lost = [
        format!("{DIST_HOST}/dist/2026-02-03/rust-std-1.1.0-{TARGET}.tar.xz"),
        format!("{DIST_HOST}/dist/2026-01-02/rustc-1.0.0-{HOST}.tar.xz"),
    ];
    let hashes: Vec<Hash> = generated
        .files
        .iter()
        .filter(|(path, _)| lost.contains(path))
        .map(|(_, bytes)| Hash::of(bytes))
        .collect();
    assert_eq!(hashes.len(), 2);
    {
        let store = agm_import::ImportStore::open(&site).unwrap();
        let mut state = store.state("r").unwrap().unwrap();
        state.missing = hashes;
        state.missing.sort();
        fs::write(
            site.join(agm_import::import::STATE_DIR).join("r.json"),
            state.to_cjson().unwrap(),
        )
        .unwrap();
    }
    let affected = agm_site::holes::affected_lines(&site, "r").unwrap();
    let reported = |line: &str| affected.iter().any(|found| found.starts_with(line));
    assert!(reported(&format!("affected target stable {TARGET} ")));
    assert!(reported(&format!("affected toolchain 1.0.0 {HOST} ")));
    assert!(!reported("affected toolchain stable "), "{affected:#?}");

    let (https, _http, runtime) = super::setup::serve_site(&site);
    let proxy = connect_proxy(https);
    let client = dir.path().join("client-holes");
    assert_success(&rustup(&client, &ca, proxy, &install));
    assert!(!rustup(&client, &ca, proxy, &add).status.success());
    let old = [
        "toolchain",
        "install",
        "1.0.0",
        "--profile",
        "minimal",
        "--no-self-update",
    ];
    assert!(!rustup(&client, &ca, proxy, &old).status.success());
    drop(runtime);
}

/// R81: real rustup installs the tiny toolchain and adds its tiny target.
/// Every connection is forced through the loopback CONNECT proxy, the
/// default distribution hostname is not overridden, and `--no-self-update`
/// keeps the installer/self-update paths out of this proof.
#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one install/target proof and its hermetic client environment"
)]
fn real_rustup_installs_tiny_toolchain_and_target() {
    let Some(version) = rustup_version() else {
        return;
    };
    let studied_version = version
        .strip_prefix("rustup ")
        .and_then(|rest| rest.split_whitespace().next())
        == Some("1.29.4");
    let generated = agm_src_rustup::testing::client_fixture();
    assert_eq!(
        generated.files,
        agm_src_rustup::testing::client_fixture().files,
        "fixture is deterministic"
    );
    assert!(generated.total_bytes < 16 * 1024 * 1024);
    assert!(generated.studied_downloaded_bytes < 16 * 1024 * 1024);
    let dir = agm_testutil::TestDir::new("e2e-rustup-tiny");
    let site = serve(dir.path(), &generated.files);
    let proxy = connect_proxy(site.address);
    let run = |args: &[&str]| rustup(dir.path(), &site.ca_file, proxy, args);
    let output = run(&[
        "toolchain",
        "install",
        VERSION,
        "--profile",
        "minimal",
        "--no-self-update",
    ]);
    assert_success(&output);
    let output = run(&[
        "target",
        "add",
        TARGET,
        "--toolchain",
        &format!("{VERSION}-{HOST}"),
    ]);
    assert_success(&output);
    let toolchain = dir
        .path()
        .join("rustup-home")
        .join("toolchains")
        .join(format!("{VERSION}-{HOST}"));
    assert!(toolchain.join("bin/rustc").is_file());
    assert!(
        toolchain
            .join("lib/rustlib")
            .join(TARGET)
            .join("lib/libstd.rlib")
            .is_file()
    );

    let stats = site.requests.lock().unwrap();
    let requests = &stats.requests;
    let served_bytes = stats.served_bytes;
    let urls = requests.iter().map(String::as_str).collect::<BTreeSet<_>>();
    assert!(requests.len() <= 100, "{requests:#?}");
    assert!(served_bytes <= 16 * 1024 * 1024, "{served_bytes}");
    if studied_version {
        let expected = BTreeSet::from([
            format!("{DIST_HOST}/dist/channel-rust-{VERSION}.toml.sha256"),
            format!("{DIST_HOST}/dist/channel-rust-{VERSION}.toml"),
            format!("{DIST_HOST}/dist/{DATE}/cargo-{VERSION}-{HOST}.tar.xz"),
            format!("{DIST_HOST}/dist/{DATE}/rustc-{VERSION}-{HOST}.tar.xz"),
            format!("{DIST_HOST}/dist/{DATE}/rust-std-{VERSION}-{HOST}.tar.xz"),
            format!("{DIST_HOST}/dist/{DATE}/rust-std-{VERSION}-{TARGET}.tar.xz"),
        ]);
        assert_eq!(requests.len(), 6, "{requests:#?}");
        assert_eq!(
            urls,
            expected.iter().map(String::as_str).collect(),
            "{requests:#?}"
        );
        assert_eq!(
            served_bytes,
            u64::try_from(generated.studied_downloaded_bytes).unwrap()
        );
    }
    let sequence = if studied_version {
        "exact six paths asserted for 1.29.4"
    } else {
        "exact sequence is version-dependent; success and ceilings asserted"
    };
    eprintln!(
        "{version}: tiny install + target add used {} loopback requests and {served_bytes} actual served response bytes; {sequence}; generated fixture {} bytes, xz components {:?}",
        requests.len(),
        generated.total_bytes,
        generated.xz_sizes
    );
}
