//! The cargo flow end to end: sync, plan, export, import and serve, the
//! real `cargo` against a site, and the name list without a dump (phase
//! 2a).

use super::serving::*;
use super::*;

/// A file of `tests/fixtures/cargo`, as bytes.
pub(super) fn cargo_fixture(name: &str) -> Vec<u8> {
    let path = format!("{}/tests/fixtures/cargo/{name}", env!("CARGO_MANIFEST_DIR"));
    fs::read(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"))
}

/// The upstream of the cargo tests: the A1 index files and the four real
/// `.crate` files of `syn`'s closure, at the paths their hosts serve.
pub(super) fn cargo_upstream_files() -> Vec<(String, Vec<u8>)> {
    [
        ("index.crates.io/config.json", "config.json"),
        ("index.crates.io/3/s/syn", "syn.json"),
        ("index.crates.io/pr/oc/proc-macro2", "proc-macro2.json"),
        ("index.crates.io/qu/ot/quote", "quote.json"),
        ("index.crates.io/un/ic/unicode-ident", "unicode-ident.json"),
        ("static.crates.io/db-dump.tar.gz", "db-dump.tar.gz"),
        (
            "static.crates.io/crates/syn/3.0.10/download",
            "syn-3.0.10.crate",
        ),
        (
            "static.crates.io/crates/proc-macro2/1.0.107/download",
            "proc-macro2-1.0.107.crate",
        ),
        (
            "static.crates.io/crates/quote/1.0.47/download",
            "quote-1.0.47.crate",
        ),
        (
            "static.crates.io/crates/unicode-ident/1.0.27/download",
            "unicode-ident-1.0.27.crate",
        ),
    ]
    .iter()
    .map(|(path, fixture)| (path.to_string(), cargo_fixture(fixture)))
    .collect()
}

/// The paths the A5 selection's snapshot must carry (A6).
pub(super) const CARGO_PATHS: [&str; 10] = [
    "index.crates.io/.agm-names",
    "index.crates.io/3/s/syn",
    "index.crates.io/config.json",
    "index.crates.io/pr/oc/proc-macro2",
    "index.crates.io/qu/ot/quote",
    "index.crates.io/un/ic/unicode-ident",
    "static.crates.io/crates/proc-macro2/1.0.107/download",
    "static.crates.io/crates/quote/1.0.47/download",
    "static.crates.io/crates/syn/3.0.10/download",
    "static.crates.io/crates/unicode-ident/1.0.27/download",
];

/// A small upstream for the closure rules: `a` needs `b ^1`, and `big`
/// with a feature; `b 1.1.0` needs `gone`, whose only version is yanked,
/// and `b 1.0.0` needs nothing.
pub(super) fn cargo_closure_upstream() -> Vec<(String, Vec<u8>)> {
    let krate = |name: &str, version: &str| format!("{name} {version} crate").into_bytes();
    let line = |name: &str, version: &str, deps: &str, yanked: bool| {
        format!(
            "{{\"name\":\"{name}\",\"vers\":\"{version}\",\"deps\":[{deps}],\"cksum\":\"{}\",\"features\":{{}},\"yanked\":{yanked}}}\n",
            Hash::of(&krate(name, version)).to_hex()
        )
    };
    let dep_of = |name: &str, req: &str, optional: bool| {
        format!(
            "{{\"name\":\"{name}\",\"req\":\"{req}\",\"features\":[],\"optional\":{optional},\"default_features\":true,\"target\":null,\"kind\":\"normal\"}}"
        )
    };
    let dep = |name: &str, req: &str| dep_of(name, req, false);
    let mut files = vec![
        (
            "index.crates.io/config.json".to_string(),
            cargo_fixture("config.json"),
        ),
        (
            "index.crates.io/1/a".to_string(),
            line(
                "a",
                "1.0.0",
                &format!("{},{}", dep("b", "^1"), dep_of("big", "^1", true)),
                false,
            )
            .into_bytes(),
        ),
        (
            "index.crates.io/1/b".to_string(),
            (line("b", "1.0.0", "", false) + &line("b", "1.1.0", &dep("gone", "^1"), false))
                .into_bytes(),
        ),
        (
            "index.crates.io/3/b/big".to_string(),
            line("big", "1.0.0", "", false).into_bytes(),
        ),
        (
            "index.crates.io/go/ne/gone".to_string(),
            line("gone", "1.0.0", "", true).into_bytes(),
        ),
    ];
    for (name, version) in [
        ("a", "1.0.0"),
        ("b", "1.0.0"),
        ("b", "1.1.0"),
        ("big", "1.0.0"),
    ] {
        files.push((
            format!("static.crates.io/crates/{name}/{version}/download"),
            krate(name, version),
        ));
    }
    files
}

#[test]
fn a_cargo_sync_leaves_out_what_a_yanked_dependency_breaks() {
    // b 1.1.0 cannot be served (its dependency is yanked), so a takes
    // b 1.0.0 and the sync says what it left out. A pin on b 1.1.0 itself
    // fails, naming it. This looped for ever before R42. A lockfile's
    // entries are taken as they are, with no closure (R43).
    let dir = agm_testutil::TestDir::new("e2e-cargo-yanked");
    let files = cargo_closure_upstream();
    let upstream = Upstream::start_paths(&dir, 1, &files);
    let sync = |tag: &str, selection: &str| {
        let online_dir = dir.join(tag);
        fs::create_dir_all(&online_dir).unwrap();
        fs::write(
            online_dir.join(CONFIG_FILE),
            format!("[repository.crates-io]\nkind = \"cargo\"\n{selection}\n"),
        )
        .unwrap();
        let mut lockfile = String::new();
        for name in ["a", "b"] {
            let _ = std::fmt::Write::write_fmt(
                &mut lockfile,
                format_args!(
                    "[[package]]\nname = \"{name}\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{}\"\n\n",
                    Hash::of(format!("{name} 1.0.0 crate").as_bytes()).to_hex()
                ),
            );
        }
        fs::write(
            online_dir.join("Cargo.lock"),
            format!("version = 4\n\n{lockfile}"),
        )
        .unwrap();
        let online = Online::open(&online_dir).unwrap();
        let repository = online.config.repositories["crates-io"]
            .cargo()
            .unwrap()
            .clone();
        let result = agm_online::cargo::sync(
            &online,
            &[&repository],
            SYNC_TIME.parse().unwrap(),
            &upstream.fetcher(),
        );
        let selection = fs::read_to_string(online.selection_path("crates-io")).ok();
        (result, selection)
    };

    let (report, selection) = sync("a", "pins = [\"a@1\"]");
    let report = report.expect("the closure settles without b 1.1.0");
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("left out") && note.contains("gone")),
        "{:?}",
        report.notes
    );
    let selection = selection.unwrap();
    assert!(
        selected_in(&selection).contains(&("b".to_string(), "1.0.0".to_string())),
        "{selection}"
    );
    assert!(!selection.contains("1.1.0"), "{selection}");

    // A pin is closed over its optional dependencies (DESIGN §7.3).
    assert!(selection.contains("\"name\":\"big\""), "{selection}");

    let (report, selection) = sync("b", "pins = [\"b@=1.1.0\"]");
    let report = report.expect("the view's failure is in the report");
    let error = report.failed.join("\n");
    assert!(
        error.contains("Not selected (1)") && error.contains("b =1.1.0"),
        "{error}"
    );
    assert!(selection.is_none(), "nothing is saved");

    // A lockfile is taken exactly: a and b 1.0.0, and not big, whose index
    // file is never even fetched (config.json, a and b only).
    let (report, selection) = sync("lock", "lockfiles = [\"Cargo.lock\"]");
    let report = report.expect("the lockfile is selected");
    assert_eq!((report.index_files, report.selected), (3, 2), "{report:?}");
    let selection = selection.unwrap();
    assert!(!selection.contains("big"), "{selection}");
    // The report and the explanations include the lockfile entries, which
    // the planner itself never sees (decision 30).
    let online = Online::open(&dir.join("lock")).unwrap();
    let dry_run = |package: Option<&str>| {
        agm_online::release::dry_run(&online, package)
            .unwrap()
            .join("\n")
    };
    assert_eq!(
        dry_run(None),
        "crates-io:\n  next plan: a new snapshot\n  selected: 2 versions, 0 bytes"
    );
    assert_eq!(
        dry_run(Some("a")),
        "crates-io:\n  next plan: a new snapshot\n  a 1.0.0 (age 0, 0 bytes) - locked"
    );
    agm_online::release::plan(&online, "2026-12-08T19:47:50Z").unwrap();
    assert_eq!(
        dry_run(None),
        "crates-io:\n  next plan: unchanged, nothing ages\n  selected: 2 versions, 0 bytes"
    );
    assert_eq!(
        dry_run(Some("a")),
        "crates-io:\n  next plan: unchanged, nothing ages\n  a 1.0.0 (age 0, 0 bytes) - locked"
    );

    // B19: both as views of one upstream, synced together. The lockfile
    // view's index files and crates are the pin view's, so nothing is asked
    // twice: the same fetches as the pin view alone, two selections.
    let (alone, _) = sync("alone", "pins = [\"a@1\"]");
    let alone = alone.unwrap();
    cargo_views_share_one_download(&dir, &upstream, alone.index_files + alone.crates);
}

