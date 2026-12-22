//! F2's recorded-L1 GitHub release flow: sync, plan, export, import and
//! direct offline serving. The mock fetcher is the only upstream; no test
//! uses the live API, an asset host or any other network namespace.

use std::collections::BTreeMap;
use std::io;

use agm_import::ImportStore;
use agm_src_http::{BoxBody, FetchError, FetchSpec, Fetcher, GithubRequest, Headers, ReadBody};

use super::*;

const API: &str = "https://api.github.com/repos/BurntSushi/ripgrep/releases/tags/16.0.0";
const ASSET: &str = "https://github.com/BurntSushi/ripgrep/releases/download/16.0.0/ripgrep-16.0.0-aarch64-apple-darwin.tar.gz.sha256";
const PATH: &str =
    "BurntSushi/ripgrep/releases/download/16.0.0/ripgrep-16.0.0-aarch64-apple-darwin.tar.gz.sha256";
const JSON: &[u8] = include_bytes!("../../crates/agm-src-ghrel/tests/fixtures/ripgrep-16.0.0.json");
const BYTES: &[u8] = include_bytes!(
    "../../crates/agm-src-ghrel/tests/fixtures/ripgrep-16.0.0-aarch64-apple-darwin.tar.gz.sha256"
);

/// A fetcher answering recorded URLs, `404` for any other.
pub(super) struct Recorded(pub(super) BTreeMap<String, Vec<u8>>);

impl Fetcher for Recorded {
    fn get(
        &self,
        spec: &FetchSpec,
    ) -> impl Future<Output = Result<(Headers, BoxBody<'_>), FetchError>> {
        let body = self.0.get(&spec.url).cloned();
        let headers = Headers {
            etag: None,
            last_modified: None,
            content_length: body.as_ref().map(|body| body.len() as u64),
            range_start: None,
            status: if body.is_some() { 200 } else { 404 },
            extra: BTreeMap::new(),
        };
        std::future::ready(Ok((
            headers,
            Box::pin(ReadBody(io::Cursor::new(body.unwrap_or_default()))) as BoxBody<'_>,
        )))
    }
}

/// A loopback upstream that redirects API and asset URLs and records every
/// request. It lets the real `HttpFetcher` prove hop counts without internet.
struct RedirectUpstream {
    store: Arc<Store>,
    asset_hash: Hash,
    requests: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Lookup for RedirectUpstream {
    fn lookup(&self, host: &str, path: &str) -> Result<Response, agm_serve::Error> {
        self.requests
            .lock()
            .unwrap()
            .push(format!("{host}/{}", path.trim_start_matches('/')));
        if host == "storage.example" {
            return Ok(Response::File {
                hash: self.asset_hash,
                size: 3,
                content_type: None,
                last_modified: None,
            });
        }
        let location = if host == "api.github.com" {
            "https://example.com/never-request-this"
        } else {
            "https://storage.example/asset"
        };
        Ok(Response::Redirect {
            location: location.to_string(),
        })
    }

    fn open_range(
        &self,
        hash: Hash,
        offset: u64,
        len: u64,
    ) -> Result<std::io::Take<agm_core::store::BlobReader>, agm_serve::Error> {
        use std::io::{Read, Seek, SeekFrom};
        let mut reader = self
            .store
            .open_blob(&hash)?
            .ok_or(agm_serve::Error::MissingBlob(hash))?;
        let end = offset
            .checked_add(len)
            .ok_or(agm_serve::Error::MissingBlob(hash))?;
        if end > reader.len() {
            return Err(agm_serve::Error::MissingBlob(hash));
        }
        reader
            .seek(SeekFrom::Start(offset))
            .map_err(|error| agm_serve::Error::Store(error.into()))?;
        Ok(reader.take(len))
    }
}

fn site(dir: &Path, name: &str) -> PathBuf {
    let site = dir.join(name);
    agm_site::site::init(&site, name).unwrap();
    agm_site::testing::trust(&site);
    ImportStore::open(&site)
        .unwrap()
        .set_structural_missing("assets", &[])
        .unwrap();
    site
}

#[test]
fn recorded_asset_sync_plan_export_import_and_serve_offline() {
    let dir = agm_testutil::TestDir::new("e2e-github-release");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.assets]\nkind = \"github-release\"\n\
         assets = { \"BurntSushi/ripgrep\" = { tags = \"16.0.0\", files = [\"*aarch64-apple-darwin.tar.gz.sha256\"] } }\n",
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let upstream = Recorded(BTreeMap::from([
        (API.to_string(), JSON.to_vec()),
        (ASSET.to_string(), BYTES.to_vec()),
    ]));
    let report = agm_online::sync::sync_with_github_token(
        &online,
        SYNC_TIME.parse().unwrap(),
        &Engine::new(upstream).unwrap(),
        None,
    )
    .unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!(report.fetched, 1, "exactly the one recorded asset");
    let lines = plan(&online, SYNC_TIME).unwrap();
    assert!(lines[0].starts_with("assets: #1 "), "{lines:?}");
    let history = online.store.snapshots("assets").unwrap().unwrap();
    let root = history.latest().unwrap().root;
    let root_bytes = online.store.get(&root).unwrap().unwrap();
    let root_doc = Root::from_cjson(std::str::from_utf8(&root_bytes).unwrap()).unwrap();
    assert_eq!(root_doc.kind, Kind::GithubRelease);
    assert_eq!(root_doc.files, 1);
    assert_eq!(root_doc.bytes, 109);
    assert_eq!(
        root_doc.view.unwrap().repositories,
        ["BurntSushi/ripgrep".to_string()]
    );
    let built = export(&online, &ExportKind::Seed, &dir.join("seed"), SYNC_TIME, 0).unwrap();
    assert_eq!(built.len(), 1);
    let tree = TreeView::open(Arc::new(online.store), root).unwrap();
    assert_eq!(tree.hosts().unwrap(), ["github.com".to_string()]);
    assert!(matches!(
        tree.lookup("github.com", PATH).unwrap(),
        Response::File { size: 109, .. }
    ));
    assert!(matches!(
        tree.lookup("api.github.com", PATH).unwrap(),
        Response::NotFound
    ));
    agm_site::testing::sign(&built[0].path);
    let imported = site(&dir, "imported");
    import(&built[0].path, &imported);
    assert_eq!(get_host(&imported, "github.com", PATH).unwrap(), BYTES);
    assert_eq!(
        get_host(
            &imported,
            "github.com",
            "BurntSushi/ripgrep/releases/download/16.0.0/missing"
        ),
        Err(FetchError::Status { status: 404 })
    );
    let (view, _, _) = agm_site::site::open_site(&imported).unwrap();
    assert!(matches!(
        view.lookup("github.com", PATH).unwrap(),
        Response::File { .. }
    ));
    // One process opens a store at a time.
    drop(view);
    curl_downloads_the_asset(&imported);

