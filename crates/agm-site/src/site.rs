//! `agm init` and `agm serve` (DESIGN §5, §11.3, "The phase 1a commands").

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agm_core::store::{Hash, Store};
use agm_import::ImportStore;
use agm_import::import::STORE_DIR;
use agm_serve::http::RequestLog;
use agm_serve::server::CertResolver;
use agm_serve::{NodeCache, SiteView, TreeView};
use agm_sign::TrustStore;

/// The CA directory below the store.
pub const CA_DIR: &str = "ca";

/// The request logs directory below the store.
pub const LOGS_DIR: &str = "logs";

/// The client trust file below the CA directory: the certificate and one
/// line per platform, to read, not to run.
pub const TRUST_SETUP_FILE: &str = "trust-setup.txt";

/// How long the CA is valid, in days: ten years.
const CA_DAYS: u32 = 3650;

/// How long a leaf certificate is valid, in days (DESIGN §5.1).
pub const LEAF_DAYS: u32 = 397;

/// Create the store, the trust store and the local CA (protocol §9.4).
/// Returns the paths written and the CA's SHA-256 fingerprint, which
/// client administrators check the trust file against.
///
/// # Errors
/// Returns [`Error::Setup`](crate::Error::Setup) when the store already has a CA, or a
/// file cannot be written.
pub fn init(store_dir: &Path, label: &str) -> Result<(Vec<PathBuf>, String), crate::Error> {
    init_text(store_dir, label).map_err(crate::Error::Setup)
}

/// [`init`], its errors as text.
fn init_text(store_dir: &Path, label: &str) -> Result<(Vec<PathBuf>, String), String> {
    if label.is_empty() || label.chars().any(char::is_control) {
        return Err("--site needs a printable label".to_string());
    }
    let ca_dir = store_dir.join(CA_DIR);
    let ca_pem = ca_dir.join("ca.pem");
    if ca_pem.exists() {
        return Err(format!(
            "{} already has a CA; the store is initialised",
            store_dir.display()
        ));
    }
    ImportStore::open(store_dir).map_err(|error| error.to_string())?;
    if !store_dir.join(crate::TRUST_FILE).exists() {
        crate::trust::save_trust(store_dir, &TrustStore::new())?;
    }
    let ca = agm_pki::Ca::generate(&format!("agm {label} CA"), CA_DAYS, None)
        .map_err(|error| format!("generating the CA: {error}"))?;
    fs::create_dir_all(&ca_dir)
        .map_err(|error| format!("creating {}: {error}", ca_dir.display()))?;
    let key = ca_dir.join("ca.key");
    write_private(&key, ca.key_pem().as_bytes())?;
    agm_core::fsio::write_atomic(&ca_pem, ca.certificate_pem().as_bytes())
        .map_err(|error| format!("writing {}: {error}", ca_pem.display()))?;
    let setup = ca_dir.join(TRUST_SETUP_FILE);
    agm_core::fsio::write_atomic(&setup, ca.trust_setup().as_bytes())
        .map_err(|error| format!("writing {}: {error}", setup.display()))?;
    Ok((vec![ca_pem, key, setup], ca.fingerprint_sha256()))
}

/// Write `bytes` to a new file only its owner can read.
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| format!("creating {}: {error}", path.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("writing {}: {error}", path.display()))
}

/// The site to serve: the live root of every subscribed repository, with
/// its holes, in repository order, then the other kept roots of those with
/// a grace period, newest first (protocol §12), and the CA that signs the
/// leaves.
///
/// # Errors
/// Returns [`Error::Setup`](crate::Error::Setup) when the store has no CA, no live root,
/// or cannot be read.
pub fn open_site(store_dir: &Path) -> Result<(SiteView, CertResolver, Vec<String>), crate::Error> {
    open_site_text(store_dir).map_err(crate::Error::Setup)
}