/// B19: a pin view and a lockfile view of one upstream, synced together,
/// ask what the pin view alone asks: `alone` fetches.
pub(super) fn cargo_views_share_one_download(dir: &Path, upstream: &Upstream, alone: u64) {
    let online_dir = dir.join("views");
    fs::create_dir_all(&online_dir).unwrap();
    fs::copy(dir.join("lock/Cargo.lock"), online_dir.join("Cargo.lock")).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.crates-io]\nkind = \"cargo\"\npins = [\"a@1\"]\n\n\
         [repository.crates-lock]\nfrom = \"crates-io\"\nlockfiles = [\"Cargo.lock\"]\n",
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let report =
        agm_online::sync::sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!(report.fetched, alone, "{:?}", report.notes);
    assert!(
        report
            .notes
            .iter()
            .any(|note| note == "crates-lock: 2 versions selected"),
        "{:?}",
        report.notes
    );
    assert!(online.selection_path("crates-io").exists());
    assert!(online.selection_path("crates-lock").exists());
    assert!(!online.dir.join("fetch-index/crates-lock.json").exists());

    // B20: the view's root names its upstream (snapshot/2); the upstream's
    // own repository keeps snapshot/1.
    agm_online::release::plan(&online, "2026-12-08T19:47:50Z").unwrap();
    for (repository, upstream) in [("crates-io", None), ("crates-lock", Some("crates-io"))] {
        let root = online
            .store
            .snapshots(repository)
            .unwrap()
            .and_then(|history| history.latest().map(|snapshot| snapshot.root))
            .expect("a snapshot");
        let text = online.store.get(&root).unwrap().expect("the root");
        let root = Root::from_cjson(std::str::from_utf8(&text).unwrap()).unwrap();
        assert_eq!(
            root.view.as_ref().map(|view| view.upstream.as_str()),
            upstream,
            "{repository}"
        );
        assert_eq!(root.upstream(), "crates-io");
    }
}

