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

/// A site whose copy of a carry volume lost its payload names those holes
/// in repair lines (I4): one line for the split transition, under the
/// `tid` the online history records for it whole, its indices naming
/// exactly the missing files there. A late intact copy of the carry
/// volume fills the holes, and no line is left (R95).
#[test]
fn a_site_names_its_holes_in_repair_lines() {
    let dir = agm_testutil::TestDir::new("e2e-repairs");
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
    let upstream = Upstream::start(
        &dir,
        1,
        &[
            ("a.txt", b"one".to_vec()),
            ("one.bin", big(1)),
            ("two.bin", big(2)),
        ],
    );
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    let time = "2026-12-07T00:00:00Z";
    plan(&online, time).unwrap();
    let week1: Vec<PathBuf> = export(
        &online,
        &ExportKind::Channel("weekly".to_string()),
        &dir.join("media-1"),
        time,
        300_000,
    )
    .unwrap()
    .iter()
    .map(|volume| {
        agm_site::testing::sign(&volume.path);
        volume.path.clone()
    })
    .collect();
    assert_eq!(week1.len(), 2, "{week1:?}");

    // The carry volume arrives without its payload.
    let damaged = dir.join("damaged").join(week1[0].file_name().unwrap());
    copy_dir(&week1[0], &damaged);
    for path in files_below(&damaged) {
        if path.to_string_lossy().contains("/payload/") {
            fs::remove_file(path).unwrap();
        }
    }
    let site = site(&dir, "a");
    import(&damaged, &site);
    import(&week1[1], &site);
    assert_eq!(seq(&site), 1);
    let missing: BTreeSet<Hash> = ImportStore::open(&site)
        .unwrap()
        .state("misc")
        .unwrap()
        .unwrap()
        .missing
        .into_iter()
        .collect();
    assert!(!missing.is_empty());

    let (lines, too_many) =
        agm_site::state::repairs(&site, Some("misc"), agm_core::lines::Request::Retry).unwrap();
    assert_eq!((lines.len(), too_many), (1, None), "{lines:?}");
    let line = agm_core::lines::RepairLine::parse(&lines[0]).unwrap();
    assert_eq!(
        (line.seq, line.request),
        (1, agm_core::lines::Request::Retry)
    );
    assert!(online.store.has_transition("misc", &line.tid).unwrap());
    let named: BTreeSet<Hash> = line
        .indices
        .iter()
        .flat_map(|range| range.first..=range.last)
        .map(|index| {
            online
                .store
                .transition_file("misc", &line.tid, index)
                .unwrap()
                .expect("an index of the recorded transition")
                .sha256
        })
        .collect();
    assert_eq!(named, missing);
    let (alternatives, _) =
        agm_site::state::repairs(&site, None, agm_core::lines::Request::Alternatives).unwrap();
    let alternative = agm_core::lines::RepairLine::parse(&alternatives[0]).unwrap();
    assert_eq!(
        (alternative.request, alternative.indices),
        (agm_core::lines::Request::Alternatives, line.indices)
    );

    review_of_holes(&dir, &site, &lines[0], &missing);
    report_of_holes(&dir, &site, &missing);

    // The intact carry volume, late, fills the holes on its own.
    import(&week1[0], &site);
    assert_eq!(super::missing(&site), 0);
    let (lines, _) =
        agm_site::state::repairs(&site, Some("misc"), agm_core::lines::Request::Retry).unwrap();
    assert_eq!(lines, Vec::<String>::new());
}

/// The review of the paper lines (I9): the state line matches the site,
/// and the repair line's files are shown by index, each missing hash with
/// its path below the upstream host.
fn review_of_holes(dir: &Path, site: &Path, repair: &str, missing: &BTreeSet<Hash>) {
    let state = feedback_lines(site);
    let state = state.lines().next().unwrap();
    let file = dir.join("lines.txt");
    fs::write(&file, format!("{state}\n\n{repair}\n")).unwrap();
    let review = agm_site::review::review(site, &file).unwrap();
    assert_eq!(
        review[0],
        format!("state line {state}: misc is at snapshot 1 (this site's latest snapshot)")
    );
    assert!(
        review[1].starts_with("repair line: misc, transition 1 ")
            && review[1].ends_with(&format!(": send again {} files", missing.len())),
        "{review:?}"
    );
    assert_eq!(review.len(), 2 + missing.len(), "{review:?}");
    for hash in missing {
        assert!(
            review[2..].iter().any(|line| line.starts_with("  file ")
                && line.contains(&format!("misc:{HOST}/"))
                && line.ends_with(&format!(" ({hash})"))),
            "{hash} with its path in {review:?}"
        );
    }
}

