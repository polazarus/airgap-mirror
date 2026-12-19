//! B10: the real `apt` against a site, unprivileged, through its `Dir`
//! options, with no network: a CONNECT proxy in the test sends every host
//! to the site's `agm serve`, and apt trusts the site's CA.
//!
//! Each test needs the real metadata cache `AGM_APT_FIXTURES` names
//! (`crates/agm-src-apt/tests/fixtures/fetch.sh`, which also fetches the
//! `.deb` files of the `curl` closure) and `apt-get`; it is skipped without
//! them, and fails instead under `AGM_REQUIRE_INTEROP` when `apt-get` is
//! missing.
//!
//! `apt-file` and `appstream` only add index targets to apt
//! (`/etc/apt/apt.conf.d/50apt-file.conf`, `50appstream`, `docs/refs/apt.md`
//! §2.1): `apt update` fetches their files. The tests give apt the same
//! targets, so they need neither installed.

use std::fmt::Write as _;
use std::process::{Command, Output};
use std::sync::Mutex;

use agm_src_http::{FetchError, Headers};

use super::serving::*;
use super::*;

/// The `Acquire::IndexTargets` `apt-file` adds (its `50apt-file.conf`):
/// `Contents-<arch>` per component, or at the top of the suite.
const APT_FILE_TARGETS: &str = r#"Acquire::IndexTargets {
    deb::Contents-deb {
        MetaKey "$(COMPONENT)/Contents-$(ARCHITECTURE)";
        ShortDescription "Contents-$(ARCHITECTURE)";
        Description "$(RELEASE)/$(COMPONENT) $(ARCHITECTURE) Contents (deb)";
        flatMetaKey "Contents-$(ARCHITECTURE)";
        flatDescription "$(RELEASE) Contents (deb)";
        PDiffs "true";
        KeepCompressed "true";
    };
    deb::Contents-deb-legacy {
        MetaKey "Contents-$(ARCHITECTURE)";
        ShortDescription "Contents-$(ARCHITECTURE)";
        Description "$(RELEASE) $(ARCHITECTURE) Contents (deb)";
        PDiffs "true";
        KeepCompressed "true";
        Fallback-Of "Contents-deb";
        Identifier "Contents-deb";
    };
};
"#;

/// The DEP-11 target `appstream` adds (its `50appstream`); its icon
/// tarballs are off by default.
const APPSTREAM_TARGETS: &str = r#"Acquire::IndexTargets {
    deb::DEP-11 {
        MetaKey "$(COMPONENT)/dep11/Components-$(NATIVE_ARCHITECTURE).yml";
        ShortDescription "Components-$(NATIVE_ARCHITECTURE)";
        Description "$(RELEASE)/$(COMPONENT) $(NATIVE_ARCHITECTURE) DEP-11 Metadata";
        KeepCompressed "true";
        KeepCompressedAs "gz";
    };
};
"#;

/// A server answering from a map of URLs, `404` for the rest.
struct Files(BTreeMap<String, Vec<u8>>);

impl agm_src_http::Fetcher for Files {
    fn get(
        &self,
        spec: &FetchSpec,
    ) -> impl Future<Output = Result<(Headers, agm_src_http::BoxBody<'_>), FetchError>> {
        let body = self.0.get(&spec.url).cloned();
        let headers = Headers {
            etag: None,
            last_modified: None,
            content_length: body.as_ref().map(|body| body.len() as u64),
            range_start: None,
            status: if body.is_some() { 200 } else { 404 },
        };
        std::future::ready(Ok((
            headers,
            Box::pin(agm_src_http::ReadBody(std::io::Cursor::new(
                body.unwrap_or_default(),
            ))) as agm_src_http::BoxBody<'_>,
        )))
    }
}

/// The blocked log `agm serve` writes, kept in memory.
#[derive(Default)]
struct Blocked(Mutex<Vec<String>>);

impl RequestLog for Blocked {
    fn wish(&self, _: &str, _: &str) {}
    fn blocked(&self, host: &str, path: &str, why: agm_serve::http::Blocked) {
        self.0
            .lock()
            .unwrap()
            .push(format!("{why} https://{host}/{path}"));
    }
}

