//! Feedback mode (DESIGN §11.3, phase 6): what a site sends back, and the
//! online side's answer.

use super::*;

/// A site that missed more releases than the overlap sends its state line,
/// as `agm status` printed it, and imports the catch-up made from it
/// (I3). Bad lines are refused, each with what to do. Without
/// `keep_catchups` the export leaves the online directory as it was;
/// with it, the transition enters the history and no release list.
#[test]
fn a_site_behind_catches_up_from_its_state_line() {
    let dir = agm_testutil::TestDir::new("e2e");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    let config = format!(
        "[repository.misc]\nkind = \"http\"\nurls = [\"https://{HOST}/a.txt\", \"https://{HOST}/big.bin\"]\n\n\
         [channel.weekly]\ncadence = \"weekly\"\noverlap = 1\nseed = \"quarterly\"\n"
    );
    fs::write(online_dir.join(CONFIG_FILE), &config).unwrap();
    let online = Online::open(&online_dir).unwrap();
    let site_b = three_weeks(&dir, &online);

    // The site's state line, as `agm status` prints it.
    let now: jiff::Timestamp = "2026-12-22T00:00:00Z".parse().unwrap();
    let status = agm_site::state::status(&site_b, Some("misc"), now).unwrap();
    let line = status
        .iter()
        .find_map(|line| line.strip_prefix("  state line: "))
        .expect("a state line")
        .to_string();
    assert!(line.starts_with("misc 1-"), "{line}");

    // Lines that do not name a snapshot of a configured repository are
    // refused, every one with what to do, and nothing is written.
    let check = &line["misc 1-".len()..];
    let error = refused(&online, &dir, &format!("misc 2-{check}\nnope 1-{check}\n"));
    assert!(
        error.contains("re-check the paper") && error.contains("nope 1-"),
        "{error}"
    );
    let error = refused(&online, &dir, &format!("misc 9-{check}\n"));
    assert!(error.contains("no such snapshot"), "{error}");
    assert!(!dir.join("media-bad").exists());

    // The catch-up, typed in a file with a comment, takes B from #1 to #3
    // and leaves no trace online without `keep_catchups`.
    let typed = format!("# site b, week 52\n{}\n", line.to_lowercase());
    let lines = agm_online::catch_up::parse(&typed).unwrap();
    let before = online_files(&online_dir);
    let history = |online: &Online| online.store.snapshots("misc").unwrap().unwrap();
    let built = export(
        &online,
        &ExportKind::CatchUp(lines.clone()),
        &dir.join("media-catch-up"),
        "2026-12-22T00:00:00Z",
        0,
    )
    .unwrap();
    assert_eq!(built.len(), 1);
    let first = history(&online).snapshots[0].clone();
    let transitions_out = &built[0].manifest.transitions;
    assert_eq!(transitions_out.len(), 1);
    assert_eq!(
        (
            transitions_out[0].bases.clone(),
            transitions_out[0].result.seq
        ),
        (
            vec![Some(agm_core::volume::Base {
                seq: first.seq,
                root: first.root
            })],
            3
        )
    );
    assert_eq!(online_files(&online_dir), before);
    let tid = transitions_out[0].tid().unwrap();
    assert!(!online.store.has_transition("misc", &tid).unwrap());
    agm_site::testing::sign(&built[0].path);
    import(&built[0].path, &site_b);
    assert_eq!(seq(&site_b), 3);
    assert_eq!(get(&site_b, "a.txt").unwrap(), b"three");

    // With `keep_catchups`, the same export enters the history, and no
    // release list.
    drop(online);
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!("{config}\n[history]\nkeep_catchups = true\n"),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let releases = online.releases("weekly").unwrap().releases.len();
    export(
        &online,
        &ExportKind::CatchUp(lines),
        &dir.join("media-kept"),
        "2026-12-22T00:00:00Z",
        0,
    )
    .unwrap();
    assert!(online.store.has_transition("misc", &tid).unwrap());
    assert_eq!(online.releases("weekly").unwrap().releases.len(), releases);
}

/// Three weekly releases of `misc` with an overlap of 1: site A imports
/// each, site B only the first, so the third, whose only base is #2, does
/// not apply to it. Returns site B.
fn three_weeks(dir: &Path, online: &Online) -> PathBuf {
    let site_a = site(dir, "a");
    let site_b = site(dir, "b");
    for (week, text) in [(1_u64, "one"), (2, "two"), (3, "three")] {
        let upstream = Upstream::start(
            dir,
            week,
            &[("a.txt", text.as_bytes().to_vec()), ("big.bin", big(0))],
        );
        sync(online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
        drop(upstream);
        let time = format!("2026-12-{:02}T00:00:00Z", 7 * week);
        plan(online, &time).unwrap();
        let volume = release(online, dir, u32::try_from(week).unwrap(), &time);
        import(&volume, &site_a);
        if week == 1 {
            import(&volume, &site_b);
        }
    }
    assert_eq!((seq(&site_a), seq(&site_b)), (3, 1));
    site_b
}

/// The error of a catch-up export of the state lines `text`.
fn refused(online: &Online, dir: &Path, text: &str) -> String {
    let lines = agm_online::catch_up::parse(text).unwrap();
    export(
        online,
        &ExportKind::CatchUp(lines),
        &dir.join("media-bad"),
        "2026-12-22T00:00:00Z",
        0,
    )
    .unwrap_err()
    .to_string()
}

/// Every file below the online directory with its bytes.
fn online_files(online_dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    files_below(online_dir)
        .into_iter()
        .map(|path| {
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect()
}