    // A medium that loses the payload imports as a hole, never as a redirect
    // or a fabricated leaf: the same path answers 410.
    let damaged = dir.join("damaged");
    copy_dir(&built[0].path, &damaged);
    for path in files_below(&damaged) {
        if path.to_string_lossy().contains("/payload/") {
            fs::remove_file(path).unwrap();
        }
    }
    let holed = site(&dir, "holed");
    import(&damaged, &holed);
    assert_eq!(
        get_host(&holed, "github.com", PATH),
        Err(FetchError::Status { status: 410 })
    );
}

/// F6: real curl downloads the asset from its original URL, as the site
/// answers it: the bytes, no redirect, and a `404` for any other name.
/// The CONNECT proxy sends every host name to the loopback site.
fn curl_downloads_the_asset(site: &Path) {
    if std::process::Command::new("curl")
        .arg("--version")
        .output()
        .is_err()
    {
        interop_skipped("curl is not installed: the release asset client test is skipped");
        return;
    }
    let (https, _http, runtime) = super::setup::serve_site(site);
    let proxy = super::serving::connect_proxy(https);
    let ca = site.join(agm_site::site::CA_DIR).join("ca.pem");
    // `-q` first: no curlrc. `-L` as clients use it: a redirect would count.
    let curl = |url: &str| {
        let output = std::process::Command::new("curl")
            .args(["-q", "-sS", "-L", "--max-time", "30", "--noproxy", ""])
            .args(["--proxy", &format!("http://{proxy}")])
            .args(["-w", "\n%{http_code} %{num_redirects}"])
            .arg("--cacert")
            .arg(&ca)
            .arg(url)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let end = output
            .stdout
            .iter()
            .rposition(|byte| *byte == b'\n')
            .unwrap();
        (
            output.stdout[..end].to_vec(),
            String::from_utf8(output.stdout[end + 1..].to_vec()).unwrap(),
        )
    };
    assert_eq!(curl(ASSET), (BYTES.to_vec(), "200 0".to_string()));
    assert_eq!(curl(&format!("{ASSET}.missing")).1, "404 0");
    assert_eq!(curl(API).1, "404 0", "the API is not mirrored");
    drop(runtime);
}

#[test]
fn real_client_rejects_api_redirects_but_follows_asset_redirects() {
    let dir = agm_testutil::TestDir::new("e2e-github-redirects");
    let store = Arc::new(Store::open(&dir.path().join("store")).unwrap());
    let asset_hash = store.insert(&Hash::of(b"one"), b"one").unwrap();
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let upstream = Arc::new(RedirectUpstream {
        store,
        asset_hash,
        requests: Arc::clone(&requests),
    });
    let ca = agm_pki::Ca::generate("redirect test CA", 30, None).unwrap();
    let ca_file = dir.path().join("ca.pem");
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
    let server = runtime.spawn(agm_serve::server::serve(
        listener,
        Arc::new(agm_serve::server::CertResolver::new(ca, 30)),
        upstream,
        Arc::new(NoLog),
    ));
    let client = HttpFetcher::new(Some(&ca_file), Some(address)).unwrap();
    let spec = |url: &str, token: Option<String>| FetchSpec {
        url: url.to_string(),
        etag: None,
        last_modified: None,
        expected_sha256: None,
        range_from: 0,
        if_range: None,
        github: Some(GithubRequest {
            token,
            api_version: "2022-11-28".to_string(),
        }),
        lfs: None,
    };

    for token in [None, Some("test-secret-token".to_string())] {
        let before = requests.lock().unwrap().len();
        let (headers, body) = runtime
            .block_on(client.get(&spec(
                "https://api.github.com/repos/o/r/releases/latest",
                token,
            )))
            .unwrap();
        assert_eq!(headers.status, 301);
        drop(body);
        let seen = requests.lock().unwrap();
        assert_eq!(seen.len(), before + 1, "API redirect target was requested");
        assert!(seen.last().unwrap().starts_with("api.github.com/"));
    }

    // The same client still follows an asset redirect and reads the target.
    let mut asset = spec("https://github.com/o/r/releases/download/v1/a.txt", None);
    asset.github = None;
    let mut body = Vec::new();
    runtime
        .block_on(agm_src_http::fetch(&client, &asset, &mut body))
        .unwrap();
    assert_eq!(body, b"one");
    let seen = requests.lock().unwrap();
    assert!(seen.iter().any(|url| url.starts_with("github.com/")));
    assert!(seen.iter().any(|url| url.starts_with("storage.example/")));
    drop(seen);
    server.abort();
}