/// Every file below `root`, keyed by the URL `base` gives it.
fn files_below(root: &Path, base: &str, into: &mut BTreeMap<String, Vec<u8>>) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let relative = path.strip_prefix(root).unwrap().to_string_lossy();
                into.insert(
                    format!("{base}/{}", relative.replace('\\', "/")),
                    fs::read(&path).unwrap(),
                );
            }
        }
    }
}

/// A site that serves the one repository `deb` of `config`, synced from
/// `files`, planned, exported and imported; `agm serve` on it behind a
/// CONNECT proxy.
struct Served {
    site: PathBuf,
    /// How a client reaches `agm serve`: HTTPS and plain HTTP (B13).
    reach: Reach,
    log: Arc<Blocked>,
    _runtime: tokio::runtime::Runtime,
}

/// How a client reaches a server: the proxy for HTTPS, which tunnels
/// (CONNECT), the one for plain HTTP, which relays, and the CA to trust.
struct Reach {
    https: SocketAddr,
    http: SocketAddr,
    ca: PathBuf,
}

fn serve(dir: &Path, config: &str, files: BTreeMap<String, Vec<u8>>) -> Served {
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!(
            "{config}\n[channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n"
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let report = sync(
        &online,
        SYNC_TIME.parse().unwrap(),
        &agm_fetch::Engine::new(Files(files)).unwrap(),
    )
    .unwrap();
    assert_eq!(report.failed, Vec::<String>::new());
    let lines = plan(&online, SYNC_TIME).unwrap();
    assert!(lines[0].starts_with("deb: #1 "), "{lines:?}");
    let site = dir.join("site");
    agm_site::site::init(&site, "site").unwrap();
    agm_site::testing::trust(&site);
    ImportStore::open(&site)
        .unwrap()
        .set_structural_missing("deb", &[])
        .unwrap();
    import(&release(&online, dir, 1, SYNC_TIME), &site);
    serve_site(site)
}

/// `agm serve` on the site at `site`, in this process, until the result is
/// dropped: one process opens a store at a time, so a command that reads
/// it, such as `agm status`, runs between two of these.
fn serve_site(site: PathBuf) -> Served {
    let (view, resolver, _) = agm_site::site::open_site(&site).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let server = listener.local_addr().unwrap();
    let log = Arc::new(Blocked::default());
    // Plain HTTP answers the apt repositories alone (B13), as `agm
    // serve` runs it.
    let plain = view.only(|kind| kind == agm_core::root::Kind::Apt);
    runtime.spawn(agm_serve::server::serve(
        listener,
        Arc::new(resolver),
        Arc::new(view),
        Arc::clone(&log) as Arc<dyn RequestLog + Send + Sync>,
    ));
    let plain_listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let plain_server = plain_listener.local_addr().unwrap();
    runtime.spawn(agm_serve::server::serve_plain(
        plain_listener,
        Arc::new(plain),
        Arc::clone(&log) as Arc<dyn RequestLog + Send + Sync>,
    ));
    Served {
        reach: Reach {
            https: connect_proxy(server),
            http: relay(plain_server),
            ca: site.join(agm_site::site::CA_DIR).join("ca.pem"),
        },
        site,
        log,
        _runtime: runtime,
    }
}

/// An unprivileged apt in `root`: its own configuration, sources, lists,
/// cache and dpkg status, nothing read from `/etc/apt`.
struct Apt {
    root: PathBuf,
}

impl Apt {
    /// A new apt that reaches `served`, with the `targets` configuration
    /// added and the dpkg `status` given.
    fn new(root: &Path, reach: &Reach, targets: &str, status: &str) -> Self {
        for sub in [
            "etc/apt.conf.d",
            "etc/sources.list.d",
            "etc/preferences.d",
            "etc/trusted.gpg.d",
            "lists/partial",
            "cache/archives/partial",
            "log",
        ] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        fs::write(root.join("status"), status).unwrap();
        fs::write(root.join("etc/sources.list"), "").unwrap();
        let r = root.display();
        fs::write(
            root.join("apt.conf"),
            format!(
                "Dir::Etc \"{r}/etc\";\nDir::Etc::Parts \"{r}/etc/apt.conf.d\";\n\
                 Dir::Etc::SourceList \"{r}/etc/sources.list\";\n\
                 Dir::Etc::SourceParts \"{r}/etc/sources.list.d\";\n\
                 Dir::Etc::Preferences \"{r}/etc/preferences\";\n\
                 Dir::Etc::PreferencesParts \"{r}/etc/preferences.d\";\n\
                 Dir::Etc::Trusted \"{r}/etc/trusted.gpg\";\n\
                 Dir::Etc::TrustedParts \"{r}/etc/trusted.gpg.d\";\n\
                 Dir::State \"{r}\";\nDir::State::Lists \"{r}/lists\";\n\
                 Dir::State::status \"{r}/status\";\nDir::Cache \"{r}/cache\";\n\
                 Dir::Log \"{r}/log\";\nDebug::NoLocking \"true\";\n\
                 APT::Architecture \"amd64\";\nAPT::Architectures {{ \"amd64\"; }};\n\
                 Acquire::Languages {{ \"en\"; }};\nAcquire::Retries \"0\";\n\
                 Acquire::https::Proxy \"http://{}\";\nAcquire::http::Proxy \"http://{}\";\n\
                 Acquire::https::CaInfo \"{}\";\n{targets}",
                reach.https,
                reach.http,
                reach.ca.display()
            ),
        )
        .unwrap();
        Self {
            root: root.to_path_buf(),
        }
    }

    /// Replace the sources with `sources`, a deb822 `.sources` file.
    fn sources(&self, sources: &str) {
        fs::write(self.root.join("etc/sources.list.d/site.sources"), sources).unwrap();
    }

    /// Run `apt-get` with `args`.
    fn run(&self, args: &[&str]) -> Output {
        self.tool("apt-get", args)
    }

    /// Run the apt tool `tool` with `args`.
    fn tool(&self, tool: &str, args: &[&str]) -> Output {
        let mut command = Command::new(tool);
        command
            .args(args)
            .env("APT_CONFIG", self.root.join("apt.conf"))
            .env("LC_ALL", "C");
        for name in [
            "http_proxy",
            "https_proxy",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "all_proxy",
            "ALL_PROXY",
            "no_proxy",
            "NO_PROXY",
        ] {
            command.env_remove(name);
        }
        command.output().unwrap()
    }

    /// The `.deb` files in apt's cache.
    fn downloaded(&self) -> BTreeMap<String, Vec<u8>> {
        let mut found = BTreeMap::new();
        for entry in fs::read_dir(self.root.join("cache/archives")).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            if Path::new(&name)
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("deb"))
            {
                found.insert(name, fs::read(&path).unwrap());
            }
        }
        found
    }
}

