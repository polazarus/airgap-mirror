//! How releases land on a site: a watched landing directory, an export
//! sized for a medium, the bootstrap of a fresh site, and a bundle that
//! lands shuffled and duplicated.

use super::*;

/// `agm import`'s default pending retention, which `--watch` passes too.
const RETENTION: jiff::SignedDuration = jiff::SignedDuration::from_hours(90 * 24);

/// Copy the files of `from` that `pick` selects into `to`, keeping their
/// paths, as a one-way link delivers them.
pub(super) fn deliver(from: &Path, to: &Path, pick: impl Fn(&str) -> bool) {
    for file in files_below(from) {
        let relative = file.strip_prefix(from).unwrap();
        if pick(&relative.to_string_lossy()) {
            let target = to.join(relative);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::copy(&file, target).unwrap();
        }
    }
}

#[test]
fn a_watched_landing_directory_settles_and_takes_late_files() {
    use agm_site::watch::{Event, pass};

    let dir = agm_testutil::TestDir::new("e2e-watch");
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
    let site = site(&dir, "site");
    let landing = dir.join("landing");
    fs::create_dir_all(&landing).unwrap();
    let settle = jiff::SignedDuration::from_hours(24);
    let t0: jiff::Timestamp = "2026-12-07T12:00:00Z".parse().unwrap();
    let at = |minutes: i64| t0 + jiff::SignedDuration::from_mins(minutes);
    let watch = |minutes: i64| {
        pass(
            &landing,
            &site,
            settle,
            RETENTION,
            agm_site::DEFAULT_MAX_MANIFEST,
            at(minutes),
        )
        .unwrap()
    };
    let only = |events: Vec<(String, Event)>| {
        assert_eq!(events.len(), 1, "{events:?}");
        events.into_iter().next().unwrap().1
    };

    let upstream = Upstream::start(&dir, 1, &[("a.txt", b"one".to_vec()), ("big.bin", big(0))]);
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(&online, "2026-12-07T00:00:00Z").unwrap();
    let week1 = release(&online, &dir, 1, "2026-12-07T00:00:00Z");
    let name = week1.file_name().unwrap();
    let landed = landing.join(name);

    // The manifest arrives first, then the structural archive: not yet.
    deliver(&week1, &landed, |path| {
        path.starts_with("volume.json") || path == "README.txt"
    });
    assert_eq!(only(watch(0).events), Event::Settling);
    deliver(&week1, &landed, |path| path.starts_with("meta"));
    assert_eq!(only(watch(1).events), Event::Settling);
    assert_eq!(seq(&site), 0);
    // The payload arrives; one more quiet pass and the volume settles.
    deliver(&week1, &landed, |path| path.starts_with("payload"));
    assert_eq!(only(watch(2).events), Event::Settling);
    let imported = watch(3);
    // The pass ends its import run as `agm import` does: staging pruned,
    // the main store collected (protocol §6.3 step 8, R63).
    let ended = imported.ended.as_ref().expect("the pass ends its run");
    assert!(ended.collected.is_some(), "a transition applied");
    let event = only(imported.events);
    assert!(matches!(event, Event::Imported(_)), "{event:?}");
    assert_eq!((seq(&site), missing(&site)), (1, 0));
    // A second pass of the carousel delivers the same files: nothing to do,
    // and no run to end.
    deliver(&week1, &landed, |_| true);
    let again = watch(4);
    assert_eq!((again.events, again.ended.is_none()), (Vec::new(), true));

    // Release 2 loses its payload on the way: it settles by the timeout,
    // with holes, and the next pass of the carousel fills them.
    let upstream = Upstream::start(&dir, 2, &[("a.txt", b"two".to_vec()), ("big.bin", big(0))]);
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(&online, "2026-12-14T00:00:00Z").unwrap();
    let week2 = release(&online, &dir, 2, "2026-12-14T00:00:00Z");
    let landed2 = landing.join(week2.file_name().unwrap());
    deliver(&week2, &landed2, |path| !path.starts_with("payload"));
    assert_eq!(only(watch(10).events), Event::Settling);
    assert_eq!(only(watch(20).events), Event::Settling);
    let event = only(watch(10 + 24 * 60).events);
    assert!(matches!(event, Event::Imported(_)), "{event:?}");
    assert_eq!((seq(&site), missing(&site)), (2, 1));
    deliver(&week2, &landed2, |path| path.starts_with("payload"));
    assert_eq!(only(watch(11 + 24 * 60).events), Event::Settling);
    let event = only(watch(12 + 24 * 60).events);
    assert!(matches!(event, Event::Repaired(_)), "{event:?}");
    assert_eq!((seq(&site), missing(&site)), (2, 0));
    assert_eq!(get(&site, "a.txt").unwrap(), b"two");
}

