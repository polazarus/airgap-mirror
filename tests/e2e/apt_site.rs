//! An apt site end to end: a dropped `.deb` served while a kept root has
//! it (B27).

use super::serving::*;
use super::*;

/// B27, the apt grace period (protocol §12): a site that moves from
/// snapshot 1 to 2, where 2 drops a `.deb`, still serves it, from `agm
/// serve` and from the static tree, while `keep` retains 1; never an index
/// of 1; and no longer once 3 arrives and 1 leaves `keep`.
#[test]
fn an_apt_site_serves_a_dropped_deb_while_the_root_that_had_it_is_kept() {
    let dir = agm_testutil::TestDir::new("e2e-grace");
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
    let site = site(&dir, "a");
    let host = "deb.example.org";
    let dists = "debian/dists/stable";
    let curl_1 = "debian/pool/main/c/curl/curl_1_amd64.deb";
    let curl_2 = "debian/pool/main/c/curl/curl_2_amd64.deb";
    let hello = "debian/pool/main/h/hello/hello_1_amd64.deb";
    let packages_1 = format!("{dists}/main/binary-amd64/Packages-1");
    // One snapshot of `files`, released and imported.
    let mut week = 0;
    let mut next = |files: &[(&str, Vec<u8>)]| {
        week += 1;
        let files = files
            .iter()
            .map(|(path, bytes)| {
                let hash = online.store.insert(&Hash::of(bytes), bytes).unwrap();
                SnapshotFile {
                    path: format!("{host}/{path}"),
                    hash,
                    size: bytes.len() as u64,
                }
            })
            .collect();
        let time = format!("2026-12-{:02}T00:00:00Z", 6 + 7 * week);
        let line = agm_online::release::record(
            &online,
            &time,
            "deb",
            agm_online::release::Planned {
                files,
                upstream_point: format!("week {week}"),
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
        assert!(line.starts_with(&format!("deb: #{week} ")), "{line}");
        // As `agm import` does: the run ends by collecting the main store.
        let ended = import_run(&release(&online, &dir, week, &time), &site);
        assert!(ended.collected.is_some());
    };
    next(&[
        (&format!("{dists}/InRelease"), b"release 1".to_vec()),
        (&packages_1, b"packages 1".to_vec()),
        (curl_1, b"curl 1".to_vec()),
        (hello, b"hello 1".to_vec()),
    ]);
    next(&[
        (&format!("{dists}/InRelease"), b"release 2".to_vec()),
        (curl_2, b"curl 2".to_vec()),
        (hello, b"hello 1".to_vec()),
    ]);
    let state = ImportStore::open(&site)
        .unwrap()
        .state("deb")
        .unwrap()
        .unwrap();
    assert_eq!((state.seq, state.keep.len()), (2, 2), "1 is kept");
    let to = dir.join("static");
    let check = |expected: &[(&str, Option<&[u8]>)]| grace_answers(&site, &to, host, expected);
    let inrelease = format!("{dists}/InRelease");
    check(&[
        (curl_1, Some(b"curl 1")),
        (curl_2, Some(b"curl 2")),
        (hello, Some(b"hello 1")),
        (&inrelease, Some(b"release 2")),
        (&packages_1, None),
    ]);
    next(&[
        (&format!("{dists}/InRelease"), b"release 3".to_vec()),
        (curl_2, b"curl 2".to_vec()),
        (hello, b"hello 1".to_vec()),
    ]);
    check(&[
        (curl_1, None),
        (curl_2, Some(b"curl 2")),
        (&inrelease, Some(b"release 3")),
        (&packages_1, None),
    ]);
    // The import of 3 collected the blob only 1 reached, without `agm gc`
    // (protocol §7.4, R63).
    let store = ImportStore::open(&site).unwrap();
    assert!(!store.store().contains(&Hash::of(b"curl 1")).unwrap());
    assert!(store.store().contains(&Hash::of(b"curl 2")).unwrap());
}

/// Whether `agm serve` and the static tree of `site`, written to `to`,
/// answer each path of `expected` below `host` with its bytes, or `404`
/// for `None`.
pub(super) fn grace_answers(
    site: &Path,
    to: &Path,
    host: &str,
    expected: &[(&str, Option<&[u8]>)],
) {
    agm_site::static_tree::write(site, to, agm_site::static_tree::Link::Hardlink, 1).unwrap();
    let (view, _, _) = agm_site::site::open_site(site).unwrap();
    for (path, body) in expected {
        let served = match view.lookup(host, path).unwrap() {
            Response::File { hash, size, .. } => {
                let mut bytes = Vec::new();
                std::io::Read::read_to_end(
                    &mut view.open_range(hash, 0, size).unwrap(),
                    &mut bytes,
                )
                .unwrap();
                Some(bytes)
            }
            Response::NotFound => None,
            other => panic!("{path}: {other:?}"),
        };
        assert_eq!(served.as_deref(), *body, "agm serve: {path}");
        let (status, bytes, _) = file_server(&to.join("current"), host, path);
        match body {
            Some(body) => assert_eq!((status, bytes.as_slice()), (200, *body), "static: {path}"),
            None => assert_eq!(status, 404, "static: {path}"),
        }
    }
}

/// R78: `agm status` reads the validity suites from the store it has
/// already opened, so a site with an imported apt snapshot prints its
/// repository line and its suite's dates instead of redb's `InUse`.
#[test]
fn status_prints_a_repository_and_its_apt_suite_dates() {
    let dir = agm_testutil::TestDir::new("e2e-status");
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
    let site = site(&dir, "status");
    let host = "deb.example.org";
    let dists = "debian/dists/stable";
    let key = agm_sign::SigningKey::generate("Status archive <test@example.org>").unwrap();
    let release_text = "Origin: Example\nSuite: stable\n\
                   Date: Sun, 13 Dec 2026 22:15:18 UTC\n\
                   Valid-Until: Sun, 20 Dec 2026 22:15:18 UTC\n";
    let inrelease = key.sign_cleartext(release_text).unwrap().into_bytes();
    let files = [(&format!("{dists}/InRelease"), inrelease)]
        .iter()
        .map(|(path, bytes)| {
            let hash = online.store.insert(&Hash::of(bytes), bytes).unwrap();
            SnapshotFile {
                path: format!("{host}/{path}"),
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
            files,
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

    let now: jiff::Timestamp = "2026-12-16T00:00:00Z".parse().unwrap();
    let lines = agm_site::state::status(&site, Some("deb"), now).unwrap();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines[0].starts_with("deb seq=1 root="), "{lines:?}");
    assert!(
        !lines[0].contains("root=none") && !lines[0].contains("live=none"),
        "{lines:?}"
    );
    assert!(lines[0].ends_with(" missing=0"), "{lines:?}");
    // The state line parses back, and its check binds it to the root
    // (protocol §4.2.1, I2).
    let root: Hash = lines[0]
        .split(' ')
        .find_map(|field| field.strip_prefix("root="))
        .unwrap()
        .parse()
        .unwrap();
    let typed = lines[1]
        .strip_prefix("  state line: ")
        .expect("a state line");
    let parsed = agm_core::lines::StateLine::parse(typed).unwrap();
    assert_eq!((parsed.repository.as_str(), parsed.seq), ("deb", 1));
    assert!(parsed.verify(root), "{typed}");
    assert!(!parsed.verify(Hash::of(b"another root")), "{typed}");
    assert_eq!(
        lines[2],
        format!(
            "  https://{host}/{dists} date=2026-12-13T22:15:18Z \
             valid-until=2026-12-20T22:15:18Z"
        )
    );

    // Every repository prints the same lines, with a subscribed one beside
    // them, which has no state line before its first root.
    agm_site::state::subscribe(&site, "later").unwrap();
    let all = agm_site::state::status(&site, None, now).unwrap();
    assert!(
        all.contains(&"later seq=0 root=none live=none missing=0".to_string())
            && !all.iter().any(|line| line.contains("state line: later")),
        "{all:?}"
    );
    assert!(
        all.contains(&lines[0]) && all.contains(&lines[1]) && all.contains(&lines[2]),
        "{all:?}"
    );
}