/// Both streams of `output`.
fn said(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The fixture cache and apt, or why the test is skipped.
fn at_hand() -> Option<PathBuf> {
    let Some(cache) = std::env::var_os("AGM_APT_FIXTURES") else {
        eprintln!("skipped: AGM_APT_FIXTURES names no cache (tests/fixtures/fetch.sh)");
        return None;
    };
    if Command::new("apt-get").arg("--version").output().is_err() {
        interop_skipped("apt-get is not installed: the apt client tests are skipped");
        return None;
    }
    Some(PathBuf::from(cache))
}

fn keyrings() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/agm-sign/tests/fixtures/upstream")
}

/// One distribution of the real-client tests: its archives (URL, cache
/// directory, suite), keyring, and a package its subset of `curl` leaves
/// out.
struct Distribution {
    name: &'static str,
    archives: [(&'static str, &'static str, &'static str); 2],
    keyring: &'static str,
    left_out: &'static str,
}

const DISTRIBUTIONS: [Distribution; 2] = [
    Distribution {
        name: "debian",
        archives: [
            ("https://deb.debian.org/debian", "debian", "trixie"),
            (
                "https://deb.debian.org/debian-security",
                "debian-security",
                "trixie-security",
            ),
        ],
        keyring: "debian-archive-keyring.pgp",
        left_out: "hello",
    },
    Distribution {
        name: "ubuntu",
        archives: [
            ("https://archive.ubuntu.com/ubuntu", "ubuntu", "resolute"),
            (
                "https://security.ubuntu.com/ubuntu",
                "ubuntu",
                "resolute-security",
            ),
        ],
        keyring: "ubuntu-archive-keyring.gpg",
        left_out: "vim",
    },
];

/// The subset of `curl` of `distribution`, from the real metadata and
/// `.deb` files of `cache`, served.
fn subset_site(cache: &Path, dir: &Path, distribution: &Distribution) -> Served {
    let keyring = keyrings().join(distribution.keyring);
    let mut files = BTreeMap::new();
    let mut config = String::from(
        "[repository.deb]\nkind = \"apt\"\nmode = \"subset\"\npins = [\"curl\"]\narchives = [\n",
    );
    for (url, local, suite) in &distribution.archives {
        let _ = writeln!(config, "  {{ url = \"{url}\", suites = [\"{suite}\"] }},");
        files_below(
            &cache.join(local).join("dists").join(suite),
            &format!("{url}/dists/{suite}"),
            &mut files,
        );
        let pool = cache.join(local).join("pool");
        if pool.is_dir() {
            files_below(&pool, &format!("{url}/pool"), &mut files);
        }
    }
    let _ = write!(
        config,
        "]\ncomponents = [\"main\"]\narch = [\"amd64\"]\nkeyring = \"{}\"\n",
        keyring.display()
    );
    serve(dir, &config, files)
}

/// The deb822 sources of `distribution`, one stanza per archive, its URL
/// with `scheme`, with the `extra` lines.
fn sources_of(distribution: &Distribution, scheme: &str, extra: &str) -> String {
    let keyring = keyrings().join(distribution.keyring);
    let mut sources = String::new();
    for (url, _, suite) in &distribution.archives {
        let url = url.replacen("https", scheme, 1);
        let _ = write!(
            sources,
            "Types: deb\nURIs: {url}\nSuites: {suite}\nComponents: main\nSigned-By: {}\n{extra}\n",
            keyring.display()
        );
    }
    sources
}

/// `apt update` with no error and no warning, DEP-11 included, then `apt
/// install curl`, download only: exactly what apt takes on an empty
/// system, every file checked by apt against the real `Packages`; then a
/// package the subset left out, which apt sees and fails to fetch.
fn updates_and_installs_curl(apt: &Apt, distribution: &Distribution) {
    let name = distribution.name;
    let output = apt.run(&["update"]);
    let text = said(&output);
    assert!(output.status.success(), "{name}: {text}");
    assert!(
        !text.contains("W:") && !text.contains("E:"),
        "{name}: {text}"
    );
    let lists: Vec<String> = fs::read_dir(apt.root.join("lists"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        lists.iter().any(|list| list.contains("Components-amd64")),
        "{name}: {lists:?}"
    );

    let output = apt.run(&["install", "--download-only", "--yes", "curl"]);
    assert!(output.status.success(), "{name}: {}", said(&output));
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/agm-src-apt/tests/fixtures");
    let expected: BTreeSet<String> =
        fs::read_to_string(fixtures.join(name).join("apt-install-curl.txt"))
            .unwrap()
            .lines()
            .map(|line| line.split(' ').next().unwrap().to_string())
            .collect();
    let downloaded: BTreeSet<String> = apt
        .downloaded()
        .keys()
        .map(|file| file.split('_').next().unwrap().to_string())
        .collect();
    assert_eq!(downloaded, expected, "{name}");

    let output = apt.run(&["install", "--download-only", "--yes", distribution.left_out]);
    let text = said(&output);
    assert!(!output.status.success(), "{name}: {text}");
    assert!(text.contains("404"), "{name}: {text}");
}

/// B10: a subset of `curl` from the real Debian and Ubuntu suites, with the
/// real `.deb` files of its closure, through HTTPS: apt updates and
/// installs `curl` ([`updates_and_installs_curl`]), and a package left out
/// fails at download (protocol §7.1.1). On Debian, a client with
/// apt-file's targets fails `apt-get update`, since the repository does
/// not carry `contents`, and passes with `Targets-Remove: Contents-deb`
/// in its sources; `agm serve` logged its requests as `not-carried`.
#[test]
fn real_apt_installs_curl_from_a_subset() {
    let Some(cache) = at_hand() else { return };
    for distribution in &DISTRIBUTIONS {
        let dir = agm_testutil::TestDir::new(&format!("e2e-apt-{}", distribution.name));
        let served = subset_site(&cache, &dir, distribution);
        let apt = Apt::new(&dir.join("apt"), &served.reach, APPSTREAM_TARGETS, "");
        // The real `-security` suites expire 7 days after the pinned date.
        let sources = sources_of(distribution, "https", "Check-Valid-Until: no\n");
        apt.sources(&sources);
        updates_and_installs_curl(&apt, distribution);
        let blocked = served.log.0.lock().unwrap().clone();
        assert!(blocked.is_empty(), "{}: {blocked:?}", distribution.name);
        if distribution.name == "debian" {
            apt_file_needs_contents_or_its_target_off(&dir, &served, &sources);
        }
    }
}

/// A client with apt-file's targets against a repository without
/// `contents`: `apt-get update` fails, the requests go to the blocked log
/// as `not-carried contents`, and `Targets-Remove: Contents-deb` in the
/// `.sources` stanza turns the target off. (`Contents-deb: no` there does
/// not, with apt 3.0.4: the target-named option works in the one-line
/// format alone, `[Contents-deb=no]`.)
fn apt_file_needs_contents_or_its_target_off(dir: &Path, served: &Served, sources: &str) {
    let apt = Apt::new(&dir.join("apt-file"), &served.reach, APT_FILE_TARGETS, "");
    apt.sources(sources);
    let output = apt.run(&["update"]);
    let text = said(&output);
    assert!(!output.status.success(), "{text}");
    assert!(
        // `Contents-all` or `Contents-amd64`, whichever fails first.
        text.contains("/main/Contents-") && text.contains("404"),
        "{text}"
    );
    let blocked = served.log.0.lock().unwrap().clone();
    assert!(
        !blocked.is_empty()
            && blocked
                .iter()
                .all(|line| line.starts_with("not-carried contents ")),
        "{blocked:?}"
    );
    apt.sources(&sources.replace(
        "Check-Valid-Until: no\n",
        "Check-Valid-Until: no\nTargets-Remove: Contents-deb\n",
    ));
    let output = apt.run(&["update"]);
    let text = said(&output);
    assert!(output.status.success(), "{text}");
    assert!(!text.contains("W:") && !text.contains("E:"), "{text}");
}

/// The `Valid-Until-Min` that `agm status` names for the expired `suite`
/// of the site `served` serves, and the site served again: the status
/// reads the store, so the server stops around it, as on a site. apt
/// takes max(Valid-Until, Date + Min).
fn status_min(served: Served, suite: &str) -> (String, Served) {
    let store = served.site.clone();
    drop(served);
    let lines = {
        let imported = ImportStore::open(&store).unwrap();
        let suites = agm_site::validity::suites(&imported, "deb").unwrap();
        agm_site::validity::lines(&suites, jiff::Timestamp::now())
    };
    let warning = lines
        .iter()
        .find(|line| line.starts_with(&format!("warning: {suite} expired")))
        .unwrap_or_else(|| panic!("{lines:#?}"));
    let min = warning
        .split("`Valid-Until-Min: ")
        .nth(1)
        .and_then(|rest| rest.split('`').next())
        .unwrap()
        .to_string();
    (min, serve_site(store))
}

/// The shrunk suite's `Release` with `edit` applied, signed again by `key`.
fn resign(
    files: &mut BTreeMap<String, Vec<u8>>,
    dists: &str,
    key: &agm_sign::SigningKey,
    edit: impl Fn(&str) -> String,
) {
    let release = String::from_utf8(files[&format!("{dists}/Release")].clone()).unwrap();
    let release = edit(&release);
    files.insert(
        format!("{dists}/InRelease"),
        key.sign_cleartext(&release).unwrap().into_bytes(),
    );
    files.insert(
        format!("{dists}/Release.gpg"),
        key.sign_detached(release.as_bytes()).unwrap(),
    );
    files.insert(format!("{dists}/Release"), release.into_bytes());
}

/// The dpkg status of a `trixie` machine: every package of the real
/// `trixie` main installed, at its version there.
fn trixie_status(cache: &Path) -> String {
    let mut status = String::new();
    let mut seen = BTreeSet::new();
    for index in ["binary-amd64", "binary-all"] {
        let path = cache
            .join("debian/dists/trixie/main")
            .join(index)
            .join("Packages.xz");
        let text = agm_src_apt::decompress(
            "Packages.xz",
            &fs::read(path).unwrap(),
            agm_src_apt::MAX_INDEX,
        )
        .unwrap();
        for entry in agm_src_apt::parse_packages(std::str::from_utf8(&text).unwrap()).unwrap() {
            if seen.insert((entry.package.clone(), entry.architecture.clone())) {
                let _ = write!(
                    status,
                    "Package: {}\nStatus: install ok installed\nPriority: optional\n\
                     Section: misc\nMaintainer: nobody <nobody@example.org>\n\
                     Architecture: {}\nVersion: {}\nDescription: installed\n\n",
                    entry.package, entry.architecture, entry.version
                );
            }
        }
    }
    status
}

/// The pool name of the `.deb` apt saved as `name`: apt names a file
/// `<package>_<version>_<arch>.deb` with the epoch's colon escaped; the
/// pool's names have no epoch.
fn pool_name(name: &str) -> String {
    let name = name.replace("%3a", ":");
    match name.split_once('_') {
        Some((package, rest)) => match rest.split_once(':') {
            Some((_, rest)) => format!("{package}_{rest}"),
            None => name.clone(),
        },
        None => name.clone(),
    }
}

/// B10: a full view of the shrunk `trixie-security` (B9), signed by an
/// `Ed25519` archive key, its `Release` dated long ago and past its
/// `Valid-Until`. On a client where every package of `trixie` is
/// installed, `apt-get update` fails ("expired") without
/// `Valid-Until-Min`, and passes with the one `agm status` names (B14;
/// `docs/refs/apt.md` §2.3, §4.6);
/// `apt-get upgrade` then downloads every security update the site holds,
/// each the minimal `.deb` that `Packages` names.
#[test]
fn real_apt_upgrades_from_a_full_shrunk_security_suite() {
    let Some(cache) = at_hand() else { return };
    let dir = agm_testutil::TestDir::new("e2e-apt-full");
    let key = agm_sign::SigningKey::generate_interop("Shrunk archive <test@example.org>").unwrap();
    let keyring = dir.join("shrunk.asc");
    fs::write(&keyring, key.certificate_armored().unwrap()).unwrap();
    let sign = |text: &str| -> Result<(String, Vec<u8>), String> {
        Ok((
            key.sign_cleartext(text)
                .map_err(|error| error.to_string())?,
            key.sign_detached(text.as_bytes())
                .map_err(|error| error.to_string())?,
        ))
    };
    let suite = "trixie-security";
    let url = "https://deb.debian.org/debian-security";
    let shrunk = crate::shrunk::shrink(
        &cache.join("debian-security/dists").join(suite),
        suite,
        &sign,
    )
    .unwrap();
    let mut files = shrunk.files;
    let dists = format!("dists/{suite}");
    resign(&mut files, &dists, &key, |release| {
        release
            .lines()
            .map(|line| {
                if line.starts_with("Date: ") {
                    "Date: Thu, 01 Jan 2026 00:00:00 UTC".to_string()
                } else if line.starts_with("Valid-Until: ") {
                    "Valid-Until: Thu, 08 Jan 2026 00:00:00 UTC".to_string()
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    });
    let debs: BTreeMap<String, Vec<u8>> = files
        .iter()
        .filter(|(path, _)| path.starts_with("pool/"))
        .map(|(path, bytes)| (path.rsplit('/').next().unwrap().to_string(), bytes.clone()))
        .collect();
    let files = files
        .into_iter()
        .map(|(path, bytes)| (format!("{url}/{path}"), bytes))
        .collect();
    let served = serve(
        &dir,
        &format!(
            "[repository.deb]\nkind = \"apt\"\nmode = \"full\"\n\
             archives = [{{ url = \"{url}\", suites = [\"{suite}\"] }}]\n\
             components = [\"main\"]\narch = [\"amd64\"]\nkeyring = \"{}\"\n",
            keyring.display()
        ),
        files,
    );

    let status = trixie_status(&cache);
    let apt = Apt::new(&dir.join("apt"), &served.reach, "", &status);
    let sources = format!(
        "Types: deb\nURIs: {url}\nSuites: {suite}\nComponents: main\nSigned-By: {}\n",
        keyring.display()
    );
    apt.sources(&sources);
    let output = apt.run(&["update"]);
    let text = said(&output);
    assert!(!output.status.success() || text.contains("E:"), "{text}");
    assert!(text.contains("expired"), "{text}");

    // `agm status` says so, and names the least `Valid-Until-Min` that
    // covers today (B14); apt, on the same clock, takes it.
    let (min, served) = status_min(served, &format!("{url}/dists/{suite}"));
    let apt = Apt::new(&dir.join("apt"), &served.reach, "", &status);
    apt.sources(&format!("{sources}Valid-Until-Min: {min}\n"));
    let output = apt.run(&["update"]);
    let text = said(&output);
    assert!(output.status.success(), "{text}");
    assert!(!text.contains("W:") && !text.contains("E:"), "{text}");

    let output = apt.run(&["upgrade", "--download-only", "--yes"]);
    let text = said(&output);
    assert!(output.status.success(), "{text}");
    let downloaded = apt.downloaded();
    assert!(downloaded.len() > 100, "{}: {text}", downloaded.len());
    for (name, bytes) in &downloaded {
        let pool = pool_name(name);
        assert_eq!(Some(bytes), debs.get(&pool), "{name}");
    }
    eprintln!(
        "full shrunk {suite}: apt upgraded {} packages from the site",
        downloaded.len()
    );
}

/// A relay on a free local port that copies every connection, both ways,
/// to `to`: apt's plain-HTTP proxy, which sends each request in absolute
/// form (`GET http://host/path`), as the server reads it.
fn relay(to: SocketAddr) -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let Ok(client) = client else { continue };
            std::thread::spawn(move || {
                let Ok(upstream) = std::net::TcpStream::connect(to) else {
                    return;
                };
                let (mut client_in, mut upstream_out) =
                    (client.try_clone().unwrap(), upstream.try_clone().unwrap());
                let up = std::thread::spawn(move || {
                    let _ = std::io::copy(&mut client_in, &mut upstream_out);
                    let _ = upstream_out.shutdown(std::net::Shutdown::Write);
                });
                let (mut upstream_in, mut client_out) = (upstream, client);
                let _ = std::io::copy(&mut upstream_in, &mut client_out);
                let _ = client_out.shutdown(std::net::Shutdown::Write);
                let _ = up.join();
            });
        }
    });
    address
}

/// B13 (decision 33): Debian's and Ubuntu's default sources, `http://`,
/// unchanged but for `Signed-By`, work against the site: `agm serve` on
/// plain HTTP, then nginx with the configuration `agm static web-config
/// --nginx` writes. Each updates and installs `curl` from the subset
/// ([`updates_and_installs_curl`]). The real `-security` suites expire 7
/// days after the pinned date, so the client turns the check off globally
/// (`Acquire::Check-Valid-Until`), which leaves the sources as shipped.
#[test]
fn default_sources_work_on_plain_http() {
    let Some(cache) = at_hand() else { return };
    let valid = "Acquire::Check-Valid-Until \"false\";\n";
    for distribution in &DISTRIBUTIONS {
        let name = distribution.name;
        let dir = agm_testutil::TestDir::new(&format!("e2e-apt-http-{name}"));
        let served = subset_site(&cache, &dir, distribution);
        let sources = sources_of(distribution, "http", "");
        let apt = Apt::new(
            &dir.join("apt"),
            &served.reach,
            &format!("{valid}{APPSTREAM_TARGETS}"),
            "",
        );
        apt.sources(&sources);
        updates_and_installs_curl(&apt, distribution);
        // One process opens the store at a time: `agm serve` stops first.
        let (site, ca) = (served.site.clone(), served.reach.ca.clone());
        drop(served);

        let Some(nginx) = nginx_at_hand() else {
            interop_skipped("nginx is not installed: plain HTTP was not checked against it");
            continue;
        };
        let to = dir.join("static");
        agm_site::static_tree::write(&site, &to, agm_site::static_tree::Link::Hardlink, 1).unwrap();
        let work = dir.join("nginx");
        fs::create_dir_all(work.join("tmp")).unwrap();
        let free = || {
            std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port()
        };
        let (tls_port, plain_port) = (free(), free());
        let config = agm_site::web_config::nginx(&agm_site::web_config::Nginx {
            store: &site,
            to: &to,
            certs: &work.join("certs"),
            listen: &format!("127.0.0.1:{tls_port}"),
            listen_http: Some(&format!("127.0.0.1:{plain_port}")),
            access_log: None,
        })
        .unwrap();
        fs::write(work.join("agm.conf"), &config.text).unwrap();
        let (running, log) = start_nginx(nginx, &work, tls_port);
        let local = |port| SocketAddr::from(([127, 0, 0, 1], port));
        let reach = Reach {
            https: connect_proxy(local(tls_port)),
            http: relay(local(plain_port)),
            ca,
        };
        let apt = Apt::new(
            &dir.join("apt-nginx"),
            &reach,
            &format!("{valid}{APPSTREAM_TARGETS}"),
            "",
        );
        apt.sources(&sources);
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            updates_and_installs_curl(&apt, distribution);
        }));
        drop(running);
        if let Err(panic) = failed {
            eprintln!("{name}: nginx said: {}\n{}", log(), config.text);
            std::panic::resume_unwind(panic);
        }
    }
}

