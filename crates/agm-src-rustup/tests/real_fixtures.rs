use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use agm_core::store::Hash;
use agm_src_rustup::{
    Channel, ManifestRelease, ManifestSelection, Toolchain, installer_plan, manifest_paths,
    parse_manifest, parse_manifests_txt, parse_release_stable, parse_sha256, parse_sha256_sidecar,
    plan_manifests, resolve_manifest_selection,
};

const HOST: &str = "x86_64-unknown-linux-gnu";
const MANIFEST_HASH: &str = "5b7037aed7436905b9c8ebc5af92554df9e045408a294a8f08f216ff7687d273";
const ANALYSIS_HASH: &str = "af0ca83f2915f0cd4a75dccb9d0de3194ec6d351797da489b77befa7e045c270";

/// The directory of this crate, used only to locate committed offline files.
fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// One file in the supplied real 1.100.1 fixture directory.
fn fixture(name: &str) -> PathBuf {
    crate_dir().join("tests/fixtures/real-1.100.1").join(name)
}

/// Read a fixture as bytes, with the path in any failure.
fn bytes(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|error| panic!("reading {}: {error}", path.display()))
}

/// Read a fixture as UTF-8 text, with the path in any failure.
fn text(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()))
}

/// Parse the supplied real stable manifest.
fn real_manifest() -> agm_src_rustup::Manifest {
    parse_manifest(&text(&fixture("channel-rust-1.100.1.toml"))).expect("real manifest parses")
}

#[test]
fn real_manifest_has_typed_counts_and_representative_nested_values() {
    let manifest = real_manifest();
    assert_eq!(manifest.manifest_version.as_str(), "2");
    assert_eq!(manifest.date.to_string(), "2026-11-27");
    assert_eq!(manifest.pkg.len(), 23);
    assert_eq!(manifest.target_entries().count(), 940);
    assert_eq!(manifest.unavailable_count(), 345);
    assert_eq!(manifest.release_version(), Ok("1.100.1"));
    assert!(manifest.pkg.keys().is_sorted());

    let rust_host = manifest
        .target("rust", HOST)
        .expect("the real Rust host target");
    assert!(rust_host.available);
    assert!(
        rust_host
            .components
            .iter()
            .any(|component| component.pkg == "rustc" && component.target == HOST)
    );
    assert!(
        rust_host
            .extensions
            .iter()
            .any(|component| component.pkg == "rust-src" && component.target == "*")
    );
    assert!(rust_host.extensions.iter().any(
        |component| component.pkg == "rust-std" && component.target == "wasm32-unknown-unknown"
    ));
    assert!(
        manifest
            .target("rust-src", "*")
            .expect("wildcard")
            .available
    );
    assert_eq!(
        manifest.renames["rust-analyzer"].to,
        "rust-analyzer-preview"
    );
    assert_eq!(
        manifest.renames["rustc-codegen-cranelift"].to,
        "rustc-codegen-cranelift-preview"
    );
    assert!(
        manifest
            .profiles
            .minimal
            .contains(&"rust-mingw".to_string())
    );
    assert!(
        manifest
            .target_entries()
            .all(|(_, _, target)| target.zst_url.is_none() && target.zst_hash.is_none())
    );
}

#[test]
fn old_real_manifest_accepts_unavailable_empty_gzip_pairs() {
    let path = crate_dir().join("../agm-sign/tests/fixtures/upstream/channel-rust-1.8.0.toml");
    let manifest = parse_manifest(&text(&path)).expect("the old real manifest parses");
    assert_eq!(manifest.pkg.len(), 6);
    assert_eq!(manifest.target_entries().count(), 89);
    assert_eq!(manifest.unavailable_count(), 30);
    assert_eq!(manifest.release_version(), Ok("1.8.0"));
    assert_eq!(manifest.profiles.minimal, [] as [String; 0]);
    assert_eq!(manifest.renames, std::collections::BTreeMap::new());
    let unavailable = manifest
        .target("cargo", "aarch64-unknown-linux-gnu")
        .expect("old unavailable target");
    assert!(!unavailable.available);
    assert_eq!(unavailable.url.as_deref(), Some(""));
    assert_eq!(unavailable.hash.as_deref(), Some(""));
    assert!(unavailable.xz_url.is_none());
}