/// [`open_site`], its errors as text.
fn open_site_text(store_dir: &Path) -> Result<(SiteView, CertResolver, Vec<String>), String> {
    let ca = site_ca(store_dir)?;
    // The state documents are read first: the store's database can be open
    // only once, and the views need it shared.
    let mut live = Vec::new();
    {
        let import = ImportStore::open(store_dir).map_err(|error| error.to_string())?;
        for repository in import.repositories().map_err(|error| error.to_string())? {
            let Some(state) = import
                .state(&repository)
                .map_err(|error| error.to_string())?
            else {
                continue;
            };
            if let Some(root) = state.live {
                let kept: Vec<Hash> = state
                    .keep
                    .into_iter()
                    .filter(|kept| *kept != root)
                    .collect();
                live.push((
                    repository,
                    root,
                    state.missing.into_iter().collect::<BTreeSet<Hash>>(),
                    state.overlay,
                    kept,
                ));
            }
        }
    }
    if live.is_empty() {
        return Err("no repository has a live snapshot; import a volume first".to_string());
    }
    let store =
        Arc::new(Store::open(&store_dir.join(STORE_DIR)).map_err(|error| error.to_string())?);
    // One node cache for every repository's view (DESIGN §5.3).
    let cache = Arc::new(NodeCache::default());
    let mut views = Vec::new();
    let mut grace = Vec::new();
    let mut names = Vec::new();
    for (repository, root, missing, overlay, kept) in live {
        let mut view = TreeView::open(Arc::clone(&store), root)
            .map_err(|error| format!("{repository}: {error}"))?
            .with_holes(&missing)
            .with_cache(Arc::clone(&cache));
        // The filtered paths answer from the overlay (protocol §7.3, A9).
        if let Some(overlay) = overlay {
            view = view.with_overlay(overlay);
        }
        if view.root().kind.has_grace() {
            grace.extend(grace_views(&store, &cache, &repository, &kept, &missing)?);
        }
        views.push(view);
        names.push(repository);
    }
    let setup = agm_serve::setup::Setup::build(&ca, &views)?;
    // The lookup order: by kind, then by repository id (decision 65).
    views.sort_by_key(|view| view.root().kind.lookup_rank());
    Ok((
        SiteView::new(views)
            .with_grace(grace)
            .with_setup(setup)
            .with_git(store_dir.join(agm_import::git::GIT_DIR)),
        CertResolver::new(ca, LEAF_DAYS),
        names,
    ))
}

/// The views of the kept roots `kept` of `repository` other than its live
/// one, newest first (protocol §12): the grace period lasts as long as
/// `keep` retains a root, which online retention decides (§7.4).
fn grace_views(
    store: &Arc<Store>,
    cache: &Arc<NodeCache>,
    repository: &str,
    kept: &[Hash],
    missing: &BTreeSet<Hash>,
) -> Result<Vec<TreeView>, String> {
    let mut views = Vec::with_capacity(kept.len());
    for root in kept {
        views.push(
            TreeView::open(Arc::clone(store), *root)
                .map_err(|error| format!("{repository}: kept root {root}: {error}"))?
                .with_holes(missing)
                .with_cache(Arc::clone(cache)),
        );
    }
    views.sort_by_key(|view| std::cmp::Reverse(view.root().seq));
    Ok(views)
}

/// The two request logs as files, one line per request (protocol §7.1.1,
/// §10).
pub struct FileLog {
    /// What a miss must pass to go to the wishlist (protocol §10, §11.2).
    filter: crate::wish::WishFilter,
    /// `logs/wishlist.log`, when the wishlist is recorded: `agm serve`
    /// records it only with `--wishlist` (protocol §10).
    wishlist: Option<Mutex<fs::File>>,
    /// `logs/blocked.log`.
    blocked: Mutex<fs::File>,
}

impl FileLog {
    /// Open, for appending, the logs below `store_dir`: the blocked log
    /// always, the wishlist only if `wishlist` is set, recording the misses
    /// `filter` admits.
    ///
    /// # Errors
    /// Returns the message for stderr when a file cannot be opened.
    pub fn open(
        store_dir: &Path,
        filter: crate::wish::WishFilter,
        wishlist: bool,
    ) -> Result<Self, String> {
        let dir = store_dir.join(LOGS_DIR);
        fs::create_dir_all(&dir).map_err(|error| format!("creating {}: {error}", dir.display()))?;
        let open = |name: &str| {
            let path = dir.join(name);
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map(Mutex::new)
                .map_err(|error| format!("opening {}: {error}", path.display()))
        };
        Ok(Self {
            filter,
            wishlist: if wishlist {
                Some(open("wishlist.log")?)
            } else {
                None
            },
            blocked: open("blocked.log")?,
        })
    }

    fn append(file: &Mutex<fs::File>, line: &str) {
        // A poisoned lock still holds a usable file; a failed write is
        // reported, and the request is answered anyway.
        let mut file = file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(error) = writeln!(file, "{line}") {
            eprintln!("agm: writing a request log: {error}");
        }
    }
}