/// The report about `misc` (I8): its snapshot, the two volumes imported
/// and their results, its holes under `retry`, in protocol §4.3's order;
/// writing it takes the imports off the site's log, so the next report has
/// none.
fn report_of_holes(dir: &Path, site: &Path, missing: &BTreeSet<Hash>) {
    let logged = agm_site::imports::read(site).unwrap();
    assert_eq!(logged.len(), 2, "{logged:?}");
    let request = agm_site::report::Request {
        repositories: vec!["misc".to_string()],
        repairs: Some(agm_core::lines::Request::Retry),
        scan: Vec::new(),
        created: "2026-12-09T08:00:00.25Z".parse().unwrap(),
        have: false,
    };
    let file = dir.join("report.json");
    agm_site::report::write(site, &file, None, &request).unwrap();
    let text = fs::read_to_string(&file).unwrap();
    let report = agm_core::report::Report::from_cjson(&text).unwrap();
    let state = ImportStore::open(site)
        .unwrap()
        .state("misc")
        .unwrap()
        .unwrap();
    let imports: Vec<String> = logged
        .iter()
        .map(|entry| {
            let errors: Vec<String> = entry
                .errors
                .iter()
                .map(|code| format!("\"{code}\""))
                .collect();
            format!(
                r#"{{"bundle":"{}","volume":{},"result":"{}","errors":[{}]}}"#,
                entry.bundle,
                entry.volume,
                entry.result.as_str(),
                errors.join(",")
            )
        })
        .collect();
    let retry: Vec<String> = missing.iter().map(|hash| format!("\"{hash}\"")).collect();
    assert_eq!(
        text,
        format!(
            r#"{{"agm":"report/1","created":"2026-12-09T08:00:00Z","agm_version":"{}","#,
            env!("CARGO_PKG_VERSION")
        ) + r#""formats":{"volume":[1],"archive":["zip","tar"],"tree":[1],"snapshot":[1]},"#
            + &format!(
                r#""repositories":{{"misc":{{"seq":1,"root":"{}"}}}},"imports":[{}],"#,
                state.root.unwrap(),
                imports.join(",")
            )
            + &format!(
                r#""pending":[],"held":[],"repair":{{"alternatives":[],"retry":[{}]}},"#,
                retry.join(",")
            )
            + r#""wishlist":[],"scan":{"cargo":[],"cargo-git":[],"pypi":[],"rust-toolchain":[],"python":[]}}"#
    );
    assert_eq!(report.repositories["misc"].seq, 1);
    assert!(
        report
            .imports
            .iter()
            .all(|import| import.result == agm_core::report::ImportResult::Applied),
        "{:?}",
        report.imports
    );
    report_review(site, &file, &state.root.unwrap(), missing);
    assert_eq!(agm_site::imports::read(site).unwrap(), Vec::new());
    let again = agm_site::report::build(site, &request).unwrap();
    assert_eq!(again.report.imports, Vec::new());
}

/// The review of the report (I9): every section, each retried hash with
/// its path.
fn report_review(site: &Path, file: &Path, root: &Hash, missing: &BTreeSet<Hash>) {
    let review = agm_site::review::review(site, file).unwrap();
    let text = review.join("\n");
    for title in [
        "formats: volume [1], archive zip, tar, tree [1], snapshot [1]",
        "repositories (1):",
        "imports (2):",
        "pending (0):",
        "held (0):",
        "repair, find alternatives for (0):",
        "wishlist (0):",
        "scan, cargo (0):",
        "scan, cargo-git (0):",
        "scan, pypi (0):",
        "scan, rust-toolchain (0):",
        "scan, python (0):",
    ] {
        assert!(review.iter().any(|line| line == title), "{title} in {text}");
    }
    assert!(review[0].starts_with("report written 2026-12-09T08:00:00Z by agm "));
    assert!(text.contains(&format!(", root {root}")), "{text}");
    assert!(
        text.contains(&format!("repair, send again ({}):", missing.len())),
        "{text}"
    );
    for hash in missing {
        assert!(
            review
                .iter()
                .any(|line| line.starts_with(&format!("  misc:{HOST}/"))
                    && line.ends_with(&format!(" ({hash})"))),
            "{hash} in {text}"
        );
    }
}

