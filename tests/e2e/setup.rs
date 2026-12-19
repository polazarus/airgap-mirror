//! R52: the setup page on `agm serve` (HTTPS and plain HTTP), the static
//! tree and a cargo client set up from the page alone.

use super::serving::*;
use super::*;

/// A plain-HTTP `GET` of `path` with `Host: host`: status, body and content
/// type, like [`https_get`].
fn plain_get(address: SocketAddr, host: &str, path: &str) -> Answer {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(address).unwrap();
    let target = request_target(path);
    stream
        .write_all(
            format!("GET {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("a response head");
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
    (status, body, content_type)
}

/// A site initialised with `agm init`, returning its path and the CA
/// fingerprint `init` printed.
fn site_with_fingerprint(dir: &Path, name: &str) -> (PathBuf, String) {
    let site = dir.join(name);
    let (_paths, fingerprint) = agm_site::site::init(&site, name).unwrap();
    agm_site::testing::trust(&site);
    ImportStore::open(&site)
        .unwrap()
        .set_structural_missing("misc", &[])
        .unwrap();
    (site, fingerprint)
}

/// Start `agm serve` on `site`: HTTPS and plain HTTP listeners, on ports of
/// the runtime's choosing.
fn serve_site(site: &Path) -> (SocketAddr, SocketAddr, tokio::runtime::Runtime) {
    let (view, resolver, _) = agm_site::site::open_site(site).unwrap();
    let plain = view.only(|kind| kind == Kind::Apt);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let https = listener.local_addr().unwrap();
    runtime.spawn(agm_serve::server::serve(
        listener,
        Arc::new(resolver),
        Arc::new(view),
        Arc::new(NoLog),
    ));
    let plain_listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let http = plain_listener.local_addr().unwrap();
    runtime.spawn(agm_serve::server::serve_plain(
        plain_listener,
        Arc::new(plain),
        Arc::new(NoLog),
    ));
    (https, http, runtime)
}

/// A cargo site with the fixture index and the four real `.crate` files of
/// `syn`'s closure, imported as a seed.
fn cargo_site(dir: &Path) -> (PathBuf, String) {
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.crates-io]\nkind = \"cargo\"\npins = [\"syn@3\"]\n",
    )
    .unwrap();
    let files = super::cargo::cargo_upstream_files();
    let upstream = Upstream::start_paths(dir, 1, &files);
    let online = Online::open(&online_dir).unwrap();
    let repository = online.config.repositories["crates-io"]
        .cargo()
        .expect("a cargo repository")
        .clone();
    let report = agm_online::cargo::sync(
        &online,
        &[&repository],
        SYNC_TIME.parse().unwrap(),
        &upstream.fetcher(),
    )
    .unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    agm_online::release::plan(&online, "2026-12-08T19:47:50Z").unwrap();
    let built = export(
        &online,
        &ExportKind::Seed,
        &dir.join("seed"),
        "2026-12-09T00:00:00Z",
        0,
    )
    .unwrap();
    agm_site::testing::sign(&built[0].path);
    let (site, fingerprint) = site_with_fingerprint(dir, "site");
    import(&built[0].path, &site);
    (site, fingerprint)
}

#[test]
fn a_cargo_site_serves_the_setup_page_on_https_and_plain_http() {
    let dir = agm_testutil::TestDir::new("e2e-setup-cargo");
    let (site, fingerprint) = cargo_site(&dir);
    let (https, http, runtime) = serve_site(&site);
    let ca_path = site.join(agm_site::site::CA_DIR).join("ca.pem");
    let ca_pem = fs::read(&ca_path).unwrap();
    let tls = tls_client(&ca_path);
    let hosts = ["index.crates.io", "static.crates.io"];
    let mut index = Vec::new();
    for host in hosts {
        let (status, body, content_type) = https_get(&tls, https, host, ".agm/").unwrap();
        assert_eq!(status, 200, "HTTPS {host}");
        assert_eq!(content_type.as_deref(), Some("text/html; charset=utf-8"));
        if index.is_empty() {
            index = body.clone();
        }
        assert_eq!(body, index, "the setup page is the same on every name");
        // The CA and the trust setup text are the site's own files.
        let (status, body, content_type) = https_get(&tls, https, host, ".agm/ca.pem").unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, ca_pem, "HTTPS {host}/.agm/ca.pem");
        assert_eq!(content_type.as_deref(), Some("application/x-pem-file"));
        let (status, body, content_type) =
            https_get(&tls, https, host, ".agm/trust-setup.txt").unwrap();
        assert_eq!(status, 200);
        assert_eq!(content_type.as_deref(), Some("text/plain; charset=utf-8"));
        assert!(
            String::from_utf8(body).unwrap().contains(&fingerprint),
            "trust-setup.txt carries the fingerprint"
        );
        // Plain HTTP answers `/.agm/` on every served name too (R52), even
        // for a cargo-only site with no apt content.
        let (status, body, content_type) = plain_get(http, host, ".agm/");
        assert_eq!(status, 200, "plain HTTP {host}");
        assert_eq!(content_type.as_deref(), Some("text/html; charset=utf-8"));
        assert_eq!(body, index);
        let (status, body, content_type) = plain_get(http, host, ".agm/ca.pem");
        assert_eq!(status, 200);
        assert_eq!(body, ca_pem);
        assert_eq!(content_type.as_deref(), Some("application/x-pem-file"));
        // `/.agm` without the slash redirects to the directory URL.
        let (status, _, _) = https_get(&tls, https, host, ".agm").unwrap();
        assert_eq!(status, 301);
    }
    let text = std::str::from_utf8(&index).unwrap();
    assert!(text.contains(&fingerprint), "{text}");
    for host in hosts {
        assert!(text.contains(host), "{host}: {text}");
    }
    assert!(text.contains("cargo build"), "{text}");
    // `/` on a name the site does not serve is the setup page, on both
    // protocols.
    let (status, body, content_type) = plain_get(http, "mirror.lan", "");
    assert_eq!(
        (status, content_type.as_deref()),
        (200, Some("text/html; charset=utf-8"))
    );
    assert_eq!(body, index);
    let (status, body, _) = https_get(&tls, https, "mirror.lan", "").unwrap();
    assert_eq!(status, 200);
    assert_eq!(body, index);
    // Internal `.agm-` names stay hidden.
    let (status, _, _) = https_get(&tls, https, "index.crates.io", ".agm-names").unwrap();
    assert_eq!(status, 404);
    drop(runtime);
}

