//! Weekly releases between one online directory and several sites: two
//! sites and a seeded one, a release split across volumes, holes and late
//! copies, and a key rotation (DESIGN §11.3, phase 1a).

use super::serving::*;
use super::*;

#[test]
fn weekly_releases_reach_two_sites_and_a_seeded_one() {
    let dir = agm_testutil::TestDir::new("e2e");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!(
            "[repository.misc]\nkind = \"http\"\nurls = [\"https://{HOST}/a.txt\", \"https://{HOST}/big.bin\"]\n\n\
             [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n"
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let site_a = site(&dir, "a");
    let site_b = site(&dir, "b");

    // Week 1: both sites import release 1.
    let upstream = Upstream::start(&dir, 1, &[("a.txt", b"one".to_vec()), ("big.bin", big(0))]);
    let report = sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    assert_eq!(
        (report.fetched, report.failed.len()),
        (2, 0),
        "{:?}",
        report.failed
    );
    drop(upstream);
    let lines = plan(&online, "2026-12-07T00:00:00Z").unwrap();
    assert!(lines[0].starts_with("misc: #1 "), "{lines:?}");
    assert_eq!(
        plan(&online, "2026-12-07T00:00:01Z").unwrap(),
        vec!["misc: unchanged at #1".to_string()]
    );
    let week1 = release(&online, &dir, 1, "2026-12-07T00:00:00Z");
    import(&week1, &site_a);
    import(&week1, &site_b);
    assert_eq!((seq(&site_a), seq(&site_b)), (1, 1));
    // Nothing changed: no release.
    assert!(
        export(
            &online,
            &ExportKind::Channel("weekly".to_string()),
            &dir.join("none"),
            "2026-12-07T00:00:02Z",
            0
        )
        .is_err()
    );

    // Week 2: only `a.txt` changes; site B misses the release.
    let upstream = Upstream::start(&dir, 2, &[("a.txt", b"two".to_vec()), ("big.bin", big(0))]);
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(&online, "2026-12-14T00:00:00Z").unwrap();
    let week2 = release(&online, &dir, 2, "2026-12-14T00:00:00Z");
    import(&week2, &site_a);
    assert_eq!(seq(&site_a), 2);

    // Week 3: `a.txt` changes again; release 3 has bases #1 and #2, so B
    // goes from #1 to #3 directly.
    let upstream = Upstream::start(
        &dir,
        3,
        &[("a.txt", b"three".to_vec()), ("big.bin", big(0))],
    );
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(&online, "2026-12-21T00:00:00Z").unwrap();
    let week3 = release(&online, &dir, 3, "2026-12-21T00:00:00Z");
    let manifest = fs::read_to_string(week3.join(agm_site::VOLUME_FILE)).unwrap();
    let volume = agm_core::volume::Volume::from_cjson(&manifest).unwrap();
    let transition = &volume.transitions[0];
    assert_eq!(
        transition
            .bases
            .iter()
            .map(|base| base.map(|base| base.seq))
            .collect::<Vec<_>>(),
        vec![Some(1), Some(2)]
    );
    // `keep` holds #3 and the fallback #2, and a site at #1 lacks #2's
    // `a.txt`, so both versions travel (protocol §5.1); `big.bin`, which
    // every base has, does not.
    let carried: std::collections::BTreeSet<Hash> =
        transition.files.iter().map(|file| file.sha256).collect();
    assert_eq!(
        carried,
        [Hash::of(b"two"), Hash::of(b"three")].into_iter().collect()
    );
    import(&week3, &site_a);
    import(&week3, &site_b);
    assert_eq!((seq(&site_a), seq(&site_b)), (3, 3));

    // A seed brings a new site straight to #3.
    let seed = export(
        &online,
        &ExportKind::Seed,
        &dir.join("media-seed"),
        "2026-12-21T00:00:00Z",
        0,
    )
    .unwrap();
    agm_site::testing::sign(&seed[0].path);
    let site_c = site(&dir, "c");
    import(&seed[0].path, &site_c);
    assert_eq!(seq(&site_c), 3);

    serve_and_fetch(&site_b);
}

/// Site C: the volumes of two releases in one `agm import`, backwards;
/// returns the site. Site D: the same with a digest, which names one
/// volume, so nothing is imported.
pub(super) fn import_backwards(dir: &Path, week1: &[PathBuf], week2: &[PathBuf]) -> PathBuf {
    let backwards: Vec<PathBuf> = week1.iter().chain(week2).rev().cloned().collect();
    let volumes = backwards.as_slice();
    let site_c = site(dir, "c");
    let run = agm_site::import::run_all(
        volumes,
        &site_c,
        true,
        jiff::SignedDuration::from_hours(24),
        None,
        agm_site::DEFAULT_MAX_MANIFEST,
        jiff::Timestamp::now(),
    )
    .unwrap();
    assert!(run.volumes.iter().all(|(_, report)| report.is_ok()));
    run.ended.unwrap();
    assert_eq!(seq(&site_c), 2);
    // A digest names one volume: with several, nothing is imported.
    let site_d = site(dir, "d");
    let error = agm_site::import::run_all(
        volumes,
        &site_d,
        true,
        jiff::SignedDuration::from_hours(24),
        Some("6AVP5-YA34C-KY7AK-V6NGQ"),
        agm_site::DEFAULT_MAX_MANIFEST,
        jiff::Timestamp::now(),
    )
    .err()
    .expect("a digest names one volume");
    assert!(error.to_string().contains("names one volume"), "{error}");
    assert_eq!(seq(&site_d), 0);
    site_c
}

#[test]
fn a_release_split_across_volumes_applies_in_any_order() {
    let dir = agm_testutil::TestDir::new("e2e-split");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!(
            "[repository.misc]\nkind = \"http\"\n\
             urls = [\"https://{HOST}/a.txt\", \"https://{HOST}/one.bin\", \"https://{HOST}/two.bin\"]\n\n\
             [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n"
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let weekly = ExportKind::Channel("weekly".to_string());
    let release = |n: u32, files: &[(&str, Vec<u8>)], time: &str, size: u64| {
        let upstream = Upstream::start(&dir, u64::from(n), files);
        let report = sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        drop(upstream);
        plan(&online, time).unwrap();
        let built = export(
            &online,
            &weekly,
            &dir.join(format!("media-{n}")),
            time,
            size,
        )
        .unwrap();
        built
            .iter()
            .map(|volume| {
                agm_site::testing::sign(&volume.path);
                volume.path.clone()
            })
            .collect::<Vec<_>>()
    };

    // Release 1 is two 200 kB files on volumes of 300 kB: it travels as
    // carries, with the transition beside the last one.
    let week1 = release(
        1,
        &[
            ("a.txt", b"one".to_vec()),
            ("one.bin", big(1)),
            ("two.bin", big(2)),
        ],
        "2026-12-07T00:00:00Z",
        300_000,
    );
    assert_eq!(week1.len(), 2, "{week1:?}");
    // The history records a split transition whole: its files are the
    // release's, not the pieces that travel (check C5).
    let history = online.store.history("misc").unwrap().unwrap();
    assert_eq!(history.transitions.len(), 1);
    let recorded = &history.transitions[0];
    for name in ["-a.txt", "-one.bin", "-two.bin"] {
        assert!(
            recorded.files.iter().any(|file| file.path.ends_with(name)),
            "{name}: {:?}",
            recorded.files
        );
    }
    // Release 2 changes `a.txt` only, and fits in one volume.
    let week2 = release(
        2,
        &[
            ("a.txt", b"two".to_vec()),
            ("one.bin", big(1)),
            ("two.bin", big(2)),
        ],
        "2026-12-14T00:00:00Z",
        300_000,
    );
    assert_eq!(week2.len(), 1, "{week2:?}");

    // Site A: in order.
    let site_a = site(&dir, "a");
    let report = agm_site::import::run(&week1[0], &site_a, true).unwrap();
    assert!(
        report.lines.iter().all(|line| line.ends_with(" carried")),
        "{report:?}"
    );
    assert_eq!(seq(&site_a), 0);
    import(&week1[1], &site_a);
    import(&week2[0], &site_a);
    assert_eq!(seq(&site_a), 2);

    // Site B: release 2 first, then the volumes of release 1 backwards.
    let site_b = site(&dir, "b");
    let report = agm_site::import::run(&week2[0], &site_b, true).unwrap();
    assert_eq!(report.waiting, 1, "{report:?}");
    let report = agm_site::import::run(&week1[1], &site_b, true).unwrap();
    assert_eq!((report.applied, report.waiting), (0, 1), "{report:?}");
    // The last piece: release 1 applies with its carries, then release 2
    // from staging, in one run.
    let report = agm_site::import::run(&week1[0], &site_b, true).unwrap();
    assert!(report.ok(), "{:?}", report.notes);
    assert_eq!(report.applied, 2, "{report:?}");
    assert_eq!(seq(&site_b), 2);

    let site_c = import_backwards(&dir, &week1, &week2);

    for site in [&site_a, &site_b, &site_c] {
        let store = ImportStore::open(site).unwrap();
        let state = store.state("misc").unwrap().unwrap();
        assert!(state.missing.is_empty(), "{:?}", state.missing);
        for bytes in [big(1), big(2), b"two".to_vec()] {
            assert!(store.store().contains(&Hash::of(&bytes)).unwrap());
        }
        // Every staged manifest is spent and forgotten.
        assert_eq!(store.staged_volumes().unwrap(), Vec::new());
    }
}

/// Serve what `site` imported over HTTPS, fetch both files back, and check
/// that a miss lands on the wishlist.
pub(super) fn serve_and_fetch(site_b: &Path) {
    // The names a resolver must point at the mirror (DESIGN §5.2).
    let (hosts, skipped) = agm_site::site::dns(
        site_b,
        agm_serve::dns::DnsFormat::Hosts,
        "10.0.0.5".parse().unwrap(),
    )
    .unwrap();
    assert!(hosts.ends_with(&format!("10.0.0.5\t{HOST}\n")), "{hosts}");
    assert_eq!(skipped, Vec::<String>::new());
    let (view, resolver, names) = agm_site::site::open_site(site_b).unwrap();
    assert_eq!(names, vec!["misc".to_string()]);
    let filter = agm_site::wish::WishFilter::load(site_b, &view).unwrap();
    let log = agm_site::site::FileLog::open(site_b, filter, true).unwrap();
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
        Arc::new(resolver),
        Arc::new(view),
        Arc::new(log),
    ));
    let client = Engine::new(
        HttpFetcher::new(
            Some(&site_b.join(agm_site::site::CA_DIR).join("ca.pem")),
            Some(address),
        )
        .unwrap(),
    )
    .unwrap();
    for (name, expected) in [("a.txt", b"three".to_vec()), ("big.bin", big(0))] {
        let mut body = Vec::new();
        let spec = FetchSpec {
            url: format!("https://{HOST}/{name}"),
            etag: None,
            last_modified: None,
            expected_sha256: Some(Hash::of(&expected)),
            range_from: 0,
            if_range: None,
            github: None,
            lfs: None,
        };
        client
            .block_on(fetch(client.fetcher(), &spec, &mut body))
            .unwrap();
        assert_eq!(body, expected, "{name}");
    }
    // A resumed download continues from the offset it asks for.
    let whole = big(0);
    let held = &whole[..1000];
    let spec = FetchSpec {
        url: format!("https://{HOST}/big.bin"),
        etag: None,
        last_modified: None,
        expected_sha256: Some(Hash::of(&whole)),
        range_from: 1000,
        if_range: None,
        github: None,
        lfs: None,
    };
    let mut body = held.to_vec();
    let resumed = client
        .block_on(agm_src_http::fetch_resumable(
            client.fetcher(),
            &spec,
            held,
            &mut body,
            |_| Ok(()),
        ))
        .unwrap();
    assert_eq!(
        (resumed.headers.status, resumed.headers.range_start),
        (206, Some(1000))
    );
    assert_eq!(body, whole);
    let spec = FetchSpec {
        url: format!("https://{HOST}/missing.txt"),
        etag: None,
        last_modified: None,
        expected_sha256: None,
        range_from: 0,
        if_range: None,
        github: None,
        lfs: None,
    };
    let error = client
        .block_on(fetch(client.fetcher(), &spec, &mut Vec::new()))
        .unwrap_err();
    assert_eq!(error, agm_src_http::FetchError::Status { status: 404 });
    server.abort();
    // An `http` repository names no package: its misses are no wishes
    // (protocol §10, I6).
    let wishes =
        fs::read_to_string(site_b.join(agm_site::site::LOGS_DIR).join("wishlist.log")).unwrap();
    assert_eq!(wishes, "");
}