/// Retries (I5): a site at the latest snapshot whose copy lost its
/// payload gets those files back in a carry at that snapshot; a site
/// behind gets them inside its catch-up. A repair line asking for
/// alternatives of an `http` repository, naming an unknown transition or
/// a file outside one, or
/// sent without its repository's state line, is refused.
#[test]
fn retried_files_fill_the_holes_they_name() {
    let dir = agm_testutil::TestDir::new("e2e-retry");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!(
            "[repository.misc]\nkind = \"http\"\nurls = [\"https://{HOST}/a.txt\", \"https://{HOST}/big.bin\"]\n\n\
             [channel.weekly]\ncadence = \"weekly\"\noverlap = 1\nseed = \"quarterly\"\n"
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let week = |n: u64, text: &str| {
        let upstream = Upstream::start(
            &dir,
            n,
            &[("a.txt", text.as_bytes().to_vec()), ("big.bin", big(0))],
        );
        sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
        drop(upstream);
        let time = format!("2026-12-{:02}T00:00:00Z", 7 * n);
        plan(&online, &time).unwrap();
        release(&online, &dir, u32::try_from(n).unwrap(), &time)
    };
    let week1 = week(1, "one");
    let damaged = without_payload(&dir, &week1);
    let site_a = site(&dir, "a");
    let site_b = site(&dir, "b");
    import(&damaged, &site_a);
    import(&damaged, &site_b);
    assert_eq!((super::missing(&site_a), super::missing(&site_b)), (2, 2));

    // Site A, at the latest snapshot: a carry at #1 brings the files.
    let lines_a = feedback_lines(&site_a);
    refusals(&online, &dir, &lines_a);
    let input = agm_online::catch_up::parse(&lines_a).unwrap();
    let warnings = agm_online::catch_up::warnings(&online, &input).unwrap();
    assert!(
        warnings.len() == 1 && warnings[0].contains("a.txt, a file scanners rarely remove"),
        "{warnings:?}"
    );
    let built = export(
        &online,
        &ExportKind::CatchUp(input),
        &dir.join("media-a"),
        "2026-12-08T00:00:00Z",
        0,
    )
    .unwrap();
    let carry = &built[0].manifest.transitions[0];
    assert!(carry.is_carry() && carry.files.len() == 2, "{carry:?}");
    agm_site::testing::sign(&built[0].path);
    import(&built[0].path, &site_a);
    assert_eq!((seq(&site_a), super::missing(&site_a)), (1, 0));
    assert_eq!(get(&site_a, "a.txt").unwrap(), b"one");

    // Site B, behind: its catch-up to #2 carries the retried files too,
    // `big.bin`, which #1 already reached, and the old `a.txt`.
    week(2, "two");
    let input = agm_online::catch_up::parse(&feedback_lines(&site_b)).unwrap();
    let built = export(
        &online,
        &ExportKind::CatchUp(input),
        &dir.join("media-b"),
        "2026-12-15T00:00:00Z",
        0,
    )
    .unwrap();
    let hashes: BTreeSet<Hash> = built[0].manifest.transitions[0]
        .files
        .iter()
        .map(|file| file.sha256)
        .collect();
    assert_eq!(
        hashes,
        [Hash::of(b"one"), Hash::of(b"two"), Hash::of(&big(0))]
            .into_iter()
            .collect()
    );
    report_gives_the_same(&online, &dir, &site_b, &built[0].manifest.transitions);
    agm_site::testing::sign(&built[0].path);
    import(&built[0].path, &site_b);
    assert_eq!((seq(&site_b), super::missing(&site_b)), (2, 0));
    assert_eq!(get(&site_b, "big.bin").unwrap(), big(0));
}

/// The site's report (I10) gives the catch-up its lines gave, `expected`;
/// one asking to retry a blob no kept root reaches, or from a site that
/// reads no format 1 volume, is refused.
fn report_gives_the_same(
    online: &Online,
    dir: &Path,
    site: &Path,
    expected: &[agm_core::volume::Transition],
) {
    let request = agm_site::report::Request {
        repositories: vec!["misc".to_string()],
        repairs: Some(agm_core::lines::Request::Retry),
        scan: Vec::new(),
        created: "2026-12-15T00:00:00Z".parse().unwrap(),
        have: false,
    };
    let report = agm_site::report::build(site, &request).unwrap().report;
    let catch_up = |report: &agm_core::report::Report| {
        agm_online::catch_up::parse(&report.to_cjson().unwrap()).and_then(|input| {
            export(
                online,
                &ExportKind::CatchUp(input),
                &dir.join("media-report"),
                "2026-12-15T00:00:00Z",
                0,
            )
        })
    };
    let built = catch_up(&report).unwrap();
    assert_eq!(built[0].manifest.transitions, expected);

    let mut stray = report.clone();
    stray
        .repair
        .retry
        .push(Hash::of(b"not from this repository"));
    let error = catch_up(&stray).unwrap_err().to_string();
    assert!(error.contains("reached by no kept root"), "{error}");
    let mut newer = report;
    newer.formats.volume = vec![2];
    let error = catch_up(&newer).unwrap_err().to_string();
    assert!(error.contains("does not read volume format 1"), "{error}");
}

/// A copy of `volume` without its payload, so every file is a hole.
fn without_payload(dir: &Path, volume: &Path) -> PathBuf {
    let damaged = dir.join("damaged").join(volume.file_name().unwrap());
    copy_dir(volume, &damaged);
    for path in files_below(&damaged) {
        if path.to_string_lossy().contains("/payload/") {
            fs::remove_file(path).unwrap();
        }
    }
    damaged
}

/// A site's state line and its retry lines, as a typed file.
fn feedback_lines(site: &Path) -> String {
    let now: jiff::Timestamp = "2026-12-22T00:00:00Z".parse().unwrap();
    let status = agm_site::state::status(site, Some("misc"), now).unwrap();
    let state = status
        .iter()
        .find_map(|line| line.strip_prefix("  state line: "))
        .expect("a state line");
    let (repairs, _) =
        agm_site::state::repairs(site, Some("misc"), agm_core::lines::Request::Retry).unwrap();
    assert_eq!(repairs.len(), 1, "{repairs:?}");
    format!("{state}\n{}\n", repairs[0])
}

/// Repair lines that cannot be answered, each refused with what to do.
fn refusals(online: &Online, dir: &Path, lines: &str) {
    let (state, repair) = lines.trim_end().split_once('\n').unwrap();
    let line = agm_core::lines::RepairLine::parse(repair).unwrap();
    let rendered = |tid: &str, request, last: u64| {
        agm_core::lines::RepairLine::new(
            "misc",
            line.seq,
            tid,
            request,
            vec![agm_core::lines::IndexRange { first: 0, last }],
        )
        .render()
        .unwrap()
    };
    let retry = agm_core::lines::Request::Retry;
    for (text, expected) in [
        (
            rendered(&line.tid, agm_core::lines::Request::Alternatives, 0),
            "alternatives are found for cargo and PyPI repositories only",
        ),
        (rendered("00000000", retry, 0), "no such transition"),
        (rendered(&line.tid, retry, 99), "is not in the transition"),
    ] {
        let error = refused(online, dir, &format!("{state}\n{text}\n"));
        assert!(error.contains(expected), "{expected}: {error}");
    }
    // Without the repository's state line.
    let error = export(
        online,
        &ExportKind::CatchUp(agm_online::catch_up::Input {
            states: Vec::new(),
            repairs: vec![line],
            report: None,
            have: None,
        }),
        &dir.join("media-bad"),
        "2026-12-22T00:00:00Z",
        0,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("send the repository's state line"),
        "{error}"
    );
}

/// Wishes and scans in the cargo and `PyPI` selections (I11): a wished
/// crate and a scanned `PyPI` pin are in the next snapshots, with their
/// closures; a crate upstream lacks and a version `PyPI` does not list are
/// dropped with a note; a wish for an unmirrored git repository is listed
/// for the operator and adds nothing; and no file of the online directory
/// holds a trace of the input.
#[test]
fn wishes_and_scans_enter_the_cargo_and_pypi_selections() {
    let dir = agm_testutil::TestDir::new("e2e-wishes");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.crates-io]\nkind = \"cargo\"\n\n\
         [repository.pypi]\nkind = \"pypi\"\n\
         targets = [{ python = [\"3.13\"], platform = [\"manylinux_2_41_x86_64\"] }]\n\
         pins = [\"six\"]\n",
    )
    .unwrap();
    let mut files = super::cargo::cargo_upstream_files();
    files.extend(super::pypi::pypi_upstream());
    let upstream = Upstream::start_paths(&dir, 1, &files);
    let mut online = Online::open(&online_dir).unwrap();
    let wish = |url: &str| agm_core::report::Wish {
        url: url.to_string(),
        hits: 2,
    };
    let scan = agm_core::report::Scan {
        pypi: vec![
            ["MarkupSafe".to_string(), "3.0.3".to_string()],
            ["markupsafe".to_string(), "9.9.9".to_string()],
        ],
        ..agm_core::report::Scan::default()
    };
    online.asked = agm_online::wishes::asked(
        &online.config,
        &BTreeSet::from(["crates-io".to_string(), "pypi".to_string()]),
        &[
            wish("https://static.crates.io/crates/syn/3.0.10/download"),
            wish("https://index.crates.io/no/-s/no-such-crate"),
            wish("https://github.com/someone/private-tool.git/info/refs"),
        ],
        &scan,
    );
    assert_eq!(
        online.asked.unserved.len(),
        1,
        "{:?}",
        online.asked.unserved
    );
    assert!(
        online.asked.unserved[0].starts_with("https://github.com/someone/private-tool.git"),
        "{:?}",
        online.asked.unserved
    );
    let report = sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    for dropped in [
        "the wish for no-such-crate * is dropped",
        "the wish for markupsafe 9.9.9 is dropped",
    ] {
        assert!(
            report.notes.iter().any(|note| note.contains(dropped)),
            "{dropped}: {:?}",
            report.notes
        );
    }
    drop(upstream);
    plan(&online, "2026-12-27T00:00:00Z").unwrap();
    let paths = |id: &str| {
        let root = online
            .store
            .snapshots(id)
            .unwrap()
            .unwrap()
            .latest()
            .unwrap()
            .root;
        super::serving::snapshot_paths(&online.store, root)
    };
    let crates = paths("crates-io");
    for path in [
        "static.crates.io/crates/syn/3.0.10/download",
        "static.crates.io/crates/unicode-ident/1.0.27/download",
    ] {
        assert!(crates.iter().any(|at| at == path), "{path} in {crates:?}");
    }
    let projects = paths("pypi");
    assert!(
        projects
            .iter()
            .any(|path| path.contains("/markupsafe-3.0.3-cp313-")),
        "{projects:?}"
    );

    // Nothing of the input is kept: the wish for a crate upstream lacks,
    // the version PyPI does not list and the git repository leave no trace.
    drop(online);
    for path in files_below(&online_dir) {
        let bytes = fs::read(&path).unwrap();
        for trace in [&b"no-such-crate"[..], b"private-tool", b"9.9.9"] {
            assert!(
                !bytes.windows(trace.len()).any(|window| window == trace),
                "{} holds {:?}",
                path.display(),
                String::from_utf8_lossy(trace)
            );
        }
    }
}