/// R52: a client sets itself up from the setup page alone: it fetches the
/// CA and the index over plain HTTP, checks the fingerprint the page
/// states against `agm init`, and runs the real `cargo build` against the
/// site with the CA from the page.
#[test]
fn a_cargo_client_sets_itself_up_from_the_setup_page() {
    let dir = agm_testutil::TestDir::new("e2e-setup-client");
    let (site, fingerprint) = cargo_site(&dir);
    let (https, http, runtime) = serve_site(&site);
    let (status, index, _) = plain_get(http, "mirror.lan", "");
    assert_eq!(status, 200);
    let index = String::from_utf8(index).unwrap();
    assert!(
        index.contains(&fingerprint),
        "the page states the CA fingerprint"
    );
    let (status, ca_pem, content_type) = plain_get(http, "mirror.lan", ".agm/ca.pem");
    assert_eq!(status, 200);
    assert_eq!(content_type.as_deref(), Some("application/x-pem-file"));
    // The fingerprint the page shows is the CA's, and the bytes are the
    // site's `ca.pem`.
    let site_ca = agm_site::site::site_ca(&site).unwrap();
    assert_eq!(site_ca.fingerprint_sha256(), fingerprint);
    assert_eq!(
        ca_pem,
        fs::read(site.join(agm_site::site::CA_DIR).join("ca.pem")).unwrap()
    );
    let ca_file = dir.join("client-ca.pem");
    fs::write(&ca_file, &ca_pem).unwrap();

    let Some(cargo) = std::env::var_os("CARGO") else {
        interop_skipped("cargo is not at hand ($CARGO is unset): the cargo client test is skipped");
        return;
    };
    let proxy = connect_proxy(https);
    let home = dir.join("cargo-home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "[http]\nproxy = \"http://{proxy}\"\ncainfo = {:?}\n\n[registries.crates-io]\nprotocol = \"sparse\"\n",
            ca_file.display().to_string()
        ),
    )
    .unwrap();
    let project = dir.join("probe");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nsyn = \"3\"\n",
    )
    .unwrap();
    fs::write(project.join("src/lib.rs"), "").unwrap();
    let output = std::process::Command::new(&cargo)
        .arg("build")
        .current_dir(&project)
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
        .unwrap();
    assert!(
        output.status.success(),
        "cargo build from the setup page failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lock = fs::read_to_string(project.join("Cargo.lock")).unwrap();
    assert!(
        lock.contains("name = \"syn\"\nversion = \"3.0.10\""),
        "{lock}"
    );
    drop(runtime);
}