#[test]
fn a_cargo_sync_fetches_the_closure_then_only_asks() {
    // A5 end to end: the A1 index files and the four real `.crate` files of
    // `syn`'s closure, served over HTTPS, with the real client.
    let dir = agm_testutil::TestDir::new("e2e-cargo");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.crates-io]\nkind = \"cargo\"\npins = [\"syn@3\"]\n",
    )
    .unwrap();
    let files = cargo_upstream_files();
    let upstream = Upstream::start_paths(&dir, 1, &files);
    let online = Online::open(&online_dir).unwrap();
    let repository = online.config.repositories["crates-io"]
        .cargo()
        .expect("a cargo repository")
        .clone();
    let fetcher = upstream.fetcher();

    let report = agm_online::cargo::sync(
        &online,
        &[&repository],
        SYNC_TIME.parse().unwrap(),
        &fetcher,
    )
    .unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    // config.json and four index files; four crates.
    assert_eq!(
        (report.index_files, report.crates, report.selected),
        (5, 4, 4),
        "{report:?}"
    );
    // The selection document names the four selected versions.
    let selection = fs::read_to_string(online.selection_path("crates-io")).unwrap();
    assert_eq!(
        selected_in(&selection),
        [
            ("proc-macro2", "1.0.107"),
            ("quote", "1.0.47"),
            ("syn", "3.0.10"),
            ("unicode-ident", "1.0.27"),
        ]
        .map(|(name, version)| (name.to_string(), version.to_string()))
    );

    // A second sync asks for the index files with validators and changes
    // nothing, and finds the crates in the store by their cksum without
    // asking (B19); the dump is inside its refresh window, so it is not
    // read again (A7).
    let report = agm_online::cargo::sync(
        &online,
        &[&repository],
        SYNC_TIME.parse().unwrap(),
        &fetcher,
    )
    .unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert!(!report.names, "the names are still fresh");
    assert_eq!((report.index_files, report.crates), (0, 0), "{report:?}");
    assert_eq!(
        (report.unchanged, report.known),
        (5, 4),
        "config.json and the index files asked, the crates not"
    );

    // A6: the snapshot of that selection.
    let lines = agm_online::release::plan(&online, "2026-12-08T19:47:50Z").unwrap();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("#1 "), "{lines:?}");
    assert!(lines[0].contains("names from the db dump"), "{lines:?}");
    let history = online
        .store
        .snapshots("crates-io")
        .unwrap()
        .expect("a history");
    let root = history.latest().expect("a snapshot").root;
    let mut paths = snapshot_paths(&online.store, root);
    paths.sort();
    assert_eq!(paths, CARGO_PATHS);
    // The name list is the dump's, not the four crates'.
    let names = index_named(&online, root, "index.crates.io/.agm-names");
    assert_eq!(
        std::str::from_utf8(&names).unwrap(),
        "cc\nserde\nsyn\ntokio\nunicode-ident\n"
    );

    // The same inputs and the same store give the same tree: nothing new.
    let lines = agm_online::release::plan(&online, "2026-12-09T00:00:00Z").unwrap();
    assert!(lines[0].contains("unchanged at #1"), "{lines:?}");

    a_cargo_seed_carries_its_index_as_structural(&online, &dir, root);

    // Eight days later the dump is due again (default `names_refresh`).
    let later: jiff::Timestamp = "2026-12-15T00:00:00Z".parse().unwrap();
    let report = agm_online::cargo::sync(&online, &[&repository], later, &fetcher).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert!(report.names, "the dump is read again after eight days");
}