/// The cargo upstream of the tests, with unicode-ident 1.0.26's index line
/// naming `stand_in`, which it serves as that version's `.crate`.
fn stand_in_upstream(stand_in: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut files = super::cargo::cargo_upstream_files();
    let index = files
        .iter_mut()
        .find(|(path, _)| path == "index.crates.io/un/ic/unicode-ident")
        .unwrap();
    let text = String::from_utf8(index.1.clone()).unwrap();
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        let mut entry: serde_json::Value = serde_json::from_str(line).unwrap();
        if entry["vers"] == "1.0.26" {
            entry["cksum"] = Hash::of(stand_in).to_hex().into();
        }
        lines.push(entry.to_string());
    }
    index.1 = (lines.join("\n") + "\n").into_bytes();
    files.push((
        "static.crates.io/crates/unicode-ident/1.0.26/download".to_string(),
        stand_in.to_vec(),
    ));
    files
}

/// A report of `crates-io` at `seq` and `root` asking alternatives for
/// `named`.
fn alternatives_report(seq: u64, root: Hash, named: Hash) -> agm_online::catch_up::Input {
    agm_online::catch_up::Input {
        report: Some(agm_online::catch_up::Reported {
            repositories: BTreeMap::from([(
                "crates-io".to_string(),
                agm_core::volume::Base { seq, root },
            )]),
            retry: Vec::new(),
            alternatives: vec![named],
            ..agm_online::catch_up::Reported::default()
        }),
        ..agm_online::catch_up::Input::default()
    }
}

