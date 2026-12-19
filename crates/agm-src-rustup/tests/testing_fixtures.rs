#![cfg(feature = "testing")]

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;

use agm_core::store::Hash;
use agm_src_rustup::testing::{Fixture, client_fixture, pipeline_fixture};
use agm_src_rustup::{
    Channel, ComponentSelection, Format, ManifestRelease, Profile, Toolchain, installer_plan,
    manifest_paths, parse_manifest, parse_manifests_txt, parse_release_stable,
    parse_sha256_sidecar, plan_manifests, resolve_manifest_selection, select_components,
};

const HOST: &str = "x86_64-unknown-linux-gnu";
const WINDOWS: &str = "x86_64-pc-windows-msvc";
const TARGET: &str = "wasm32-unknown-unknown";
const DIST_HOST: &str = "static.rust-lang.org";
const OLD_VERSION: &str = "1.0.0";
const OLD_DATE: &str = "2026-01-02";
const NEW_VERSION: &str = "1.1.0";
const NEW_DATE: &str = "2026-02-03";
const RUSTUP_VERSION: &str = "1.29.4";

/// Look up one generated file by its exact served path.
fn file<'a>(fixture: &'a Fixture, path: &str) -> &'a [u8] {
    let (_, bytes) = fixture
        .files
        .iter()
        .find(|(candidate, _)| candidate == path)
        .unwrap_or_else(|| panic!("missing fixture file {path}"));
    bytes.as_slice()
}

/// Look up one generated UTF-8 file.
fn text<'a>(fixture: &'a Fixture, path: &str) -> &'a str {
    std::str::from_utf8(file(fixture, path)).expect("fixture text is UTF-8")
}

/// Read all tar entries, including explicit directories, into a sorted map.
fn tar_entries(reader: impl std::io::Read) -> BTreeMap<String, Vec<u8>> {
    let mut archive = tar::Archive::new(reader);
    archive
        .entries()
        .expect("tar entries")
        .map(|entry| {
            let mut entry = entry.expect("tar entry");
            let path = entry
                .path()
                .expect("tar path")
                .to_string_lossy()
                .replace('\\', "/");
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).expect("tar entry bytes");
            (path, bytes)
        })
        .collect()
}

#[test]
fn client_fixture_preserves_every_r81_file_byte_for_byte() {
    let generated = client_fixture();
    assert_eq!(generated, client_fixture(), "fixture is deterministic");
    let expected = [
        (
            "static.rust-lang.org/dist/2026-01-02/cargo-1.0.0-x86_64-unknown-linux-gnu.tar.gz",
            442,
            "4c86cd20513e31e3414ea0f42c74de81640bc6405fa8705ce5f60efcef12b78c",
        ),
        (
            "static.rust-lang.org/dist/2026-01-02/cargo-1.0.0-x86_64-unknown-linux-gnu.tar.xz",
            352,
            "23cdbf00fab962d8bcc3ee3999870110c76b9f5512692638ff7e0b01d5e05247",
        ),
        (
            "static.rust-lang.org/dist/2026-01-02/rust-std-1.0.0-wasm32-unknown-unknown.tar.gz",
            647,
            "b3518ef5bf659c4fcc61269f045433992cf9b7c4f21dbd48e62249e05747dbd1",
        ),
        (
            "static.rust-lang.org/dist/2026-01-02/rust-std-1.0.0-wasm32-unknown-unknown.tar.xz",
            432,
            "a0dfca3ac8e18c026c0dbfd49c3a36f484f36a555cf69e5447e6c13b9c58b0ab",
        ),
        (
            "static.rust-lang.org/dist/2026-01-02/rust-std-1.0.0-x86_64-unknown-linux-gnu.tar.gz",
            632,
            "5e728658da7e6966b4bfce42592e7b37bcbcfb966539db040930cc5b7bc12a6d",
        ),
        (
            "static.rust-lang.org/dist/2026-01-02/rust-std-1.0.0-x86_64-unknown-linux-gnu.tar.xz",
            432,
            "248aace34bf9c073bf0472247e67e9127c49f4724c1128c6c7ecbce65b71eb92",
        ),
        (
            "static.rust-lang.org/dist/2026-01-02/rustc-1.0.0-x86_64-unknown-linux-gnu.tar.gz",
            450,
            "5b84e503fff0142cd763437daea88ea9c6f021335f04b35274d42a830276c77d",
        ),
        (
            "static.rust-lang.org/dist/2026-01-02/rustc-1.0.0-x86_64-unknown-linux-gnu.tar.xz",
            360,
            "51dde483a1576b07c719035578ee07739e27dddb32865df12c2dfdb22671be82",
        ),
        (
            "static.rust-lang.org/dist/channel-rust-1.0.0.toml",
            2247,
            "26dffcf3bcc71b6c38f7044ac9cc8703deb09fa274f4449b2fdea159db730c24",
        ),
        (
            "static.rust-lang.org/dist/channel-rust-1.0.0.toml.sha256",
            90,
            "68170c4a1152f123e292a54f396ef773342f95b6a9b5d22e412216ddb76bf088",
        ),
    ];
    assert_eq!(generated.files.len(), expected.len());
    for ((path, bytes), (expected_path, expected_len, expected_hash)) in
        generated.files.iter().zip(expected)
    {
        assert_eq!(path, expected_path);
        assert_eq!(bytes.len(), expected_len, "{path}");
        assert_eq!(Hash::of(bytes).to_hex(), expected_hash, "{path}");
    }
    assert_eq!(generated.total_bytes, 6_084);
    assert_eq!(generated.studied_downloaded_bytes, 3_913);
    assert_eq!(
        generated.xz_sizes,
        BTreeMap::from([
            (
                "cargo-1.0.0-x86_64-unknown-linux-gnu.tar.xz".to_string(),
                352
            ),
            (
                "rust-std-1.0.0-wasm32-unknown-unknown.tar.xz".to_string(),
                432
            ),
            (
                "rust-std-1.0.0-x86_64-unknown-linux-gnu.tar.xz".to_string(),
                432
            ),
            (
                "rustc-1.0.0-x86_64-unknown-linux-gnu.tar.xz".to_string(),
                360
            ),
        ])
    );
}