#[test]
fn a_popularity_view_makes_the_sync_read_the_popularity_list() {
    // E5: a view with `roots` needs the popularity list, so the dump is
    // read for it at once, even inside the names' refresh window; the list
    // is a blob the names document names, and the online GC keeps it.
    let dir = agm_testutil::TestDir::new("e2e-cargo-popularity");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    let explicit = "[repository.crates-io]\nkind = \"cargo\"\npins = [\"syn@3\"]\n";
    fs::write(online_dir.join(CONFIG_FILE), explicit).unwrap();
    let files: Vec<(String, Vec<u8>)> = cargo_upstream_files()
        .into_iter()
        .map(|(path, body)| {
            if path.ends_with("db-dump.tar.gz") {
                (path, cargo_fixture("db-dump-2026-12-17.tar.gz"))
            } else {
                (path, body)
            }
        })
        .collect();
    let upstream = Upstream::start_paths(&dir, 1, &files);
    let fetcher = upstream.fetcher();
    let sync_at = |online: &Online| {
        let repository = online.config.repositories["crates-io"]
            .cargo()
            .expect("a cargo repository")
            .clone();
        let report =
            agm_online::cargo::sync(online, &[&repository], SYNC_TIME.parse().unwrap(), &fetcher)
                .unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        report
    };
    let names_document = || fs::read_to_string(online_dir.join("names/crates-io.json")).unwrap();

    // Without roots, the names only.
    let report = sync_at(&Online::open(&online_dir).unwrap());
    assert!(report.names);
    assert!(
        !names_document().contains("popularity"),
        "{}",
        names_document()
    );

    // With roots, the dump is read again at the same time, for the list.
    fs::write(
        online_dir.join(CONFIG_FILE),
        // Of the dump's crates, the fake upstream serves syn only, and one
        // version of it: the others are no roots here.
        format!(
            "{explicit}roots = [{{ rank = \"recent\", top = 10 }}]\n\
             exclude = [\"serde\", \"gone\", \"tiny\"]\n\
             versions = {{ policy = \"latest\" }}\n"
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let report = sync_at(&online);
    assert!(report.names, "the popularity list is due at once");
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("popularity of") && note.contains("versions left out")),
        "{:?}",
        report.notes
    );
    let document: serde_json::Value = serde_json::from_str(&names_document()).unwrap();
    let hash = Hash::from_hex(document["popularity"]["sha256"].as_str().unwrap()).unwrap();
    let blob = online
        .store
        .get(&hash)
        .unwrap()
        .expect("the popularity blob");
    assert_eq!(
        document["popularity"]["size"].as_u64(),
        Some(blob.len() as u64)
    );
    let list = agm_src_cargo::popularity::Popularity::parse(&blob).expect("cargo-popularity/1");
    assert_ne!(list.crates.len(), 0, "the list names crates");

    // Inside the refresh window, with the list kept, nothing is read.
    assert!(!sync_at(&online).names, "the names and the list are fresh");

    // The online GC keeps the list, which no snapshot holds.
    agm_online::gc::gc(&online, SYNC_TIME.parse().unwrap()).unwrap();
    assert!(
        online.store.get(&hash).unwrap().is_some(),
        "GC kept the list"
    );
}