/// Alternatives (I13, protocol §4.5): a report naming the `.crate` of
/// unicode-ident 1.0.27 cannot be exported until a run takes it; the run
/// that does syncs without that version, so the next snapshot carries
/// 1.0.26, which proc-macro2's `^1.0` accepts, and the catch-up to it is
/// exported.
#[test]
fn alternatives_replace_a_named_version() {
    const STAND_IN: &[u8] = b"a stand-in for unicode-ident 1.0.26";
    let dir = agm_testutil::TestDir::new("e2e-alternatives");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.crates-io]\nkind = \"cargo\"\npins = [\"proc-macro2@1\"]\n\n\
         [channel.weekly]\ncadence = \"weekly\"\noverlap = 1\nseed = \"quarterly\"\n",
    )
    .unwrap();
    let files = stand_in_upstream(STAND_IN);
    let named = Hash::of(&super::cargo::cargo_fixture("unicode-ident-1.0.27.crate"));
    let upstream = Upstream::start_paths(&dir, 1, &files);
    let mut online = Online::open(&online_dir).unwrap();
    let report = sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    plan(&online, "2026-12-27T00:00:00Z").unwrap();
    let latest = |online: &Online| {
        online
            .store
            .snapshots("crates-io")
            .unwrap()
            .unwrap()
            .latest()
            .unwrap()
            .clone()
    };
    let first = latest(&online);
    let ident = |online: &Online, root| {
        super::serving::snapshot_paths(&online.store, root)
            .into_iter()
            .filter(|path| path.contains("/unicode-ident/"))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ident(&online, first.root),
        ["static.crates.io/crates/unicode-ident/1.0.27/download"]
    );

    let input = alternatives_report(first.seq, first.root, named);
    let error = export(
        &online,
        &ExportKind::CatchUp(input.clone()),
        &dir.join("refused"),
        "2026-12-27T00:00:01Z",
        0,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("`agm answer`"), "{error}");

    // The run takes them: unicode-ident 1.0.27 is not there for it.
    let unavailable = agm_online::catch_up::alternatives(&online, &input).unwrap();
    assert_eq!(
        unavailable,
        BTreeMap::from([("crates-io".to_string(), BTreeSet::from([named]))])
    );
    online
        .take_asked(agm_online::wishes::Asked {
            unavailable,
            ..agm_online::wishes::Asked::default()
        })
        .unwrap();
    let report = sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("unicode-ident: 1 version(s) left out for this run")),
        "{:?}",
        report.notes
    );
    drop(upstream);
    plan(&online, "2026-12-28T00:00:00Z").unwrap();
    let second = latest(&online);
    assert_eq!(second.seq, first.seq + 1);
    assert_eq!(
        ident(&online, second.root),
        ["static.crates.io/crates/unicode-ident/1.0.26/download"]
    );
    assert!(
        super::serving::snapshot_paths(&online.store, second.root)
            .iter()
            .any(|path| path == "static.crates.io/crates/proc-macro2/1.0.107/download")
    );
    let built = export(
        &online,
        &ExportKind::CatchUp(input),
        &dir.join("media"),
        "2026-12-28T00:00:01Z",
        0,
    )
    .unwrap();
    assert_eq!(built.len(), 1);
}