#[test]
fn pipeline_fixture_is_deterministic_and_every_manifest_is_strictly_valid() {
    let generated = pipeline_fixture();
    assert_eq!(generated, pipeline_fixture(), "fixture is deterministic");
    let paths: Vec<&str> = generated
        .files
        .iter()
        .map(|(path, _)| path.as_str())
        .filter(|path| {
            path.rsplit('/').next().is_some_and(|name| {
                name.starts_with("channel-rust-")
                    && std::path::Path::new(name)
                        .extension()
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("toml"))
            })
        })
        .collect();
    assert_eq!(
        paths,
        [
            "static.rust-lang.org/dist/2026-01-02/channel-rust-stable.toml",
            "static.rust-lang.org/dist/2026-02-03/channel-rust-stable.toml",
            "static.rust-lang.org/dist/channel-rust-1.0.0.toml",
            "static.rust-lang.org/dist/channel-rust-1.1.0.toml",
            "static.rust-lang.org/dist/channel-rust-stable.toml",
        ]
    );
    for path in paths {
        let manifest = parse_manifest(text(&generated, path))
            .unwrap_or_else(|error| panic!("{path}: {error}"));
        let old = path.contains(OLD_DATE) || path.contains(OLD_VERSION);
        assert_eq!(
            manifest.date.to_string(),
            if old { OLD_DATE } else { NEW_DATE },
            "{path}"
        );
        assert_eq!(
            manifest.release_version(),
            Ok(if old { OLD_VERSION } else { NEW_VERSION }),
            "{path}"
        );
        assert_eq!(manifest.target_entries().count(), 5, "{path}");
    }
}

#[test]
fn pipeline_alias_sidecars_have_their_own_names_and_correct_hashes() {
    let generated = pipeline_fixture();
    let old_dated = format!("{DIST_HOST}/dist/{OLD_DATE}/channel-rust-stable.toml");
    let old_versioned = format!("{DIST_HOST}/dist/channel-rust-{OLD_VERSION}.toml");
    let new_dated = format!("{DIST_HOST}/dist/{NEW_DATE}/channel-rust-stable.toml");
    let new_versioned = format!("{DIST_HOST}/dist/channel-rust-{NEW_VERSION}.toml");
    let canonical = format!("{DIST_HOST}/dist/channel-rust-stable.toml");
    for path in [
        &old_dated,
        &old_versioned,
        &new_dated,
        &new_versioned,
        &canonical,
    ] {
        let manifest = file(&generated, path);
        let sidecar = parse_sha256_sidecar(text(&generated, &format!("{path}.sha256")))
            .expect("manifest sidecar");
        let filename = path.rsplit('/').next().expect("manifest filename");
        assert_eq!(sidecar.sha256, Hash::of(manifest).to_hex(), "{path}");
        assert_eq!(sidecar.filename.as_deref(), Some(filename), "{path}");
        sidecar.verify_filename(Some(filename)).expect("own name");
        let asc = text(&generated, &format!("{path}.asc"));
        assert!(asc.starts_with("-----BEGIN PGP SIGNATURE-----\n"));
        assert!(asc.contains("artificial unchecked fixture"));
    }
    assert_eq!(
        file(&generated, &old_dated),
        file(&generated, &old_versioned)
    );
    assert_eq!(
        file(&generated, &new_dated),
        file(&generated, &new_versioned)
    );
    assert_eq!(file(&generated, &new_dated), file(&generated, &canonical));
    assert_ne!(file(&generated, &old_dated), file(&generated, &new_dated));
    assert_ne!(file(&generated, &old_dated), file(&generated, &canonical));
}