#[test]
fn real_manifest_and_installer_sidecars_parse_and_verify_names() {
    let manifest_path = fixture("channel-rust-1.100.1.toml");
    let manifest_bytes = bytes(&manifest_path);
    let sidecar_bytes = bytes(&fixture("channel-rust-1.100.1.toml.sha256"));
    assert_eq!(sidecar_bytes.len(), 92);
    let sidecar = parse_sha256_sidecar(std::str::from_utf8(&sidecar_bytes).expect("UTF-8"))
        .expect("real manifest sidecar");
    assert_eq!(sidecar.sha256, MANIFEST_HASH);
    assert_eq!(
        sidecar.filename.as_deref(),
        Some("channel-rust-1.100.1.toml")
    );
    sidecar
        .verify_filename(Some("channel-rust-1.100.1.toml"))
        .expect("the expected manifest filename");
    assert_eq!(Hash::of(&manifest_bytes).to_hex(), sidecar.sha256);
    assert_eq!(
        parse_sha256(std::str::from_utf8(&sidecar_bytes).expect("UTF-8")),
        Ok(MANIFEST_HASH.to_string())
    );

    let installer_bytes = bytes(&fixture("rustup-init.sha256"));
    assert_eq!(installer_bytes.len(), 80);
    let installer = parse_sha256_sidecar(std::str::from_utf8(&installer_bytes).expect("UTF-8"))
        .expect("real rustup-init sidecar");
    assert_eq!(
        installer.sha256,
        "dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13"
    );
    assert_eq!(installer.filename.as_deref(), Some("rustup-init"));
    installer
        .verify_filename(Some("rustup-init"))
        .expect("the expected installer filename");
    assert_eq!(
        installer.verify_filename(Some("rustup-init.exe")),
        Err(agm_src_rustup::Error::InvalidSha256)
    );
}

#[test]
fn real_analysis_archive_bytes_match_the_typed_xz_url_and_hash() {
    let manifest = real_manifest();
    let target = manifest
        .target("rust-analysis", HOST)
        .expect("rust-analysis host target");
    assert!(target.available);
    assert_eq!(
        target.xz_url.as_deref(),
        Some(
            "https://static.rust-lang.org/dist/2026-11-27/rust-analysis-1.100.1-x86_64-unknown-linux-gnu.tar.xz"
        )
    );
    assert_eq!(target.xz_hash.as_deref(), Some(ANALYSIS_HASH));
    let archive = bytes(&fixture(
        "rust-analysis-1.100.1-x86_64-unknown-linux-gnu.tar.xz",
    ));
    assert_eq!(archive.len(), 16_308);
    assert_eq!(Hash::of(&archive).to_hex(), ANALYSIS_HASH);
}

#[test]
fn real_manifest_list_selects_exact_latest_entries_despite_odd_names_and_gaps() {
    let list_path = fixture("manifests.txt");
    assert_eq!(bytes(&list_path).len(), 337_516);
    let list = parse_manifests_txt(&text(&list_path)).expect("real manifests.txt");
    assert_eq!(list.len(), 5_350, "four duplicate lines are deduplicated");
    assert!(list.entries().any(|entry| entry.name() == "1.101-beta"));
    assert!(list.entries().any(|entry| entry.name() == "1.101.0-beta.7"));

    let stable = list
        .latest_n(Channel::Stable, 2)
        .expect("two stable releases");
    assert_eq!(
        stable
            .iter()
            .map(|entry| entry.date.to_string())
            .collect::<Vec<_>>(),
        ["2026-11-12", "2026-11-27"]
    );
    assert_eq!(
        list.latest_n(Channel::Beta, 1).expect("latest beta")[0]
            .date
            .to_string(),
        "2026-12-18"
    );
    assert_eq!(
        list.latest_n(Channel::Nightly, 1).expect("latest nightly")[0]
            .date
            .to_string(),
        "2026-12-19"
    );
    assert!(
        list.entries()
            .all(|entry| !(entry.name() == "nightly" && entry.date().to_string() == "2026-11-27"))
    );
}