impl RequestLog for FileLog {
    fn wish(&self, host: &str, path: &str) {
        // Only a miss the filter admits is recorded (protocol §10, §11.2);
        // the path is printable, because the lookup decoded it.
        if let Some(wishlist) = &self.wishlist
            && !path.chars().any(char::is_control)
            && self.filter.admits(host, path)
        {
            Self::append(wishlist, &format!("https://{host}{path}"));
        }
    }

    fn blocked(&self, host: &str, path: &str, why: agm_serve::http::Blocked) {
        if !path.chars().any(char::is_control) {
            Self::append(&self.blocked, &format!("https://{host}{path} {why}"));
        }
    }
}

/// `agm wishlist --from-log`: record the misses of a web server's access
/// log `file` into the site's wishlist, as `agm serve` records its own
/// (A18); `host` names the host of lines that carry none.
///
/// # Errors
/// Returns [`Error::Log`](crate::Error::Log) when the site or the log cannot be read.
pub fn wishlist_from_log(
    store_dir: &Path,
    file: &Path,
    host: Option<&str>,
) -> Result<crate::access_log::Read, crate::Error> {
    wishlist_from_log_text(store_dir, file, host).map_err(crate::Error::Log)
}

/// [`wishlist_from_log`], its errors as text.
fn wishlist_from_log_text(
    store_dir: &Path,
    file: &Path,
    host: Option<&str>,
) -> Result<crate::access_log::Read, String> {
    let (site, _, _) = open_site(store_dir)?;
    let hosts: BTreeSet<String> = site
        .hosts()
        .map_err(|error| error.to_string())?
        .into_iter()
        .collect();
    let log = FileLog::open(
        store_dir,
        crate::wish::WishFilter::load(store_dir, &site)?,
        true,
    )?;
    let reader = fs::File::open(file)
        .map(std::io::BufReader::new)
        .map_err(|error| format!("{}: {error}", file.display()))?;
    crate::access_log::read(reader, host, &|host: &str, path: &str| {
        // Over dumb HTTP a git client asks for files that a repository may
        // lack, and one that is not mirrored is named by its URL.
        let missed = match agm_serve::Lookup::git(&site) {
            Some(git) => git.missed(host, path)?,
            None => path.to_string(),
        };
        log.wish(host, &missed);
        Some(hosts.contains(host))
    })
}

/// The site CA, which issues the certificates of the served names.
///
/// # Errors
/// Returns the message for stderr when its files cannot be read or parsed.
pub fn site_ca(store_dir: &Path) -> Result<agm_pki::Ca, String> {
    let ca_dir = store_dir.join(CA_DIR);
    let read = |name: &str| {
        let path = ca_dir.join(name);
        fs::read_to_string(&path)
            .map_err(|error| format!("reading {}: {error}; run `agm init`", path.display()))
    };
    agm_pki::Ca::from_pem(&read("ca.pem")?, &read("ca.key")?)
        .map_err(|error| format!("the CA: {error}"))
}

/// The names the site in `store_dir` serves, as `format` configuration
/// pointing them at `address` (DESIGN §5.2), and the names left out.
///
/// # Errors
/// Returns [`Error::Setup`](crate::Error::Setup) when the site cannot be opened.
pub fn dns(
    store_dir: &Path,
    format: agm_serve::dns::DnsFormat,
    address: std::net::IpAddr,
) -> Result<(String, Vec<String>), crate::Error> {
    dns_text(store_dir, format, address).map_err(crate::Error::Setup)
}

/// [`dns`], its errors as text.
fn dns_text(
    store_dir: &Path,
    format: agm_serve::dns::DnsFormat,
    address: std::net::IpAddr,
) -> Result<(String, Vec<String>), String> {
    let (site, _, _) = open_site(store_dir)?;
    let hosts = site.hosts().map_err(|error| error.to_string())?;
    Ok(agm_serve::dns::snippet(format, &hosts, address))
}

/// Serve the site in `store_dir` on `listen` until the listener fails,
/// recording the wishlist only if `wishlist` is set.
///
/// # Errors
/// Returns [`Error::Setup`](crate::Error::Setup) when the site cannot be opened, the
/// address cannot be bound, or the server stops.
pub fn serve(
    store_dir: &Path,
    listen: std::net::SocketAddr,
    listen_http: Option<std::net::SocketAddr>,
    wishlist: bool,
) -> Result<(), crate::Error> {
    serve_text(store_dir, listen, listen_http, wishlist).map_err(crate::Error::Setup)
}

