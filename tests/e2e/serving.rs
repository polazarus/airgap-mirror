//! What a site serves, checked against `agm serve`: the static tree, the
//! same tree behind nginx and its access log, generations, and a CONNECT
//! proxy for the real clients.

use super::*;

/// A CONNECT proxy on a free local port that tunnels every connection to
/// `to`, whatever host it names, on threads of its own; its address.
pub(super) fn connect_proxy(to: SocketAddr) -> SocketAddr {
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

/// A12: write the static tree of `site` into `to` and check that, for
/// every path of every live snapshot and overlay and a few more, a plain
/// file server over `to/current` gives the status, bytes and content type
/// `agm serve` gives.
pub(super) fn static_tree_answers_as_serve(site: &Path, to: &Path) {
    let written =
        agm_site::static_tree::write(site, to, agm_site::static_tree::Link::Hardlink, 2).unwrap();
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
    let (view, _, _) = agm_site::site::open_site(site).unwrap();
    // The setup page (R52) is answered on every served name, with its
    // directory URL and each file.
    let setup_names: Vec<String> = view.setup().files().map(|file| file.name.clone()).collect();
    assert!(!setup_names.is_empty(), "the site has a setup page");
    for host in &hosts {
        urls.insert(format!("{host}/.agm"));
        urls.insert(format!("{host}/.agm/"));
        for name in &setup_names {
            urls.insert(format!("{host}/.agm/{name}"));
        }
    }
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
            Response::Bytes {
                bytes,
                content_type,
            } => (200, bytes.to_vec(), Some(content_type.to_string())),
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
pub(super) fn nginx_answers_as_serve(site: &Path, to: &Path, answers: &[(String, Answer)]) {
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
    let config = agm_site::web_config::nginx(&agm_site::web_config::Nginx {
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
    let tls = tls_client(&site.join(agm_site::site::CA_DIR).join("ca.pem"));
    let mut failures = Vec::new();
    let hosts = fs::read_to_string(to.join("current/.agm/hosts.txt")).unwrap();
    for (url, (status, body, content_type)) in answers {
        let (host, path) = url.split_once('/').unwrap();
        let Some((got_status, got_body, got_type)) = https_get(&tls, address, host, path) else {
            // nginx has no certificate for a name the site does not serve,
            // and refuses the handshake where agm serve answers its setup
            // page or a 404.
            if hosts.lines().any(|served| served == host) {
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
/// requests: each `404` on a mirrored host that the site's wish filter
/// admits (I6), which for an `http` repository is none.
pub(super) fn wishlist_from_nginx_log(
    site: &Path,
    log: &Path,
    hosts: &str,
    answers: &[(String, Answer)],
) {
    let wishlist = site.join(agm_site::site::LOGS_DIR).join("wishlist.log");
    let before = fs::read_to_string(&wishlist).unwrap_or_default();
    let read = agm_site::site::wishlist_from_log(site, log, None).unwrap();
    let added = fs::read_to_string(&wishlist).unwrap()[before.len()..].to_string();
    let (view, _, _) = agm_site::site::open_site(site).unwrap();
    let filter = agm_site::wish::WishFilter::load(site, &view).unwrap();
    drop(view);
    let expected: Vec<String> = answers
        .iter()
        .filter(|(url, (status, _, _))| {
            let (host, path) = url.split_once('/').unwrap();
            *status == 404
                && hosts
                    .lines()
                    .any(|served| url.starts_with(&format!("{served}/")))
                && filter.admits(host, &format!("/{path}"))
        })
        .map(|(url, _)| {
            let (host, path) = url.split_once('/').unwrap();
            format!("https://{host}{}", request_target(path))
        })
        .collect();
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
pub(super) fn request_target(path: &str) -> String {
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
pub(super) fn start_nginx(nginx: &str, work: &Path, port: u16) -> (Nginx, impl Fn() -> String) {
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
pub(super) struct Nginx(std::sync::Mutex<std::process::Child>);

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
pub(super) type Answer = (u16, Vec<u8>, Option<String>);

/// A TLS client that trusts the PEM certificates of `ca`.
pub(super) fn tls_client(ca: &Path) -> std::sync::Arc<rustls::ClientConfig> {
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
pub(super) fn https_get(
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
pub(super) fn static_generations_are_switched_and_pruned(site: &Path, to: &Path) {
    use agm_site::static_tree::{Link, write};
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
/// nginx example configures one: `.agm-` names denied, holes `410`, a
/// directory URL's `.agm-index`, a directory without its slash
/// redirected, types from `types.txt` or protocol §12. A name the site does
/// not serve gets the default setup directory, as the nginx default server.
pub(super) fn file_server(
    current: &Path,
    host: &str,
    path: &str,
) -> (u16, Vec<u8>, Option<String>) {
    let list = |name: &str| fs::read_to_string(current.join(".agm").join(name)).unwrap();
    let names: Vec<&str> = path.split('/').filter(|name| !name.is_empty()).collect();
    if names.iter().any(|name| name.starts_with(".agm-")) {
        return (404, Vec::new(), None);
    }
    let directory_url = path.is_empty() || path.ends_with('/');
    let hosts = list("hosts.txt");
    let served = hosts.lines().any(|line| line == host);
    let (root, relative, type_key) = if served {
        let mut relative = vec![host];
        relative.extend(&names);
        if directory_url {
            relative.push(agm_site::static_tree::INDEX_NAME);
        }
        let relative = relative.join("/");
        (current.to_path_buf(), relative.clone(), relative)
    } else {
        let setup = agm_serve::setup::SETUP_DIR;
        let relative = if names.is_empty() && directory_url {
            "index.html".to_string()
        } else if names == [setup] && directory_url {
            format!("{setup}/index.html")
        } else {
            names.join("/")
        };
        let type_key = if relative == "index.html" {
            format!("{setup}/index.html")
        } else {
            relative.clone()
        };
        (current.join(".agm").join("setup"), relative, type_key)
    };
    if served && list("holes.txt").lines().any(|line| line == relative) {
        return (410, Vec::new(), None);
    }
    let file = root.join(&relative);
    if !directory_url && file.is_dir() {
        return (301, Vec::new(), None);
    }
    match fs::read(&file) {
        Ok(body) => {
            let listed = if served {
                list("types.txt").lines().find_map(|line| {
                    line.strip_prefix(&format!("{relative} "))
                        .map(str::to_string)
                })
            } else {
                list("types.txt").lines().find_map(|line| {
                    let (path, media_type) = line.split_once(' ')?;
                    let (_, rest) = path.split_once('/')?;
                    (rest == type_key).then(|| media_type.to_string())
                })
            };
            (200, body, listed.or_else(|| agm_serve::content_type(path)))
        }
        Err(_) => (404, Vec::new(), None),
    }
}

/// Every leaf path below the tree `tree`, a `.` entry kept as `.`.
pub(super) fn tree_paths(store: &Store, tree: Hash) -> Vec<String> {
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
pub(super) fn served(site: &Path, root: Hash) -> Vec<(String, Response)> {
    let paths = snapshot_paths(ImportStore::open(site).unwrap().store(), root);
    let (view, _, _) = agm_site::site::open_site(site).unwrap();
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
pub(super) fn overlay_files(store: &Store, tree: Hash) -> BTreeMap<String, Vec<u8>> {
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
pub(super) fn leaf(store: &Store, root: Hash, path: &str) -> Hash {
    let bytes = store.get(&root).unwrap().expect("the root");
    let tree = Root::from_cjson(std::str::from_utf8(&bytes).unwrap())
        .unwrap()
        .tree;
    let files = overlay_files(store, tree);
    Hash::of(&files[path])
}

/// Every file path of the snapshot `root`, in tree order.
pub(super) fn snapshot_paths(store: &Store, root: Hash) -> Vec<String> {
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