/// nginx, when it is installed.
fn nginx_at_hand() -> Option<&'static str> {
    ["nginx", "/usr/sbin/nginx"].into_iter().find(|name| {
        Command::new(name)
            .arg("-v")
            .output()
            .is_ok_and(|output| output.status.success())
    })
}

/// B29 (DESIGN §7.3): `apt-get build-dep curl` downloads everything it
/// needs from a subset of `curl` with `build_deps`. The suite is the
/// shrunk `trixie` with its source files (B9's `shrink_with`), signed by a
/// test key; the client has `deb` and `deb-src` sources and nothing
/// installed, so it needs `build-essential` and every build dependency
/// with their closures. Shrinking all of `trixie` takes minutes in a debug
/// build, so this runs in release, like B9's and B11's.
#[test]
#[ignore = "the whole shrunk trixie: run in release, with AGM_APT_FIXTURES"]
fn real_apt_build_dep_downloads_from_a_subset_with_build_deps() {
    let Some(cache) = at_hand() else { return };
    let dir = agm_testutil::TestDir::new("e2e-apt-build-deps");
    let key = agm_sign::SigningKey::generate_interop("Shrunk archive <test@example.org>").unwrap();
    let keyring = dir.join("shrunk.asc");
    fs::write(&keyring, key.certificate_armored().unwrap()).unwrap();
    let sign = |text: &str| -> Result<(String, Vec<u8>), String> {
        Ok((
            key.sign_cleartext(text)
                .map_err(|error| error.to_string())?,
            key.sign_detached(text.as_bytes())
                .map_err(|error| error.to_string())?,
        ))
    };
    let (suite, url) = ("trixie", "https://deb.debian.org/debian");
    let shrunk =
        crate::shrunk::shrink_with(&cache.join("debian/dists").join(suite), suite, &sign, true)
            .unwrap();
    let debs: BTreeMap<String, Vec<u8>> = shrunk
        .files
        .iter()
        .filter(|(path, _)| path.starts_with("pool/"))
        .map(|(path, bytes)| (path.rsplit('/').next().unwrap().to_string(), bytes.clone()))
        .collect();
    let files = shrunk
        .files
        .into_iter()
        .map(|(path, bytes)| (format!("{url}/{path}"), bytes))
        .collect();
    let served = serve(
        &dir,
        &format!(
            "[repository.deb]\nkind = \"apt\"\nmode = \"subset\"\npins = [\"curl\"]\n\
             build_deps = true\nindexes = [\"sources\"]\n\
             archives = [{{ url = \"{url}\", suites = [\"{suite}\"] }}]\n\
             components = [\"main\"]\narch = [\"amd64\"]\nkeyring = \"{}\"\n",
            keyring.display()
        ),
        files,
    );
    let apt = Apt::new(&dir.join("apt"), &served.reach, "", "");
    apt.sources(&format!(
        "Types: deb deb-src\nURIs: {url}\nSuites: {suite}\nComponents: main\nSigned-By: {}\n",
        keyring.display()
    ));
    let output = apt.run(&["update"]);
    let text = said(&output);
    assert!(output.status.success(), "{text}");
    assert!(!text.contains("W:") && !text.contains("E:"), "{text}");
    let output = apt.run(&["build-dep", "--download-only", "--yes", "curl"]);
    let text = said(&output);
    assert!(output.status.success(), "{text}");
    let downloaded = apt.downloaded();
    assert!(downloaded.len() > 100, "{}: {text}", downloaded.len());
    for (name, bytes) in &downloaded {
        assert_eq!(Some(bytes), debs.get(&pool_name(name)), "{name}");
    }
    eprintln!(
        "build-dep curl: apt downloaded {} packages from the subset",
        downloaded.len()
    );
}