#[test]
fn real_release_aliases_have_sidecars_but_no_manifest_list_or_artifacts() {
    let manifest = real_manifest();
    let dated = agm_src_rustup::DatedChannel {
        channel: Channel::Stable,
        date: manifest.date,
    };
    let release = ManifestRelease::from_manifest(Channel::Stable, dated.date, &manifest)
        .expect("real release metadata");
    assert_eq!(release.version, "1.100.1");
    let selection = resolve_manifest_selection(
        &Toolchain::latest_n(Channel::Stable, 1).expect("latest one"),
        vec![release],
    )
    .expect("resolved real latest-N");
    let paths = manifest_paths(&selection).expect("real alias paths");
    assert_eq!(paths.len(), 3);
    assert!(paths.contains("static.rust-lang.org/dist/2026-11-27/channel-rust-stable.toml"));
    assert!(paths.contains("static.rust-lang.org/dist/channel-rust-1.100.1.toml"));
    assert!(paths.contains("static.rust-lang.org/dist/channel-rust-stable.toml"));

    let hashes: BTreeMap<String, String> = paths
        .iter()
        .map(|path| (path.clone(), MANIFEST_HASH.to_string()))
        .collect();
    let plan = plan_manifests(&selection, &hashes).expect("real manifest plan");
    assert_eq!(plan.len(), 9);
    assert!(
        plan.files()
            .windows(2)
            .all(|pair| pair[0].path < pair[1].path)
    );
    let manifest_files: Vec<_> = plan
        .files()
        .iter()
        .filter(|file| file.sha256.is_some())
        .collect();
    assert_eq!(manifest_files.len(), 3);
    assert!(
        manifest_files
            .into_iter()
            .all(|file| file.sha256.as_deref() == Some(MANIFEST_HASH))
    );
    assert!(
        plan.files()
            .iter()
            .filter(|file| Path::new(&file.path)
                .extension()
                .is_some_and(|extension| extension == "asc"))
            .all(|file| file.sha256.is_none())
    );
    assert!(
        plan.files()
            .iter()
            .all(|file| !file.path.ends_with("manifests.txt")
                && !file.path.contains("installer-msi"))
    );

    let explicit = ManifestSelection::ExplicitVersion("1.100.1".to_string());
    assert_eq!(manifest_paths(&explicit).expect("explicit paths").len(), 1);
    assert!(
        ManifestRelease::from_manifest(
            Channel::Stable,
            "2026-11-26".parse().expect("date"),
            &manifest
        )
        .is_err()
    );
}

#[test]
fn real_release_stable_drives_linux_and_windows_installer_plans() {
    let release_path = fixture("release-stable.toml");
    assert_eq!(bytes(&release_path).len(), 40);
    let release = parse_release_stable(&text(&release_path)).expect("real release-stable.toml");
    assert_eq!(release.schema_version, "1");
    assert_eq!(release.version, "1.29.4");
    let hosts = vec![HOST.to_string(), "x86_64-pc-windows-msvc".to_string()];
    let plan = installer_plan(&hosts, &release).expect("real installer plan");
    assert_eq!(plan.len(), 10);
    assert!(plan.files().iter().any(|file| {
        file.path
            == "static.rust-lang.org/rustup/archive/1.29.4/x86_64-pc-windows-msvc/rustup-init.exe.sha256"
    }));
    assert!(plan.files().iter().any(|file| file.path == "sh.rustup.rs/"));
}