#[test]
fn holes_late_copies_replays_and_a_resumed_export() {
    let dir = agm_testutil::TestDir::new("e2e-holes");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!(
            "[repository.misc]\nkind = \"http\"\nurls = [\"https://{HOST}/a.txt\", \"https://{HOST}/big.bin\"]\n\n\
             [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n"
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let upstream = Upstream::start(&dir, 1, &[("a.txt", b"one".to_vec()), ("big.bin", big(0))]);
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(&online, "2026-12-07T00:00:00Z").unwrap();

    // An export straight to a directory, interrupted after its archives:
    // no manifest, and the release not recorded. The re-run writes what is
    // missing and leaves the complete archives alone (protocol §5.5).
    let week1 = release(&online, &dir, 1, "2026-12-07T00:00:00Z");
    for name in [
        agm_site::VOLUME_FILE,
        agm_site::SIGNATURE_FILE,
        "README.txt",
    ] {
        let _ = fs::remove_file(week1.join(name));
    }
    let archives: Vec<PathBuf> = files_below(&week1);
    assert!(archives.len() >= 2, "{archives:?}");
    let (lost, kept) = archives.split_last().unwrap();
    fs::remove_file(lost).unwrap();
    let before: Vec<_> = kept
        .iter()
        .map(|path| fs::metadata(path).unwrap().modified().unwrap())
        .collect();
    let mut releases = online.releases("weekly").unwrap();
    releases.releases.pop();
    online.save_releases(&releases).unwrap();
    let again = release(&online, &dir, 1, "2026-12-07T00:00:00Z");
    assert_eq!(
        again, week1,
        "the same release resumes in the same directory"
    );
    let after: Vec<_> = kept
        .iter()
        .map(|path| fs::metadata(path).unwrap().modified().unwrap())
        .collect();
    assert_eq!(before, after, "a complete archive was rewritten");
    assert!(lost.is_file() && week1.join(agm_site::VOLUME_FILE).is_file());
    assert_eq!(online.releases("weekly").unwrap().releases.len(), 1);

    // A copy of the medium that lost its payload: the files become holes,
    // served `410` (protocol §6.1).
    let damaged = dir.join("damaged").join(week1.file_name().unwrap());
    copy_dir(&week1, &damaged);
    for path in files_below(&damaged) {
        if path.to_string_lossy().contains("/payload/") {
            fs::remove_file(path).unwrap();
        }
    }
    let site_a = site(&dir, "a");
    import(&damaged, &site_a);
    assert_eq!((seq(&site_a), missing(&site_a)), (1, 2));
    static_tree_answers_as_serve(&site_a, &dir.join("static-a"));
    assert_eq!(
        get(&site_a, "a.txt"),
        Err(agm_src_http::FetchError::Status { status: 410 })
    );

    // The intact copy, imported late, fills the holes.
    import(&week1, &site_a);
    assert_eq!((seq(&site_a), missing(&site_a)), (1, 0));
    // A second generation, sharing the pool with the first.
    static_tree_answers_as_serve(&site_a, &dir.join("static-a"));
    static_generations_are_switched_and_pruned(&site_a, &dir.join("static-a"));
    assert_eq!(get(&site_a, "a.txt").unwrap(), b"one");
    assert_eq!(get(&site_a, "big.bin").unwrap(), big(0));

    // Release 2; then release 1 again, replayed: it is ignored and the
    // site stays at #2.
    let upstream = Upstream::start(&dir, 2, &[("a.txt", b"two".to_vec()), ("big.bin", big(0))]);
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(&online, "2026-12-14T00:00:00Z").unwrap();
    let week2 = release(&online, &dir, 2, "2026-12-14T00:00:00Z");
    import(&week2, &site_a);
    assert_eq!(seq(&site_a), 2);
    let report = agm_site::import::run(&week1, &site_a, true).unwrap();
    assert!(report.ok(), "{:?}", report.notes);
    assert!(
        report.lines.iter().all(|line| line.ends_with(" ignored")),
        "{:?}",
        report.lines
    );
    assert_eq!(seq(&site_a), 2);
    assert_eq!(get(&site_a, "a.txt").unwrap(), b"two");
}

/// Export the next weekly release and return the volume, unsigned.
pub(super) fn release_unsigned(online: &Online, dir: &Path, n: u32, time: &str) -> PathBuf {
    let built = export(
        online,
        &ExportKind::Channel("weekly".to_string()),
        &dir.join(format!("media-{n}")),
        time,
        0,
    )
    .unwrap();
    built[0].path.clone()
}

/// A new release of `a.txt` with `body`, planned at `time`.
pub(super) fn new_upstream(online: &Online, dir: &Path, generation: u64, body: &[u8], time: &str) {
    let upstream = Upstream::start(dir, generation, &[("a.txt", body.to_vec())]);
    sync(online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(online, time).unwrap();
}

#[test]
fn a_key_rotation_travels_in_volumes() {
    use agm_sign::{Action, Policy, Statement};

    let dir = agm_testutil::TestDir::new("e2e-rotation");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!(
            "[repository.misc]\nkind = \"http\"\nurls = [\"https://{HOST}/a.txt\"]\n\n\
             [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n"
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let old = agm_site::testing::key();
    let new = agm_sign::SigningKey::generate("New <new@example.org>").unwrap();
    let site_a = site(&dir, "a");
    let site_b = site(&dir, "b");
    let epoch = |site: &Path| agm_site::trust::read_trust(site).unwrap().epoch();

    // Epoch 1, signed by the old key: trust the new one. Release 1 carries
    // it, and is still signed by the old key.
    let mut add = Statement::new(0, Action::Add);
    add.cert = Some(new.certificate_armored().unwrap());
    agm_online::statements::add(&online_dir, add).unwrap();
    agm_online::statements::sign(&online_dir, 1, old).unwrap();
    new_upstream(&online, &dir, 1, b"one", "2026-12-07T00:00:00Z");
    let week1 = release_unsigned(&online, &dir, 1, "2026-12-07T00:00:00Z");
    agm_site::testing::sign_with(&week1, old);
    import(&week1, &site_a);
    assert_eq!(epoch(&site_a), 1);

    // Epoch 2, signed by the new key: revoke the old one. Release 2 is
    // signed by the new key only.
    let mut revoke = Statement::new(0, Action::Revoke);
    revoke.cert = Some(old.certificate_armored().unwrap());
    agm_online::statements::add(&online_dir, revoke).unwrap();
    agm_online::statements::sign(&online_dir, 2, &new).unwrap();
    new_upstream(&online, &dir, 2, b"two", "2026-12-14T00:00:00Z");
    let week2 = release_unsigned(&online, &dir, 2, "2026-12-14T00:00:00Z");
    agm_site::testing::sign_with(&week2, &new);
    import(&week2, &site_a);
    assert_eq!((epoch(&site_a), seq(&site_a)), (2, 2));
    let trust = agm_site::trust::read_trust(&site_a).unwrap();
    assert!(trust.get(&old.fingerprint()).unwrap().revoked_at.is_some());

    // Site B missed release 1: release 2 brings it through both epochs.
    import(&week2, &site_b);
    assert_eq!(epoch(&site_b), 2);

    // Release 1 replayed at A: its statement is skipped, and its signer
    // is revoked now.
    let error = agm_site::import::run(&week1, &site_a, true)
        .unwrap_err()
        .to_string();
    assert!(error.starts_with("untrusted-signer: "), "{error}");
    assert_eq!(epoch(&site_a), 2);

    // Epoch 3 tightens the policy to two signers: immediate. Epoch 4
    // loosens it back, which waits for the operator at the site.
    let third = agm_sign::SigningKey::generate("Third <third@example.org>").unwrap();
    let policy = |signers: u32| {
        Policy::from_json(&format!(
            r#"{{"agm":"trust-policy/1","accept":[{{"all":[{{"signers":{signers},"algorithms":[30]}}]}}]}}"#
        ))
        .unwrap()
    };
    let mut add = Statement::new(0, Action::Add);
    add.cert = Some(third.certificate_armored().unwrap());
    agm_online::statements::add(&online_dir, add).unwrap();
    agm_online::statements::sign(&online_dir, 3, &new).unwrap();
    let mut tighten = Statement::new(0, Action::SetPolicy);
    tighten.policy = Some(policy(2));
    agm_online::statements::add(&online_dir, tighten).unwrap();
    agm_online::statements::sign(&online_dir, 4, &new).unwrap();
    let mut loosen = Statement::new(0, Action::SetPolicy);
    loosen.policy = Some(policy(1));
    agm_online::statements::add(&online_dir, loosen).unwrap();
    // Epoch 5 is under the two-signer policy of epoch 4.
    agm_online::statements::sign(&online_dir, 5, &new).unwrap();
    agm_online::statements::sign(&online_dir, 5, &third).unwrap();
    assert!(
        agm_online::statements::sign(&online_dir, 5, &third).is_err(),
        "signed twice"
    );
    new_upstream(&online, &dir, 3, b"three", "2026-12-21T00:00:00Z");
    let week3 = release_unsigned(&online, &dir, 3, "2026-12-21T00:00:00Z");
    agm_site::testing::sign_with(&week3, &new);
    // One signer is not enough under the policy of epoch 4.
    let error = agm_site::import::run(&week3, &site_a, true)
        .unwrap_err()
        .to_string();
    assert!(error.starts_with("policy-not-met: "), "{error}");
    assert_eq!(epoch(&site_a), 2, "nothing is kept from a refused volume");
    let path = week3.join(agm_site::SIGNATURE_FILE);
    let mut file = fs::read(&path).unwrap();
    file.extend(
        third
            .sign_detached(&fs::read(week3.join(agm_site::VOLUME_FILE)).unwrap())
            .unwrap(),
    );
    fs::write(&path, file).unwrap();
    let report = agm_site::import::run(&week3, &site_a, true).unwrap();
    assert!(report.ok(), "{:?}", report.notes);
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("accept-policy")),
        "{:?}",
        report.notes
    );
    assert_eq!(epoch(&site_a), 4, "the loosening waits");
    let (epoch_now, _) = agm_site::trust_chain::accept_policy(&site_a).unwrap();
    assert_eq!(epoch_now, 5);
    assert_eq!(agm_site::trust::read_policy(&site_a).unwrap().1, policy(1));
}