/// A15: a seed of the A6 snapshot carries the index host's leaves as
/// structural, in `meta/`, and only the `.crate` files as payload; a site
/// that receives it without its payload still goes live, with holes.
pub(super) fn a_cargo_seed_carries_its_index_as_structural(
    online: &Online,
    dir: &Path,
    root: Hash,
) {
    let built = export(
        online,
        &ExportKind::Seed,
        &dir.join("seed"),
        "2026-12-09T00:00:00Z",
        0,
    )
    .unwrap();
    assert_eq!(built.len(), 1);
    let manifest = &built[0].manifest;
    let mut payload: Vec<&str> = manifest.transitions[0]
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    payload.sort_unstable();
    assert_eq!(payload.len(), 4, "{payload:?}");
    assert!(
        payload
            .iter()
            .all(|path| Path::new(path).extension() == Some("crate".as_ref())),
        "{payload:?}"
    );
    let index_leaves = CARGO_PATHS
        .iter()
        .filter(|path| path.starts_with("index.crates.io/"))
        .count();
    let nodes = agm_export::structure(&online.store, root).unwrap().len();
    let structural: u64 = manifest.meta.iter().map(|archive| archive.blobs).sum();
    assert_eq!(structural, (nodes + index_leaves) as u64);
    agm_site::testing::sign(&built[0].path);

    // A site imports it whole, and the snapshot goes live with no hole.
    let site_a = site(dir, "a");
    import(&built[0].path, &site_a);
    let state = ImportStore::open(&site_a)
        .unwrap()
        .state("crates-io")
        .unwrap()
        .expect("a state");
    assert_eq!((state.live, state.missing.len()), (Some(root), 0));

    // A scanner removes every payload file: the index still arrives, so
    // the snapshot goes live with the four crates as holes.
    let stripped = dir
        .join("stripped")
        .join(built[0].path.file_name().unwrap());
    copy_dir(&built[0].path, &stripped);
    fs::remove_dir_all(stripped.join("payload")).unwrap();
    let site_b = site(dir, "b");
    let report = agm_site::import::run(&stripped, &site_b, true).unwrap();
    assert!(report.ok(), "{:?}", report.notes);
    let state = ImportStore::open(&site_b)
        .unwrap()
        .state("crates-io")
        .unwrap()
        .expect("a state");
    assert_eq!((state.live, state.missing.len()), (Some(root), 4));

    a_cargo_overlay_lists_what_the_site_can_install(root, &built[0], &site_a, &site_b);
    a_real_cargo_resolves_and_fetches_from_the_site(&site_a, dir);
}