#[test]
fn an_export_for_a_medium_is_sized_and_checked_for_it() {
    use agm_export::media::Media;

    let dir = agm_testutil::TestDir::new("e2e-media");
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
    let kind = ExportKind::Channel("weekly".to_string());

    // A capacity too small for the release's biggest file is refused
    // before anything is written.
    let tiny = Media::Iso { capacity: 1000 };
    let error = agm_online::release::export_to(
        &online,
        &kind,
        &dir.join("tiny"),
        "2026-12-07T00:00:00Z",
        0,
        Some(tiny),
    )
    .unwrap_err();
    assert!(matches!(error, agm_online::Error::Export(_)), "{error:?}");
    assert!(error.to_string().contains("planning"), "{error}");

    // A CD holds it; exFAT is sized by the free space at the destination.
    let cd = Media::parse("iso:cd", |size| {
        agm_online::config::parse_size(size).map_err(|error| error.to_string())
    })
    .unwrap();
    let on_cd = agm_online::release::export_to(
        &online,
        &kind,
        &dir.join("cd"),
        "2026-12-07T00:00:00Z",
        0,
        Some(cd),
    )
    .unwrap();
    assert_eq!(on_cd.len(), 1);
    agm_site::testing::sign(&on_cd[0].path);
    let site = site(&dir, "site");
    import(&on_cd[0].path, &site);
    assert_eq!((seq(&site), missing(&site)), (1, 0));

    // The release is recorded now; a seed always has something to carry.
    let on_exfat = agm_online::release::export_to(
        &online,
        &ExportKind::Seed,
        &dir.join("exfat"),
        "2026-12-07T00:00:00Z",
        0,
        Some(Media::Exfat),
    )
    .unwrap();
    assert_eq!(on_exfat.len(), 1);

    iso_round_trip(&dir, &on_cd[0].path);
}

/// `agm iso` of the volume in `volume_dir`, with a bootstrap directory
/// beside it, extracted again and imported into a new site below `dir`.
pub(super) fn iso_round_trip(dir: &Path, volume_dir: &Path) {
    // Through xorriso when it is installed, with the bootstrap
    // directory of a new site beside the volume.
    let error = agm_site::media::iso(volume_dir, None, None, "agm-test-no-such-xorriso")
        .unwrap_err()
        .to_string();
    assert!(error.contains("is not installed"), "{error}");
    let error = agm_site::media::iso(volume_dir, None, Some(dir), "xorriso")
        .unwrap_err()
        .to_string();
    assert!(error.contains("is not a bootstrap directory"), "{error}");
    let platform = agm_site::bootstrap::platform();
    let binary = agm_site::bootstrap::binary_name(&platform);
    let agm = dir.join("agm-binary");
    fs::write(&agm, b"#!/bin/sh\necho agm\n").unwrap();
    let written =
        agm_site::bootstrap::write(dir, agm_site::testing::key(), &[(platform, agm)]).unwrap();
    let boot = dir.join(agm_site::bootstrap::BOOTSTRAP_DIR);
    let installed = std::process::Command::new("xorriso")
        .arg("-version")
        .output()
        .is_ok();
    if installed {
        let image = agm_site::media::iso(volume_dir, None, Some(&boot), "xorriso").unwrap();
        let image_bytes = fs::metadata(&image).unwrap().len();
        assert!(
            image_bytes > 0 && image_bytes < 737_280_000,
            "{image_bytes}"
        );
        // The round trip: extract the image and import what it held.
        let extracted = dir.join("extracted");
        let status = std::process::Command::new("xorriso")
            .args(["-osirrox", "on", "-indev"])
            .arg(&image)
            .args(["-extract", "/"])
            .arg(&extracted)
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        check_bootstrap_dir(
            &extracted.join(agm_site::bootstrap::BOOTSTRAP_DIR),
            &written,
            &binary,
        );
        let volume = extracted.join(volume_dir.file_name().unwrap());
        let from_iso = crate::site(dir, "from-iso");
        import(&volume, &from_iso);
        assert_eq!((seq(&from_iso), missing(&from_iso)), (1, 0));
    } else {
        interop_skipped("xorriso is not installed: the ISO image is not made");
    }
}