/// R52: an apt repository's setup page publishes its deb822 `.sources`
/// with `Signed-By` and `Valid-Until-Min`, and the keyring from the live
/// snapshot's `<archive>/.agm-keyring`; `agm static` writes the same files.
#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one test builds the apt site, checks both protocols and the static tree in order"
)]
fn an_apt_site_serves_its_setup_sources_and_keyring() {
    let dir = agm_testutil::TestDir::new("e2e-setup-apt");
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
    let (site, fingerprint) = site_with_fingerprint(&dir, "site");
    let host = "deb.example.org";
    let dists = "debian/dists/stable";
    let keyring = b"archive keyring bytes".to_vec();
    let packages = b"packages".to_vec();
    let translation = b"translation".to_vec();
    let release_text = format!(
        "Origin: Example\nSuite: stable\nCodename: stable\n\
         Date: Sun, 13 Dec 2026 22:15:18 UTC\n\
         Valid-Until: Sun, 20 Dec 2026 22:15:18 UTC\n\
         Architectures: amd64 all\nComponents: main\nSHA256:\n\
         {} {} main/binary-amd64/Packages.xz\n\
         {} {} main/i18n/Translation-en.xz\n",
        Hash::of(&packages),
        packages.len(),
        Hash::of(&translation),
        translation.len()
    )
    .into_bytes();
    let files: Vec<(String, Vec<u8>)> = vec![
        (format!("{host}/debian/.agm-keyring"), keyring.clone()),
        (format!("{host}/{dists}/Release"), release_text),
        (
            format!("{host}/{dists}/main/binary-amd64/Packages.xz"),
            packages,
        ),
        (
            format!("{host}/{dists}/main/i18n/Translation-en.xz"),
            translation,
        ),
    ];
    let snapshot: Vec<SnapshotFile> = files
        .iter()
        .map(|(path, bytes)| {
            let hash = online.store.insert(&Hash::of(bytes), bytes).unwrap();
            SnapshotFile {
                path: path.clone(),
                hash,
                size: bytes.len() as u64,
            }
        })
        .collect();
    let time = "2026-12-14T00:00:00Z";
    let line = agm_online::release::record(
        &online,
        time,
        "deb",
        agm_online::release::Planned {
            files: snapshot,
            upstream_point: "week 1".to_string(),
            note: String::new(),
            kind: Kind::Apt,
            view: Some(agm_core::root::View {
                upstream: "deb".to_string(),
                suites: vec![format!("https://{host}/{dists}")],
                repositories: Vec::new(),
            }),
            instead: None,
            recorded: None,
        },
    )
    .unwrap();
    assert!(line.starts_with("deb: #1 "), "{line}");
    import_run(&release(&online, &dir, 1, time), &site);

    let (https, http, runtime) = serve_site(&site);
    let ca_path = site.join(agm_site::site::CA_DIR).join("ca.pem");
    let tls = tls_client(&ca_path);
    let sources = format!(
        "Types: deb\n\
         URIs: https://{host}/debian\n\
         Suites: stable\n\
         Components: main\n\
         Architectures: amd64\n\
         Signed-By: /etc/apt/keyrings/agm-deb.keyring\n\
         Valid-Until-Min: 2678400\n"
    );
    for (status, body, content_type) in [
        https_get(&tls, https, host, ".agm/deb.sources").unwrap(),
        plain_get(http, host, ".agm/deb.sources"),
    ] {
        assert_eq!(status, 200);
        assert_eq!(content_type.as_deref(), Some("text/plain; charset=utf-8"));
        assert_eq!(String::from_utf8(body).unwrap(), sources);
    }
    for (status, body, content_type) in [
        https_get(&tls, https, host, ".agm/deb.keyring").unwrap(),
        plain_get(http, host, ".agm/deb.keyring"),
    ] {
        assert_eq!(status, 200);
        assert_eq!(content_type.as_deref(), Some("application/octet-stream"));
        assert_eq!(body, keyring);
    }
    let (status, body, _) = plain_get(http, host, ".agm/");
    assert_eq!(status, 200);
    let index = String::from_utf8(body).unwrap();
    assert!(index.contains(&fingerprint), "{index}");
    assert!(index.contains("deb.sources"), "{index}");
    assert!(index.contains("deb.keyring"), "{index}");
    assert!(index.contains("Valid-Until-Min: 2678400"), "{index}");
    let (status, body, _) = plain_get(http, "mirror.lan", "");
    assert_eq!(status, 200);
    assert_eq!(body, index.as_bytes());

    // One process opens a store at a time: stop the server before `agm static`.
    drop(runtime);
    // `agm static` writes the same files, and the default setup directory.
    let to = dir.join("static");
    agm_site::static_tree::write(&site, &to, agm_site::static_tree::Link::Hardlink, 1).unwrap();
    let current = to.join("current");
    assert_eq!(
        fs::read_to_string(current.join(host).join(".agm/deb.sources")).unwrap(),
        sources
    );
    assert_eq!(
        fs::read(current.join(host).join(".agm/deb.keyring")).unwrap(),
        keyring
    );
    assert_eq!(
        fs::read(current.join(".agm/setup/index.html")).unwrap(),
        index.as_bytes()
    );
    assert_eq!(
        fs::read(current.join(".agm/setup/.agm/deb.sources")).unwrap(),
        sources.as_bytes()
    );
    let (status, body, content_type) = file_server(&current, host, "/.agm/deb.sources");
    assert_eq!(
        (status, body, content_type.as_deref()),
        (
            200,
            sources.as_bytes().to_vec(),
            Some("text/plain; charset=utf-8")
        )
    );
    let (status, body, content_type) = file_server(&current, "mirror.lan", "/");
    assert_eq!(
        (status, content_type.as_deref()),
        (200, Some("text/html; charset=utf-8"))
    );
    assert_eq!(body, index.as_bytes());
}
