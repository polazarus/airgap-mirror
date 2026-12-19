//! R81's hermetic phase-3 fixture proof, without implementing F3: a tiny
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
    let version = match std::process::Command::new("rustup")
        .arg("--version")
        .output()
    {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .unwrap_or("rustup")
            .to_string(),
        Ok(output) => panic!("rustup --version failed: {output:?}"),
        Err(_) => {
            interop_skipped("rustup is not installed: the tiny rustup client test is skipped");
            return;
        }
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
    let rustup_home = dir.path().join("rustup-home");
    let cargo_home = dir.path().join("cargo-home");
    let empty_certs = dir.path().join("empty-certs");
    fs::create_dir_all(&empty_certs).unwrap();
    let run = |args: &[&str]| {
        let mut command = std::process::Command::new("rustup");
        command
            .args(args)
            .env("RUSTUP_HOME", &rustup_home)
            .env("CARGO_HOME", &cargo_home)
            .env("HTTPS_PROXY", format!("http://{proxy}"))
            .env("https_proxy", format!("http://{proxy}"))
            .env("ALL_PROXY", format!("http://{proxy}"))
            .env("all_proxy", format!("http://{proxy}"))
            .env("NO_PROXY", "")
            .env("no_proxy", "")
            .env("SSL_CERT_FILE", &site.ca_file)
            .env("SSL_CERT_DIR", &empty_certs)
            .env("CURL_CA_BUNDLE", &site.ca_file)
            .env_remove("HTTP_PROXY")
            .env_remove("http_proxy")
            .env_remove("RUSTUP_DIST_SERVER")
            .env_remove("RUSTUP_DIST_ROOT")
            .env_remove("RUSTUP_UPDATE_ROOT")
            .env_remove("RUSTUP_VERSION")
            .env_remove("RUSTUP_TOOLCHAIN");
        command.output().unwrap()
    };
    let output = run(&[
        "toolchain",
        "install",
        VERSION,
        "--profile",
        "minimal",
        "--no-self-update",
    ]);
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let output = run(&[
        "target",
        "add",
        TARGET,
        "--toolchain",
        &format!("{VERSION}-{HOST}"),
    ]);
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let toolchain = rustup_home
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