/// The input of a recovery: the report and the have list, as files.
fn recovery_files(report: &str, have: &[u8]) -> agm_online::catch_up::Input {
    agm_online::catch_up::parse_files(&[
        ("report.json".to_string(), report.as_bytes().to_vec()),
        ("have.sha256".to_string(), have.to_vec()),
    ])
    .unwrap()
}

/// `report` with the have list `hashes` written as `have.sha256` would be
/// (sorted or not), its summary in the report to match.
fn tampered(report: &str, hashes: &[Hash]) -> (String, Vec<u8>) {
    let mut bytes = b"AGMH\x01\0\0\0".to_vec();
    bytes.extend((hashes.len() as u64).to_be_bytes());
    for hash in hashes {
        bytes.extend(hash.as_bytes());
    }
    let digest = Hash::of(&bytes);
    bytes.extend(digest.as_bytes());
    let mut parsed = agm_core::report::Report::from_cjson(report).unwrap();
    let recovery = parsed.recovery.as_mut().unwrap();
    recovery.have.count = hashes.len() as u64;
    recovery.have.digest = Hash::of(&bytes);
    (parsed.to_cjson().unwrap(), bytes)
}

/// The have lists recovery refuses (protocol §4.5): one with a hash no
/// snapshot accounts for, an unsorted one, and one that lacks a kept root.
/// Nothing is exported.
fn have_lists_refused(online: &Online, dir: &Path, report: &str, have: &[u8]) {
    let list = agm_core::have::Have::from_bytes(have).unwrap().hashes;
    let keep = agm_core::report::Report::from_cjson(report)
        .unwrap()
        .recovery
        .unwrap()
        .keep;

    let unknown = [list.clone(), vec![Hash::of(b"not of misc")]].concat();
    let mut sorted = unknown.clone();
    sorted.sort();
    let mut unsorted = list.clone();
    unsorted.reverse();
    let without_root: Vec<Hash> = list.iter().copied().filter(|h| *h != keep[0]).collect();
    for (hashes, expected) in [
        (sorted, "no snapshot of misc accounts for"),
        (unsorted, "is malformed"),
        (without_root, "does not list it"),
    ] {
        let (text, bytes) = tampered(report, &hashes);
        let error = export(
            online,
            &ExportKind::CatchUp(recovery_files(&text, &bytes)),
            &dir.join("media-bad"),
            "2026-12-22T00:00:00Z",
            0,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(expected), "{expected}: {error}");
    }
}