#[test]
fn pipeline_old_and_new_components_are_valid_and_version_matched() {
    let generated = pipeline_fixture();
    for (version, date) in [(OLD_VERSION, OLD_DATE), (NEW_VERSION, NEW_DATE)] {
        let path = format!("{DIST_HOST}/dist/channel-rust-{version}.toml");
        let manifest = parse_manifest(text(&generated, &path)).expect("strict manifest");
        assert_eq!(manifest.date.to_string(), date);
        for (package, target_name, target) in manifest.target_entries() {
            let gz_url = target.url.as_deref().expect("gzip URL");
            let xz_url = target.xz_url.as_deref().expect("xz URL");
            let gz_path = gz_url.strip_prefix("https://").expect("HTTPS gzip URL");
            let xz_path = xz_url.strip_prefix("https://").expect("HTTPS xz URL");
            let gz = file(&generated, gz_path);
            let xz = file(&generated, xz_path);
            assert_eq!(
                Hash::of(gz).to_hex(),
                target.hash.as_deref().expect("gzip hash"),
                "{gz_path}"
            );
            assert_eq!(
                Hash::of(xz).to_hex(),
                target.xz_hash.as_deref().expect("xz hash"),
                "{xz_path}"
            );
            let gz_entries = tar_entries(flate2::read::GzDecoder::new(gz));
            let xz_entries = tar_entries(lzma_rust2::XzReader::new(xz, true));
            assert_eq!(gz_entries, xz_entries, "{package} {target_name}");

            let stem = format!("{package}-{version}-{target_name}");
            let component = format!("{package}-{target_name}");
            assert_eq!(
                gz_entries.get(&format!("{stem}/rust-installer-version")),
                Some(&b"3\n".to_vec()),
                "{stem}"
            );
            assert_eq!(
                gz_entries.get(&format!("{stem}/components")),
                Some(&format!("{component}\n").into_bytes()),
                "{stem}"
            );
            let manifest_in = gz_entries
                .get(&format!("{stem}/{component}/manifest.in"))
                .expect("component manifest.in");
            let payload = std::str::from_utf8(manifest_in)
                .expect("manifest.in UTF-8")
                .strip_prefix("file:")
                .and_then(|line| line.strip_suffix('\n'))
                .expect("manifest.in payload");
            let payload_bytes = gz_entries
                .get(&format!("{stem}/{component}/{payload}"))
                .expect("component payload");
            assert!(
                String::from_utf8_lossy(payload_bytes).contains(version),
                "{stem} payload is version-matched"
            );
        }
    }
}

#[test]
fn pipeline_latest_two_uses_both_releases_and_keeps_manifest_list_online_only() {
    let generated = pipeline_fixture();
    let list_path = format!("{DIST_HOST}/manifests.txt");
    let list = parse_manifests_txt(text(&generated, &list_path)).expect("manifests.txt");
    assert_eq!(list.len(), 2);
    let dated = list.latest_n(Channel::Stable, 2).expect("latest two");
    assert_eq!(
        dated
            .iter()
            .map(|entry| entry.date.to_string())
            .collect::<Vec<_>>(),
        [OLD_DATE, NEW_DATE]
    );

    let releases = [(OLD_VERSION, OLD_DATE), (NEW_VERSION, NEW_DATE)]
        .into_iter()
        .map(|(version, date)| {
            let path = format!("{DIST_HOST}/dist/channel-rust-{version}.toml");
            let manifest = parse_manifest(text(&generated, &path)).expect("release manifest");
            ManifestRelease::from_manifest(Channel::Stable, date.parse().expect("date"), &manifest)
                .expect("release metadata")
        })
        .collect();
    let selection = resolve_manifest_selection(
        &Toolchain::latest_n(Channel::Stable, 2).expect("latest-N"),
        releases,
    )
    .expect("resolved latest two");
    let paths = manifest_paths(&selection).expect("alias paths");
    assert_eq!(paths.len(), 5);
    let hashes: BTreeMap<String, String> = paths
        .iter()
        .map(|path| {
            let sidecar = parse_sha256_sidecar(text(&generated, &format!("{path}.sha256")))
                .expect("alias sidecar");
            (path.clone(), sidecar.sha256)
        })
        .collect();
    let plan = plan_manifests(&selection, &hashes).expect("latest-two manifest plan");
    assert_eq!(plan.len(), 15, "five aliases with two sidecars each");
    assert!(
        plan.files()
            .iter()
            .all(|planned| !planned.path.ends_with("manifests.txt"))
    );
    for planned in plan.files() {
        let bytes = file(&generated, &planned.path);
        if let Some(expected) = &planned.sha256 {
            assert_eq!(&Hash::of(bytes).to_hex(), expected, "{}", planned.path);
        }
    }

    let components = ComponentSelection::new(
        vec![HOST.to_string()],
        vec![TARGET.to_string()],
        Profile::Minimal,
        Vec::new(),
        BTreeSet::from([Format::Xz]),
    )
    .expect("component selection");
    let newest = parse_manifest(text(
        &generated,
        &format!("{DIST_HOST}/dist/channel-rust-{NEW_VERSION}.toml"),
    ))
    .expect("newest manifest");
    let component_plan = select_components(&newest, &components).expect("component plan");
    assert_eq!(component_plan.len(), 4);
    assert!(component_plan.files().iter().all(|planned| {
        generated.files.iter().any(|(path, bytes)| {
            path == &planned.path
                && planned.sha256.as_deref() == Some(Hash::of(bytes).to_hex().as_str())
        })
    }));
}