/// A11: the real `cargo` resolves and fetches a project against the site,
/// with no network: a CONNECT proxy in the test sends every host to the
/// site's `agm serve`, and cargo trusts the site's CA. A requirement the
/// mirror cannot meet fails at resolution, not at download.
pub(super) fn a_real_cargo_resolves_and_fetches_from_the_site(site: &Path, dir: &Path) {
    let Some(cargo) = std::env::var_os("CARGO") else {
        interop_skipped("cargo is not at hand ($CARGO is unset): the cargo client test is skipped");
        return;
    };
    let (view, resolver, _) = agm_site::site::open_site(site).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let server = listener.local_addr().unwrap();
    runtime.spawn(agm_serve::server::serve(
        listener,
        Arc::new(resolver),
        Arc::new(view),
        Arc::new(NoLog),
    ));
    let proxy = connect_proxy(server);

    let home = dir.join("cargo-home");
    fs::create_dir_all(&home).unwrap();
    let ca = site.join(agm_site::site::CA_DIR).join("ca.pem");
    fs::write(
        home.join("config.toml"),
        format!(
            "[http]\nproxy = \"http://{proxy}\"\ncainfo = {:?}\n\n[registries.crates-io]\nprotocol = \"sparse\"\n",
            ca.display().to_string()
        ),
    )
    .unwrap();
    let project = |name: &str, dependency: &str| {
        let path = dir.join(name);
        fs::create_dir_all(path.join("src")).unwrap();
        fs::write(
            path.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n{dependency}\n"
            ),
        )
        .unwrap();
        fs::write(path.join("src/lib.rs"), "").unwrap();
        path
    };
    let run = |project: &Path, args: &[&str]| {
        std::process::Command::new(&cargo)
            .args(args)
            .current_dir(project)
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
            .unwrap()
    };

    // Resolution through the filtered index, then the downloads, checked
    // against the index checksums by cargo itself.
    let good = project("probe", "syn = \"3\"");
    let output = run(&good, &["generate-lockfile"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lock = fs::read_to_string(good.join("Cargo.lock")).unwrap();
    for needle in [
        "name = \"syn\"\nversion = \"3.0.10\"",
        "name = \"proc-macro2\"\nversion = \"1.0.107\"",
        "name = \"quote\"\nversion = \"1.0.47\"",
        "name = \"unicode-ident\"\nversion = \"1.0.27\"",
    ] {
        assert!(lock.contains(needle), "{needle}: {lock}");
    }
    let output = run(&good, &["fetch", "--locked"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // A version the mirror lacks, and a crate it does not have, fail when
    // cargo resolves, before any download.
    for (name, dependency, says) in [
        ("old-syn", "syn = \"=2.0.19\"", "failed to select a version"),
        (
            "serde-user",
            "serde = \"1\"",
            "no matching package named `serde`",
        ),
    ] {
        let path = project(name, dependency);
        let output = run(&path, &["generate-lockfile"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{name}: {stderr}");
        assert!(stderr.contains(says), "{name}: {stderr}");
    }
    drop(runtime);
}

/// A8: the overlay of a cargo root, built at import, lists the versions
/// the site holds and whose dependencies it holds, and follows the holes.
pub(super) fn a_cargo_overlay_lists_what_the_site_can_install(
    root: Hash,
    built: &agm_export::BuiltVolume,
    site_a: &Path,
    site_b: &Path,
) {
    let crate_hash = |name: &str| {
        built.manifest.transitions[0]
            .files
            .iter()
            .find(|file| file.path.ends_with(&format!("-{name}.crate")))
            .expect("the crate file")
            .sha256
    };
    let index_paths: Vec<&str> = CARGO_PATHS
        .iter()
        .copied()
        .filter(|path| path.starts_with("index.crates.io/") && !path.ends_with("config.json"))
        .filter(|path| !path.ends_with(".agm-names"))
        .collect();

    // The whole closure arrived: one line per crate, the selected version,
    // byte for byte as upstream wrote it.
    let a = ImportStore::open(site_a).unwrap();
    let state = a.state("crates-io").unwrap().expect("a state");
    let overlay = overlay_files(a.store(), state.overlay.expect("a cargo overlay"));
    let paths: Vec<&str> = overlay.keys().map(String::as_str).collect();
    assert_eq!(paths, index_paths);
    for (path, version) in [
        ("index.crates.io/3/s/syn", "3.0.10"),
        ("index.crates.io/pr/oc/proc-macro2", "1.0.107"),
        ("index.crates.io/qu/ot/quote", "1.0.47"),
        ("index.crates.io/un/ic/unicode-ident", "1.0.27"),
    ] {
        let text = std::str::from_utf8(&overlay[path]).unwrap();
        assert_eq!(text.lines().count(), 1, "{path}: {text}");
        assert!(
            text.contains(&format!("\"vers\":\"{version}\"")),
            "{path}: {text}"
        );
        let raw = a
            .store()
            .get(&leaf(a.store(), root, path))
            .unwrap()
            .unwrap();
        assert!(
            std::str::from_utf8(&raw)
                .unwrap()
                .lines()
                .any(|line| format!("{line}\n") == text),
            "{path}: the kept line is the upstream one"
        );
    }

    // Without its payload, nothing is installable, so nothing is listed.
    let b = ImportStore::open(site_b).unwrap();
    let state = b.state("crates-io").unwrap().expect("a state");
    assert!(overlay_files(b.store(), state.overlay.expect("an overlay")).is_empty());
    let raw_syn = leaf(a.store(), root, "index.crates.io/3/s/syn");

    // Without quote, only quote goes: syn depends on it optionally, which
    // does not count (DESIGN §7.1); a required dependency would take syn
    // with it, as the filter's own tests check.
    let missing: BTreeSet<Hash> = [crate_hash("quote-1.0.47")].into();
    let without_quote = agm_import::overlay::build(a.store(), &root, &missing)
        .unwrap()
        .expect("an overlay");
    let paths: Vec<String> = overlay_files(a.store(), without_quote)
        .into_keys()
        .collect();
    assert_eq!(
        paths,
        [
            "index.crates.io/3/s/syn",
            "index.crates.io/pr/oc/proc-macro2",
            "index.crates.io/un/ic/unicode-ident"
        ]
    );

    drop((a, b));
    a_cargo_site_serves_its_overlay(root, site_a, site_b, &overlay, &index_paths, raw_syn);
    let a = ImportStore::open(site_a).unwrap();

    // A late copy, the whole volume again, fills site b's holes and its
    // overlay becomes site a's, node for node.
    let report = agm_site::import::run(&built.path, site_b, true).unwrap();
    let b = ImportStore::open(site_b).unwrap();
    assert!(report.ok(), "{:?}", report.notes);
    let state = b.state("crates-io").unwrap().expect("a state");
    assert_eq!(state.missing.len(), 0);
    let full = a.state("crates-io").unwrap().expect("a state").overlay;
    assert_eq!(state.overlay, full);

    // Activation builds the overlay before it switches: with the state's
    // overlay cleared by hand, `activate` brings it back.
    let directory = site_b.join(agm_import::import::STATE_DIR);
    let text = fs::read_to_string(directory.join("crates-io.json")).unwrap();
    let mut cleared = agm_import::RepoState::from_cjson(&text).unwrap();
    cleared.overlay = None;
    fs::write(
        directory.join("crates-io.json"),
        cleared.to_cjson().unwrap(),
    )
    .unwrap();
    b.activate("crates-io", &root).unwrap();
    assert_eq!(
        b.state("crates-io").unwrap().expect("a state").overlay,
        full
    );

    a_cargo_site_verifies_its_closure(&a, &b, raw_syn, &directory);
}

/// A10: `agm verify` checks the closure rule on the overlays: sites a and
/// b keep it, and an overlay that serves syn's raw index file breaks it.
pub(super) fn a_cargo_site_verifies_its_closure(
    a: &ImportStore,
    b: &ImportStore,
    raw_syn: Hash,
    directory: &Path,
) {
    // A10: both sites keep the closure rule.
    for site in [a, b] {
        assert_eq!(site.verify().unwrap().problems, Vec::<String>::new());
    }
    // An overlay that serves syn's raw index file breaks it: versions the
    // site lacks are listed, and so are dependencies no listed version
    // meets.
    let raw = b.store().get(&raw_syn).unwrap().expect("the raw file");
    let broken = agm_core::build::build_tree(
        b.store(),
        &[SnapshotFile {
            path: "index.crates.io/3/s/syn".to_string(),
            hash: raw_syn,
            size: raw.len() as u64,
        }],
    )
    .unwrap();
    let mut state = b.state("crates-io").unwrap().expect("a state");
    state.overlay = Some(broken);
    fs::write(directory.join("crates-io.json"), state.to_cjson().unwrap()).unwrap();
    let problems = b.verify().unwrap().problems;
    let has = |needle: &str| problems.iter().any(|problem| problem.contains(needle));
    assert!(
        has("is listed but its .crate file is not on the site"),
        "{problems:?}"
    );
    assert!(has("which no listed version meets"), "{problems:?}");
    assert!(
        problems
            .iter()
            .all(|problem| problem.starts_with("crates-io: ")),
        "{problems:?}"
    );
}

/// A9: every path of the snapshot, served as `agm serve` would. Site a
/// answers the index from its overlay, never the raw file; site b, with no
/// payload, has no index to serve and the crates are holes.
pub(super) fn a_cargo_site_serves_its_overlay(
    root: Hash,
    site_a: &Path,
    site_b: &Path,
    overlay: &BTreeMap<String, Vec<u8>>,
    index_paths: &[&str],
    raw_syn: Hash,
) {
    // A12: the static trees answer as `agm serve` does.
    static_tree_answers_as_serve(site_a, &site_a.with_extension("static"));
    static_tree_answers_as_serve(site_b, &site_b.with_extension("static"));
    for (path, response) in served(site_a, root) {
        match (index_paths.contains(&path.as_str()), response) {
            (true, Response::File { hash, .. }) => {
                assert_eq!(hash, Hash::of(&overlay[&path]), "{path}");
            }
            (false, Response::File { .. }) if !path.ends_with(".agm-names") => {}
            (false, Response::NotFound) if path.ends_with(".agm-names") => {}
            (_, response) => panic!("{path}: {response:?}"),
        }
    }
    assert_ne!(raw_syn, Hash::of(&overlay["index.crates.io/3/s/syn"]));
    for (path, response) in served(site_b, root) {
        match (index_paths.contains(&path.as_str()), response) {
            (true, Response::NotFound) => {}
            (false, Response::Gone(_)) if path.ends_with("/download") => {}
            (false, Response::File { .. }) if path.ends_with("config.json") => {}
            (false, Response::NotFound) if path.ends_with(".agm-names") => {}
            (_, response) => panic!("{path}: {response:?}"),
        }
    }
}

#[test]
fn without_a_dump_the_names_come_from_the_index_files() {
    // A7: a missing db dump is not fatal; the plan names the crates the
    // index files know and says so.
    let dir = agm_testutil::TestDir::new("e2e-cargo-nodump");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.crates-io]\nkind = \"cargo\"\npins = [\"syn@3\"]\n",
    )
    .unwrap();
    let files: Vec<(String, Vec<u8>)> = cargo_upstream_files()
        .into_iter()
        .filter(|(path, _)| !path.ends_with("db-dump.tar.gz"))
        .collect();
    let upstream = Upstream::start_paths(&dir, 1, &files);
    let online = Online::open(&online_dir).unwrap();
    let repository = online.config.repositories["crates-io"]
        .cargo()
        .expect("a cargo repository")
        .clone();
    let fetcher = upstream.fetcher();
    let synced = agm_online::cargo::sync(
        &online,
        &[&repository],
        SYNC_TIME.parse().unwrap(),
        &fetcher,
    )
    .unwrap();
    assert!(synced.failed.is_empty(), "{:?}", synced.failed);
    assert!(!synced.names, "no dump was read");
    assert!(
        synced.notes.iter().any(|note| note.contains("index files")),
        "{:?}",
        synced.notes
    );
    let lines = agm_online::release::plan(&online, SYNC_TIME).unwrap();
    assert!(lines[0].contains("names from the index files"), "{lines:?}");
    let history = online
        .store
        .snapshots("crates-io")
        .unwrap()
        .expect("a history");
    let root = history.latest().expect("a snapshot").root;
    let names = index_named(&online, root, "index.crates.io/.agm-names");
    assert_eq!(
        std::str::from_utf8(&names).unwrap(),
        "proc-macro2\nquote\nsyn\nunicode-ident\n"
    );
}

/// The versions a selection document lists, in its order.
pub(super) fn selected_in(selection: &str) -> Vec<(String, String)> {
    let document: serde_json::Value = serde_json::from_str(selection).expect("a selection");
    document["crates"]
        .as_array()
        .expect("crates")
        .iter()
        .map(|entry| {
            (
                entry["name"].as_str().expect("a name").to_string(),
                entry["version"].as_str().expect("a version").to_string(),
            )
        })
        .collect()
}

/// The bytes of the file at snapshot path `path` in the snapshot `root`.
pub(super) fn index_named(online: &Online, root: Hash, path: &str) -> Vec<u8> {
    let mut current = {
        let bytes = online.store.get(&root).unwrap().expect("the root");
        let text = std::str::from_utf8(&bytes).expect("CJSON text");
        Root::from_cjson(text).expect("the root parses").tree
    };
    for segment in path.split('/') {
        let bytes = online.store.get(&current).unwrap().expect("a node");
        let node = match Node::decode(&bytes).expect("a node decodes") {
            Node::Directory(entries) => entries
                .into_iter()
                .find(|entry| entry.name == segment)
                .unwrap_or_else(|| panic!("no {segment} in {path}")),
            Node::Bucket { children, .. } => {
                // The bucket layout is keyed by name hash; a lookup walks
                // every child, which is fine for a test-sized tree.
                let found = children.iter().find_map(|child| {
                    let bytes = online.store.get(&child.hash).unwrap().expect("a node");
                    match Node::decode(&bytes).expect("decodes") {
                        Node::Directory(entries) => {
                            entries.into_iter().find(|entry| entry.name == segment)
                        }
                        Node::Bucket { .. } => None,
                    }
                });
                found.unwrap_or_else(|| panic!("no {segment} in {path}"))
            }
        };
        if segment == path.split('/').next_back().unwrap() {
            return online.store.get(&node.hash).unwrap().expect("the leaf");
        }
        current = node.hash;
    }
    unreachable!("the loop returns at the last segment")
}