/// Recovery (I14, protocol §4.4, §4.5): a site at #1, which the history
/// no longer holds, cannot catch up by its state line; its report and
/// have list bring it to the latest snapshot, carrying only what it
/// lacks. A list with a hash no snapshot accounts for, an unsorted list
/// and a `keep` root the list lacks are refused.
#[test]
fn a_site_older_than_the_history_recovers_with_a_have_list() {
    let dir = agm_testutil::TestDir::new("e2e-recovery");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!(
            "[repository.misc]\nkind = \"http\"\nurls = [\"https://{HOST}/a.txt\", \"https://{HOST}/big.bin\"]\n\n\
             [history]\nretention = \"7d\"\nmetadata_retention = \"60d\"\n"
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let week = |n: u64, text: &str| {
        let upstream = Upstream::start(
            &dir,
            n,
            &[("a.txt", text.as_bytes().to_vec()), ("big.bin", big(0))],
        );
        sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
        drop(upstream);
        plan(&online, &format!("2026-12-{:02}T00:00:00Z", 7 * n)).unwrap();
    };
    week(1, "one");
    let seed = export(
        &online,
        &ExportKind::Seed,
        &dir.join("seed"),
        "2026-12-07T00:00:01Z",
        0,
    )
    .unwrap();
    agm_site::testing::sign(&seed[0].path);
    let site = site(&dir, "a");
    import(&seed[0].path, &site);
    week(2, "two");
    week(3, "three");
    agm_online::gc::gc(&online, "2026-12-21T00:00:01Z".parse().unwrap()).unwrap();
    let history = online.store.snapshots("misc").unwrap().unwrap();
    assert!(history.snapshots.iter().all(|snapshot| snapshot.seq > 1));

    // Its state line names a snapshot older than the history.
    let status =
        agm_site::state::status(&site, Some("misc"), "2026-12-22T00:00:00Z".parse().unwrap())
            .unwrap();
    let state = status
        .iter()
        .find_map(|line| line.strip_prefix("  state line: "))
        .expect("a state line");
    let error = refused(&online, &dir, &format!("{state}\n"));
    assert!(error.contains("older than the history"), "{error}");

    let report_file = dir.join("report.json");
    let have_file = dir.join("have.sha256");
    let request = agm_site::report::Request {
        repositories: vec!["misc".to_string()],
        repairs: None,
        scan: Vec::new(),
        created: "2026-12-22T00:00:00Z".parse().unwrap(),
        have: true,
    };
    agm_site::report::write(&site, &report_file, Some(&have_file), &request).unwrap();
    let report = fs::read_to_string(&report_file).unwrap();
    let have = fs::read(&have_file).unwrap();
    let reviewed = agm_site::review::review(&site, &report_file).unwrap();
    assert!(
        reviewed
            .iter()
            .any(|line| line.starts_with("recovery of misc: a have list of ")),
        "{reviewed:?}"
    );
    have_lists_refused(&online, &dir, &report, &have);

    // Accepted: from nothing to #3, carrying only what the site lacks.
    let built = export(
        &online,
        &ExportKind::CatchUp(recovery_files(&report, &have)),
        &dir.join("media"),
        "2026-12-22T00:00:00Z",
        0,
    )
    .unwrap();
    let transition = &built[0].manifest.transitions[0];
    assert_eq!(
        (transition.bases.as_slice(), transition.result.seq),
        (&[None][..], 3)
    );
    assert_eq!(transition.keep, [transition.result.root]);
    assert!(
        transition
            .files
            .iter()
            .all(|file| !file.path.contains("big.bin")),
        "{:?}",
        transition.files
    );
    agm_site::testing::sign(&built[0].path);
    import(&built[0].path, &site);
    assert_eq!((seq(&site), super::missing(&site)), (3, 0));
    assert_eq!(get(&site, "a.txt").unwrap(), b"three");
    assert_eq!(get(&site, "big.bin").unwrap(), big(0));
}

/// A site of `crates-io`, the seed `volume` imported.
fn cargo_site(dir: &Path, volume: &Path) -> PathBuf {
    let site = dir.join("site");
    agm_site::site::init(&site, "site").unwrap();
    agm_site::testing::trust(&site);
    ImportStore::open(&site)
        .unwrap()
        .set_structural_missing("crates-io", &[])
        .unwrap();
    import(volume, &site);
    site
}

/// The report of `site` about `crates-io`: its state, a wish for `syn`,
/// a scanned crate and a git repository nobody mirrors.
fn answer_report(site: &Path, syn: &str) -> agm_core::report::Report {
    let request = agm_site::report::Request {
        repositories: vec!["crates-io".to_string()],
        repairs: None,
        scan: Vec::new(),
        created: "2026-12-28T00:00:00Z".parse().unwrap(),
        have: false,
    };
    let mut report = agm_site::report::build(site, &request).unwrap().report;
    report.wishlist.push(agm_core::report::Wish {
        url: format!("https://{syn}"),
        hits: 4,
    });
    report
        .scan
        .cargo
        .push(["quote".to_string(), "1.0.47".to_string()]);
    report.scan.cargo_git.push([
        "https://github.com/someone/private-tool".to_string(),
        "a".repeat(40),
    ]);
    report
}

/// `agm answer` (I15, decision 66): a site at #1 of `crates-io` sends its
/// report, with a wish for syn, a scan naming a git repository nobody
/// mirrors, and its state. One call syncs and plans `crates-io` with syn
/// pinned for the run, exports the catch-up to #2, which brings it, and
/// lists the git repository for the operator. The online directory keeps
/// nothing of the input, and the next plan, without it, is as configured.
#[test]
fn one_answer_takes_a_report_end_to_end() {
    let dir = agm_testutil::TestDir::new("e2e-answer");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.crates-io]\nkind = \"cargo\"\npins = [\"proc-macro2@1\"]\n",
    )
    .unwrap();
    let files = super::cargo::cargo_upstream_files();
    let upstream = Upstream::start_paths(&dir, 1, &files);
    let mut online = Online::open(&online_dir).unwrap();
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    plan(&online, "2026-12-27T00:00:00Z").unwrap();
    let seed = export(
        &online,
        &ExportKind::Seed,
        &dir.join("seed"),
        "2026-12-27T00:00:01Z",
        0,
    )
    .unwrap();
    agm_site::testing::sign(&seed[0].path);
    let site = cargo_site(&dir, &seed[0].path);
    let syn = "static.crates.io/crates/syn/3.0.10/download";
    let has = |path: &str| {
        let (view, _, _) = agm_site::site::open_site(&site).unwrap();
        let (host, rest) = path.split_once('/').unwrap();
        matches!(view.lookup(host, rest).unwrap(), Response::File { .. })
    };
    assert!(!has(syn));

    let report = answer_report(&site, syn);
    let text = report.to_cjson().unwrap();
    let input =
        agm_online::catch_up::parse_files(&[("report.json".to_string(), text.into_bytes())])
            .unwrap();
    let answered = agm_online::answer::answer(
        &mut online,
        input,
        &upstream.fetcher(),
        "2026-12-28T00:00:00Z".parse().unwrap(),
        &dir.join("answer"),
        0,
        None,
    )
    .unwrap();
    drop(upstream);
    assert_eq!(answered.touched, BTreeSet::from(["crates-io".to_string()]));
    assert_eq!(
        answered.pinned,
        ["crates-io: pin quote@=1.0.47", "crates-io: pin syn@=3.0.10"]
    );
    assert_eq!(answered.sync.as_ref().unwrap().failed, Vec::<String>::new());
    assert_eq!(answered.unserved.len(), 1, "{:?}", answered.unserved);
    assert!(answered.unserved[0].contains("private-tool"));
    assert!(
        answered
            .planned
            .iter()
            .any(|line| line.starts_with("crates-io: #2")),
        "{:?}",
        answered.planned
    );
    let transition = &answered.volumes[0].manifest.transitions[0];
    assert_eq!(
        (transition.bases[0].unwrap().seq, transition.result.seq),
        (1, 2)
    );
    agm_site::testing::sign(&answered.volumes[0].path);
    import(&answered.volumes[0].path, &site);
    assert!(has(syn));

    // Nothing of the input is kept: not the scan, not the wish's count.
    drop(online);
    for path in files_below(&online_dir) {
        let bytes = fs::read(&path).unwrap();
        assert!(
            !bytes.windows(12).any(|window| window == b"private-tool"),
            "{} holds the scan",
            path.display()
        );
    }
    // And the next plan, without the wish, plans as configured.
    let online = Online::open(&online_dir).unwrap();
    assert!(online.asked.is_empty());
    assert_eq!(
        online.config.repositories["crates-io"]
            .cargo()
            .unwrap()
            .pins
            .len(),
        1
    );
}