/// Check a bootstrap directory: its sums, modes, README and signature,
/// and with `sqv` when one that knows ML-DSA is at hand.
pub(super) fn check_bootstrap_dir(
    boot: &Path,
    written: &agm_site::bootstrap::Written,
    binary: &str,
) {
    let sums = fs::read_to_string(boot.join("SHA256SUMS")).unwrap();
    assert_eq!(sums.lines().count(), written.sums.len(), "{sums}");
    assert!(sums.contains(&format!("  {binary}\n")), "{sums}");
    for (name, hash) in &written.sums {
        let (actual, _) = Hash::of_reader(fs::File::open(boot.join(name)).unwrap()).unwrap();
        assert_eq!(actual, *hash, "{name}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(boot.join(binary))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
    }
    let readme = fs::read_to_string(boot.join("README.txt")).unwrap();
    assert!(readme.contains(&written.fingerprint), "{readme}");
    // The signed sums verify as an OpenPGP detached signature.
    let sigs = fs::read(boot.join("SHA256SUMS.sig")).unwrap();
    let certificate = fs::read_to_string(boot.join("signer.pgp")).unwrap();
    agm_sign::verify_detached(&sigs, sums.as_bytes(), &certificate, &[]).unwrap();
    let sqv = std::env::var("AGM_SQV").unwrap_or_else(|_| "sqv".to_string());
    if let Ok(output) = std::process::Command::new(&sqv)
        .current_dir(boot)
        .args(["--keyring", "signer.pgp", "SHA256SUMS.sig", "SHA256SUMS"])
        .output()
    {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("No binding signature") {
            interop_skipped(&format!(
                "{sqv} cannot check ML-DSA: the sqv cross-check is skipped"
            ));
        } else {
            assert!(output.status.success(), "{stderr}");
        }
    } else {
        interop_skipped(&format!(
            "{sqv} is not installed: the sqv cross-check is skipped"
        ));
    }
}

#[test]
fn a_fresh_site_bootstraps_from_the_first_medium_and_updates_agm() {
    use agm_site::bootstrap::{self, Updated};

    let dir = agm_testutil::TestDir::new("e2e-bootstrap");
    let key = agm_site::testing::key();
    let platform = bootstrap::platform();
    let binary = bootstrap::binary_name(&platform);
    let old_agm = dir.join("agm-old");
    fs::create_dir_all(&dir).unwrap();
    fs::write(&old_agm, b"#!/bin/sh\necho agm 1\n").unwrap();

    // Online: the first medium's bootstrap directory, for two platforms.
    let medium = dir.join("medium");
    let written = bootstrap::write(
        &medium,
        key,
        &[
            (platform.clone(), old_agm.clone()),
            ("aarch64-linux".to_string(), old_agm.clone()),
        ],
    )
    .unwrap();
    let boot = medium.join(bootstrap::BOOTSTRAP_DIR);
    check_bootstrap_dir(&boot, &written, &binary);

    // Offline: a fresh site trusts the signer from the medium.
    let site = dir.join("site");
    agm_site::site::init(&site, "site").unwrap();
    agm_site::trust::add(
        &site,
        &boot.join("signer.pgp"),
        "release",
        "2026-12-01T00:00:00Z",
        &[],
    )
    .unwrap();
    assert_eq!(
        agm_site::trust::read_trust(&site)
            .unwrap()
            .fingerprints()
            .len(),
        1
    );
    ImportStore::open(&site)
        .unwrap()
        .set_structural_missing("agm", &[])
        .unwrap();

    // A new agm travels as the http repository `agm`.
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!(
            "[repository.agm]\nkind = \"http\"\nurls = [\"https://{HOST}/{binary}\"]\n\n\
             [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n"
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let new_agm = b"#!/bin/sh\necho agm 2\n".to_vec();
    let upstream = Upstream::start(&dir, 1, &[(binary.as_str(), new_agm.clone())]);
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(&online, "2026-12-07T00:00:00Z").unwrap();
    let week1 = release(&online, &dir, 1, "2026-12-07T00:00:00Z");
    import(&week1, &site);

    let installed = dir.join("installed-agm");
    fs::copy(&old_agm, &installed).unwrap();
    let updated = bootstrap::self_update(&site, "agm", None, &platform, &installed).unwrap();
    assert!(
        matches!(&updated, Updated::Replaced { path, .. } if path == &format!("{HOST}/{binary}")),
        "{updated:?}"
    );
    assert_eq!(fs::read(&installed).unwrap(), new_agm);
    assert!(matches!(
        bootstrap::self_update(&site, "agm", None, &platform, &installed).unwrap(),
        Updated::Current(_)
    ));
    let error = bootstrap::self_update(&site, "agm", None, "riscv64-plan9", &installed)
        .unwrap_err()
        .to_string();
    assert!(error.contains("no file named agm-riscv64-plan9"), "{error}");
    let error = bootstrap::self_update(&site, "nothing", None, &platform, &installed)
        .unwrap_err()
        .to_string();
    assert!(error.contains("no live snapshot"), "{error}");
}

#[test]
fn a_bundle_landing_shuffled_and_duplicated_settles_whole() {
    use agm_site::watch::{Event, pass};

    let dir = agm_testutil::TestDir::new("e2e-shuffled");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!(
            "[repository.misc]\nkind = \"http\"\nurls = [\"https://{HOST}/a.bin\", \"https://{HOST}/b.bin\"]\n\n\
             [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n"
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let upstream = Upstream::start(&dir, 1, &[("a.bin", big(1)), ("b.bin", big(2))]);
    sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    drop(upstream);
    plan(&online, "2026-12-07T00:00:00Z").unwrap();
    // Two files of 200 kB under a 250 kB limit: the release travels as
    // carry transitions over several volumes (protocol §5.3).
    let built = export(
        &online,
        &ExportKind::Channel("weekly".to_string()),
        &dir.join("media"),
        "2026-12-07T00:00:00Z",
        250_000,
    )
    .unwrap();
    assert!(built.len() >= 2, "{} volumes", built.len());
    for volume in &built {
        agm_site::testing::sign(&volume.path);
    }
    let site = site(&dir, "site");
    let landing = dir.join("landing");
    fs::create_dir_all(&landing).unwrap();
    let settle = jiff::SignedDuration::from_hours(24);
    let t0: jiff::Timestamp = "2026-12-07T12:00:00Z".parse().unwrap();
    let mut minute = 0;
    let mut next_pass = |landing: &Path| {
        minute += 1;
        pass(
            landing,
            &site,
            settle,
            RETENTION,
            agm_site::DEFAULT_MAX_MANIFEST,
            t0 + jiff::SignedDuration::from_mins(minute),
        )
        .unwrap()
        .events
    };

    // The payload of every volume first, last volume first; then the
    // structural archives; then the manifests; each file twice, in the
    // same pass of the link.
    let into = |volume: &agm_export::BuiltVolume| landing.join(volume.path.file_name().unwrap());
    let stages: [&dyn Fn(&str) -> bool; 3] = [
        &|path: &str| path.starts_with("payload") || path.starts_with("files"),
        &|path: &str| path.starts_with("meta"),
        &|path: &str| path.starts_with("volume.json") || path == "README.txt",
    ];
    for stage in stages {
        for volume in built.iter().rev() {
            deliver(&volume.path, &into(volume), stage);
            deliver(&volume.path, &into(volume), stage);
        }
        assert!(
            next_pass(&landing)
                .iter()
                .all(|(_, event)| *event == Event::Settling),
            "nothing is imported before a manifest arrives and settles"
        );
    }
    // Two quiet passes: every volume settles and imports, in whatever
    // order the directory lists them.
    let mut events = next_pass(&landing);
    events.extend(next_pass(&landing));
    let imported = events
        .iter()
        .filter(|(_, event)| matches!(event, Event::Imported(_)))
        .count();
    assert_eq!(imported, built.len(), "{events:?}");
    assert!(
        !events
            .iter()
            .any(|(_, event)| matches!(event, Event::Refused(_))),
        "{events:?}"
    );
    assert_eq!((seq(&site), missing(&site)), (1, 0));
    assert_eq!(get(&site, "a.bin").unwrap(), big(1));
    assert_eq!(get(&site, "b.bin").unwrap(), big(2));
    // A third copy of everything changes nothing.
    for volume in &built {
        deliver(&volume.path, &into(volume), |_| true);
    }
    assert_eq!(next_pass(&landing), Vec::new());
}

/// The static release binary: `$AGM_STATIC_BIN`, or the musl release
/// target; fails under `$AGM_REQUIRE_STATIC` when it is absent.
fn static_binary() -> Option<PathBuf> {
    let named = std::env::var_os("AGM_STATIC_BIN");
    let path = named.clone().map_or_else(
        || {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("target/x86_64-unknown-linux-musl/release/agm")
        },
        PathBuf::from,
    );
    if path.is_file() {
        return Some(path);
    }
    assert!(
        named.is_none() && std::env::var_os("AGM_REQUIRE_STATIC").is_none(),
        "no static binary at {} (build it with \
         cargo build --release --locked --bin agm --target x86_64-unknown-linux-musl)",
        path.display()
    );
    eprintln!(
        "skipped: no static binary at {} (build it for the musl target)",
        path.display()
    );
    None
}

/// Check that `bytes` is an ELF64 `x86_64` executable with no interpreter,
/// no `PT_DYNAMIC` program header and no `SHT_DYNAMIC` section.
fn assert_static_elf(bytes: &[u8], path: &Path) {
    assert!(
        bytes.starts_with(b"\x7fELF"),
        "{}: not an ELF file",
        path.display()
    );
    assert_eq!(bytes.get(4), Some(&2), "{}: not ELF64", path.display());
    assert_eq!(
        bytes.get(5),
        Some(&1),
        "{}: not little-endian",
        path.display()
    );
    let read_u16 = |offset: usize| -> u16 {
        let slice = bytes.get(offset..offset + 2).expect("ELF header");
        u16::from_le_bytes([slice[0], slice[1]])
    };
    let read_u32 = |offset: usize| -> u32 {
        let slice = bytes.get(offset..offset + 4).expect("ELF header");
        u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])
    };
    let read_u64 = |offset: usize| -> u64 {
        let slice = bytes.get(offset..offset + 8).expect("ELF header");
        let mut array = [0_u8; 8];
        array.copy_from_slice(slice);
        u64::from_le_bytes(array)
    };
    assert_eq!(read_u16(18), 62, "{}: not x86_64", path.display());
    let ph_offset = usize::try_from(read_u64(32)).unwrap();
    let ph_entry_size = usize::from(read_u16(54));
    let ph_count = usize::from(read_u16(56));
    for index in 0..ph_count {
        let at = ph_offset + index * ph_entry_size;
        let kind = read_u32(at);
        // PT_DYNAMIC = 2, PT_INTERP = 3.
        assert!(
            kind != 2 && kind != 3,
            "{}: has program header type {kind} (dynamic or interpreter)",
            path.display()
        );
    }
    let sh_offset = usize::try_from(read_u64(40)).unwrap();
    let sh_entry_size = usize::from(read_u16(58));
    let sh_count = usize::from(read_u16(60));
    for index in 0..sh_count {
        let at = sh_offset + index * sh_entry_size;
        // SHT_DYNAMIC = 6.
        assert_ne!(
            read_u32(at + 4),
            6,
            "{}: has a dynamic section",
            path.display()
        );
    }
}

#[test]
fn a_release_build_is_static_and_bootstrap_ships_it() {
    let Some(binary) = static_binary() else {
        return;
    };
    let bytes = fs::read(&binary).unwrap();
    assert_static_elf(&bytes, &binary);

    let version = std::process::Command::new(&binary)
        .arg("--version")
        .output()
        .unwrap();
    assert!(
        version.status.success(),
        "{}",
        String::from_utf8_lossy(&version.stderr)
    );
    assert!(String::from_utf8_lossy(&version.stdout).starts_with("agm "));

    // `agm bootstrap` with no --binary ships the running binary.
    let dir = agm_testutil::TestDir::new("e2e-static-bootstrap");
    let key = agm_site::testing::key();
    let key_file = dir.join("signer.key");
    fs::write(&key_file, key.to_armored().unwrap()).unwrap();
    let medium = dir.join("medium");
    let output = std::process::Command::new(&binary)
        .args(["bootstrap", "--to"])
        .arg(&medium)
        .arg("--key")
        .arg(&key_file)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let boot = medium.join(agm_site::bootstrap::BOOTSTRAP_DIR);
    let platform = agm_site::bootstrap::platform();
    let name = agm_site::bootstrap::binary_name(&platform);
    let shipped = boot.join(&name);
    let shipped_bytes = fs::read(&shipped).unwrap();
    assert_eq!(shipped_bytes, bytes, "bootstrap shipped another binary");
    assert_static_elf(&shipped_bytes, &shipped);
    let written = agm_site::bootstrap::Written {
        dir: boot.clone(),
        sums: vec![
            (name.clone(), Hash::of(&bytes)),
            (
                "signer.pgp".to_string(),
                Hash::of(key.certificate_armored().unwrap().as_bytes()),
            ),
        ],
        fingerprint: key.fingerprint(),
    };
    check_bootstrap_dir(&boot, &written, &name);
    let shipped_version = std::process::Command::new(&shipped)
        .arg("--version")
        .output()
        .unwrap();
    assert!(shipped_version.status.success());
}