/// [`serve`], its errors as text.
fn serve_text(
    store_dir: &Path,
    listen: std::net::SocketAddr,
    listen_http: Option<std::net::SocketAddr>,
    wishlist: bool,
) -> Result<(), String> {
    let (site, resolver, names) = open_site(store_dir)?;
    let filter = if wishlist {
        crate::wish::WishFilter::load(store_dir, &site)?
    } else {
        crate::wish::WishFilter::default()
    };
    let log: Arc<FileLog> = Arc::new(FileLog::open(store_dir, filter, wishlist)?);
    // Plain HTTP answers the apt repositories alone (decision 33) and the
    // setup page on every served name and at `/` on any other name
    // (decision 34), so the port opens for every site unless --no-http.
    let plain = site.only(|kind| kind == agm_core::root::Kind::Apt);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("starting the runtime: {error}"))?;
    runtime.block_on(async move {
        let bind = |address: std::net::SocketAddr| async move {
            tokio::net::TcpListener::bind(address)
                .await
                .map_err(|error| format!("listening on {address}: {error}"))
        };
        let listener = bind(listen).await?;
        let bound = listener.local_addr().map_err(|error| error.to_string())?;
        eprintln!("agm: serving {} on {bound}", names.join(", "));
        let https = agm_serve::server::serve(
            listener,
            Arc::new(resolver),
            Arc::new(site),
            Arc::clone(&log) as Arc<dyn RequestLog + Send + Sync>,
        );
        let Some(address) = listen_http else {
            return https.await.map_err(|error| error.to_string());
        };
        let plain_listener = bind(address).await?;
        let bound = plain_listener
            .local_addr()
            .map_err(|error| error.to_string())?;
        eprintln!("agm: serving the setup page and apt repositories on http://{bound}");
        let http = agm_serve::server::serve_plain(plain_listener, Arc::new(plain), log);
        // HTTPS is the server: when its listener fails, `agm serve` ends;
        // when the plain one does, HTTPS goes on and says so.
        tokio::spawn(async move {
            if let Err(error) = http.await {
                eprintln!("agm: plain HTTP stopped: {error}");
            }
        });
        https.await.map_err(|error| error.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_prints_the_fingerprint_the_trust_file_holds() {
        let dir = agm_testutil::TestDir::new("site-init");
        let (paths, fingerprint) = init(dir.path(), "lab").unwrap();
        let setup = dir.path().join(CA_DIR).join(TRUST_SETUP_FILE);
        assert!(paths.contains(&setup), "{paths:?}");
        let text = fs::read_to_string(&setup).unwrap();
        assert_eq!(fingerprint.len(), 64);
        assert!(text.contains(&fingerprint), "{text}");
        assert_eq!(
            site_ca(dir.path()).unwrap().fingerprint_sha256(),
            fingerprint
        );
    }

    #[test]
    fn the_wishlist_is_recorded_only_when_asked() {
        let dir = agm_testutil::TestDir::new("site-wishlist");
        let filter = || {
            crate::wish::WishFilter::of(
                &[("static.crates.io", agm_core::root::Kind::Cargo)],
                &[(agm_core::root::Kind::Cargo, "serde")],
                &[],
            )
        };
        let logs = dir.path().join(LOGS_DIR);
        let hash = Hash::of(b"removed");

        let log = FileLog::open(dir.path(), filter(), false).unwrap();
        log.wish("static.crates.io", "/crates/serde/1.0.0/download");
        log.blocked(
            "static.crates.io",
            "/crates/a/1.0.0/download",
            agm_serve::http::Blocked::Hole(hash),
        );
        log.blocked(
            "deb.debian.org",
            "/debian/dists/trixie/main/Contents-amd64.gz",
            agm_serve::http::Blocked::NotCarried("contents"),
        );
        drop(log);
        // Off by default: no wishlist file at all; the blocked log still is.
        assert!(!logs.join("wishlist.log").exists());
        assert_eq!(
            fs::read_to_string(logs.join("blocked.log")).unwrap(),
            format!(
                "https://static.crates.io/crates/a/1.0.0/download {hash}\n\
                 https://deb.debian.org/debian/dists/trixie/main/Contents-amd64.gz not-carried contents\n"
            )
        );

        let log = FileLog::open(dir.path(), filter(), true).unwrap();
        log.wish("static.crates.io", "/crates/serde/1.0.0/download");
        log.wish("static.crates.io", "/crates/internal/1.0.0/download");
        log.wish("example.com", "/other");
        drop(log);
        assert_eq!(
            fs::read_to_string(logs.join("wishlist.log")).unwrap(),
            "https://static.crates.io/crates/serde/1.0.0/download\n"
        );
    }
}