#[test]
fn pipeline_installer_standins_have_exact_linux_windows_paths_and_sidecars() {
    let generated = pipeline_fixture();
    let release_path = format!("{DIST_HOST}/rustup/release-stable.toml");
    let release = parse_release_stable(text(&generated, &release_path)).expect("release-stable");
    assert_eq!(release.schema_version, "1");
    assert_eq!(release.version, RUSTUP_VERSION);
    let hosts = vec![HOST.to_string(), WINDOWS.to_string()];
    let plan = installer_plan(&hosts, &release).expect("installer plan");
    assert_eq!(plan.len(), 10);
    for host in [HOST, WINDOWS] {
        let expected_name = if host == WINDOWS {
            "rustup-init.exe"
        } else {
            "rustup-init"
        };
        let current = format!("{DIST_HOST}/rustup/dist/{host}/{expected_name}");
        let archive = format!("{DIST_HOST}/rustup/archive/{RUSTUP_VERSION}/{host}/{expected_name}");
        for binary_path in [current, archive] {
            let sidecar_path = format!("{binary_path}.sha256");
            let binary = file(&generated, &binary_path);
            assert!(binary.starts_with(b"artificial installer stand-in:"));
            let sidecar =
                parse_sha256_sidecar(text(&generated, &sidecar_path)).expect("installer sidecar");
            assert_eq!(sidecar.sha256, Hash::of(binary).to_hex(), "{binary_path}");
            if std::path::Path::new(expected_name)
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
            {
                assert_eq!(sidecar.filename, None, "Windows uses a bare hash");
                assert_eq!(text(&generated, &sidecar_path).len(), 65);
                sidecar.verify_filename(None).expect("bare Windows hash");
            } else {
                sidecar
                    .verify_filename(Some(expected_name))
                    .expect("installer filename");
            }
        }
    }
    assert!(plan.files().iter().all(|planned| {
        generated
            .files
            .iter()
            .any(|(path, _)| path == &planned.path)
    }));
    let script = text(&generated, "sh.rustup.rs/");
    assert!(script.starts_with("#!/bin/sh\n"));
    assert!(script.contains("do not execute"));
}

#[test]
fn pipeline_fixture_is_sorted_bounded_and_counts_match_its_files() {
    let generated = pipeline_fixture();
    assert!(
        generated.files.windows(2).all(|pair| pair[0].0 < pair[1].0),
        "paths are sorted and unique"
    );
    assert_eq!(generated.total_bytes, 24_689);
    assert_eq!(generated.studied_downloaded_bytes, 4_752);
    assert_eq!(
        generated.total_bytes,
        generated
            .files
            .iter()
            .map(|(_, bytes)| bytes.len())
            .sum::<usize>()
    );
    assert!(
        generated.total_bytes < 128 * 1024,
        "{} bytes",
        generated.total_bytes
    );
    assert!(generated.total_bytes < 16 * 1024 * 1024);
    assert!(generated.studied_downloaded_bytes <= generated.total_bytes);
    assert_eq!(generated.xz_sizes.len(), 10, "five components per release");
    for (name, expected) in &generated.xz_sizes {
        let (_, bytes) = generated
            .files
            .iter()
            .find(|(path, _)| path.ends_with(&format!("/{name}")))
            .unwrap_or_else(|| panic!("missing xz archive {name}"));
        assert_eq!(&bytes.len(), expected, "{name}");
    }
}
