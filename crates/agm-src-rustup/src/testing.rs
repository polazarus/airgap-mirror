//! Deterministic artificial rustup fixtures for tests.
//!
//! [`client_fixture`] preserves the R81 real-client fixture. [`pipeline_fixture`]
//! is a separate, strict-parser-compatible upstream data set for online planning
//! and synchronization tests. Its installer and script bytes are stand-ins for
//! hash, path, and sync tests only; they are not installer execution evidence.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;

use agm_core::store::Hash;

use crate::plan::InstallerFilePair;
use crate::{
    DIST_HOST, archived_installer, current_installer, installer_script_file, release_stable_file,
};

const HOST: &str = "x86_64-unknown-linux-gnu";
const WINDOWS: &str = "x86_64-pc-windows-msvc";
const TARGET: &str = "wasm32-unknown-unknown";
const VERSION: &str = "1.0.0";
const DATE: &str = "2026-01-02";
const OLD_VERSION: &str = "1.0.0";
const OLD_DATE: &str = "2026-01-02";
const NEW_VERSION: &str = "1.1.0";
const NEW_DATE: &str = "2026-02-03";
const RUSTUP_VERSION: &str = "1.29.4";
const ARTIFICIAL_ASC: &[u8] =
    b"-----BEGIN PGP SIGNATURE-----\n\nartificial unchecked fixture\n-----END PGP SIGNATURE-----\n";

/// A generated fixture and its deterministic byte counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fixture {
    /// Served paths, including their host, and bytes, sorted by path.
    pub files: Vec<(String, Vec<u8>)>,
    /// The sum of every generated file's length.
    pub total_bytes: usize,
    /// Bytes in the fixture's documented download study.
    ///
    /// For [`client_fixture`], this is the exact R81 rustup 1.29.4 study. For
    /// [`pipeline_fixture`], it is the newest canonical manifest, its sidecar,
    /// and the newest xz component archives; it is not a real-client measurement.
    pub studied_downloaded_bytes: usize,
    /// Xz archive lengths by archive file name.
    pub xz_sizes: BTreeMap<String, usize>,
}

/// One deterministic ustar archive, before compression. Rustup 1.29.4's
/// native installer reads `rust-installer-version` = 3, the root `components`
/// list, and each component's `manifest.in`; explicit directory entries are
/// required by its unpacker. The payload paths of host and cross `rust-std`
/// differ, so adding the target cannot conflict with the host component.
fn component_tar(
    package: &str,
    target: &str,
    payload: &str,
    body: &[u8],
    version: &str,
) -> Vec<u8> {
    let stem = format!("{package}-{version}-{target}");
    let component = format!("{package}-{target}");
    let prefix = format!("{stem}/{component}");
    let executable = payload.starts_with("bin/");
    let files = BTreeMap::from([
        (
            format!("{stem}/rust-installer-version"),
            (b"3\n".to_vec(), 0o644),
        ),
        (
            format!("{stem}/components"),
            (format!("{component}\n").into_bytes(), 0o644),
        ),
        (
            format!("{prefix}/manifest.in"),
            (format!("file:{payload}\n").into_bytes(), 0o644),
        ),
        (
            format!("{prefix}/{payload}"),
            (body.to_vec(), if executable { 0o755 } else { 0o644 }),
        ),
    ]);
    let mut directories = BTreeSet::new();
    for path in files.keys() {
        let mut parent = Path::new(path).parent();
        while let Some(dir) = parent {
            if dir.as_os_str().is_empty() {
                break;
            }
            directories.insert(dir.to_string_lossy().replace('\\', "/"));
            parent = dir.parent();
        }
    }
    let mut bytes = Vec::new();
    {
        let mut archive = tar::Builder::new(&mut bytes);
        for path in directories {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o755);
            header.set_mtime(0);
            header.set_uid(0);
            header.set_gid(0);
            archive
                .append_data(&mut header, format!("{path}/"), std::io::empty())
                .unwrap();
        }
        for (path, (body, mode)) in files {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(body.len() as u64);
            header.set_mode(mode);
            header.set_mtime(0);
            header.set_uid(0);
            header.set_gid(0);
            archive
                .append_data(&mut header, path, body.as_slice())
                .unwrap();
        }
        archive.finish().unwrap();
    }
    bytes
}

/// Compress the same tar bytes in the two forms the v2 manifest names.
fn component_archives(
    package: &str,
    target: &str,
    payload: &str,
    body: &[u8],
    version: &str,
) -> (Vec<u8>, Vec<u8>) {
    let tar = component_tar(package, target, payload, body, version);
    let mut xz =
        lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(0)).unwrap();
    xz.write_all(&tar).unwrap();
    let xz = xz.finish().unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar).unwrap();
    let gz = gz.finish().unwrap();
    (xz, gz)
}

/// Construct the byte-for-byte R81 artificial v2 manifest and four installable
/// xz components (rustc, cargo, host rust-std and cross rust-std), plus their
/// gzip forms. No real toolchain or rustup-init bytes are used.
///
/// Unlike [`pipeline_fixture`], this retains R81's incomplete `pkg.rust` archive
/// fields because real rustup 1.29.4 accepts them. New strict-parser tests should
/// use [`pipeline_fixture`] instead.
#[must_use]
pub fn client_fixture() -> Fixture {
    let specifications = [
        (
            "cargo",
            HOST,
            "bin/cargo",
            b"#!/bin/sh\nprintf '%s\\n' 'cargo 1.0.0 (tiny 2026-01-01)'\n".as_slice(),
        ),
        (
            "rustc",
            HOST,
            "bin/rustc",
            b"#!/bin/sh\nprintf '%s\\n' 'rustc 1.0.0 (tiny 2026-01-01)'\n".as_slice(),
        ),
        (
            "rust-std",
            HOST,
            "lib/rustlib/x86_64-unknown-linux-gnu/lib/libstd.rlib",
            b"tiny host standard library\n".as_slice(),
        ),
        (
            "rust-std",
            TARGET,
            "lib/rustlib/wasm32-unknown-unknown/lib/libstd.rlib",
            b"tiny wasm32 standard library\n".as_slice(),
        ),
    ];
    let mut files = Vec::new();
    let mut hashes = BTreeMap::new();
    let mut xz_sizes = BTreeMap::new();
    for (package, target, payload, body) in specifications {
        let (xz, gz) = component_archives(package, target, payload, body, VERSION);
        let stem = format!("{package}-{VERSION}-{target}");
        let xz_name = format!("{stem}.tar.xz");
        let gz_name = format!("{stem}.tar.gz");
        hashes.insert(
            (package, target),
            (Hash::of(&gz).to_hex(), Hash::of(&xz).to_hex()),
        );
        xz_sizes.insert(xz_name.clone(), xz.len());
        files.push((format!("{DIST_HOST}/dist/{DATE}/{xz_name}"), xz));
        files.push((format!("{DIST_HOST}/dist/{DATE}/{gz_name}"), gz));
    }

    let mut manifest = format!(
        "manifest-version = \"2\"\ndate = \"{DATE}\"\n\n[pkg.rust]\n\
         version = \"1.0.0 (tiny 2026-01-01)\"\n\n[pkg.rust.target.{HOST}]\n\
         available = true\ncomponents = [\n\
         \x20 {{ pkg = \"cargo\", target = \"{HOST}\" }},\n\
         \x20 {{ pkg = \"rustc\", target = \"{HOST}\" }},\n\
         \x20 {{ pkg = \"rust-std\", target = \"{HOST}\" }},\n\
         \x20 {{ pkg = \"rust-std\", target = \"{TARGET}\" }},\n]\n\n"
    );
    for package in ["cargo", "rustc", "rust-std"] {
        let _ = writeln!(manifest, "[pkg.{package}]\nversion = \"{VERSION}\"\n");
        for target in [HOST, TARGET] {
            if package != "rust-std" && target == TARGET {
                continue;
            }
            let stem = format!("{package}-{VERSION}-{target}");
            let (gz_hash, xz_hash) = &hashes[&(package, target)];
            let _ = write!(
                manifest,
                "[pkg.{package}.target.{target}]\navailable = true\n\
                 url = \"https://{DIST_HOST}/dist/{DATE}/{stem}.tar.gz\"\n\
                 hash = \"{gz_hash}\"\n\
                 xz_url = \"https://{DIST_HOST}/dist/{DATE}/{stem}.tar.xz\"\n\
                 xz_hash = \"{xz_hash}\"\n\n"
            );
        }
    }
    manifest.push_str("[profiles]\nminimal = [\"rustc\", \"cargo\", \"rust-std\"]\ndefault = [\"rustc\", \"cargo\", \"rust-std\"]\n");
    let manifest = manifest.into_bytes();
    let sidecar = format!(
        "{}  channel-rust-{VERSION}.toml\n",
        Hash::of(&manifest).to_hex()
    )
    .into_bytes();
    let studied_downloaded_bytes =
        manifest.len() + sidecar.len() + xz_sizes.values().copied().sum::<usize>();
    files.push((
        format!("{DIST_HOST}/dist/channel-rust-{VERSION}.toml"),
        manifest,
    ));
    files.push((
        format!("{DIST_HOST}/dist/channel-rust-{VERSION}.toml.sha256"),
        sidecar,
    ));
    files.sort_by(|left, right| left.0.cmp(&right.0));
    let total_bytes = files.iter().map(|(_, bytes)| bytes.len()).sum();
    Fixture {
        files,
        total_bytes,
        studied_downloaded_bytes,
        xz_sizes,
    }
}

/// Generate one strict-parser-compatible release and its component archives.
/// Return the manifest bytes shared by all of that release's aliases.
fn pipeline_release(
    version: &str,
    date: &str,
    files: &mut Vec<(String, Vec<u8>)>,
    xz_sizes: &mut BTreeMap<String, usize>,
) -> Vec<u8> {
    let specifications = [
        (
            "rust",
            HOST,
            "lib/rustlib/x86_64-unknown-linux-gnu/lib/librust.rlib",
            format!("tiny rust {version}\n").into_bytes(),
        ),
        (
            "cargo",
            HOST,
            "bin/cargo",
            format!("#!/bin/sh\nprintf '%s\\n' 'cargo {version} (artificial {date})'\n")
                .into_bytes(),
        ),
        (
            "rustc",
            HOST,
            "bin/rustc",
            format!("#!/bin/sh\nprintf '%s\\n' 'rustc {version} (artificial {date})'\n")
                .into_bytes(),
        ),
        (
            "rust-std",
            HOST,
            "lib/rustlib/x86_64-unknown-linux-gnu/lib/libstd.rlib",
            format!("tiny {version} host standard library\n").into_bytes(),
        ),
        (
            "rust-std",
            TARGET,
            "lib/rustlib/wasm32-unknown-unknown/lib/libstd.rlib",
            format!("tiny {version} wasm32 standard library\n").into_bytes(),
        ),
    ];
    let mut hashes = BTreeMap::new();
    for (package, target, payload, body) in specifications {
        let (xz, gz) = component_archives(package, target, payload, &body, version);
        let stem = format!("{package}-{version}-{target}");
        let xz_name = format!("{stem}.tar.xz");
        let gz_name = format!("{stem}.tar.gz");
        hashes.insert(
            (package, target),
            (Hash::of(&gz).to_hex(), Hash::of(&xz).to_hex()),
        );
        xz_sizes.insert(xz_name.clone(), xz.len());
        files.push((format!("{DIST_HOST}/dist/{date}/{xz_name}"), xz));
        files.push((format!("{DIST_HOST}/dist/{date}/{gz_name}"), gz));
    }

    let rust_stem = format!("rust-{version}-{HOST}");
    let (gzip_digest, xz_digest) = &hashes[&("rust", HOST)];
    let mut manifest = format!(
        "manifest-version = \"2\"\ndate = \"{date}\"\n\n[pkg.rust]\n\
         version = \"{version} (artificial {date})\"\n\n[pkg.rust.target.{HOST}]\n\
         available = true\n\
         url = \"https://{DIST_HOST}/dist/{date}/{rust_stem}.tar.gz\"\n\
         hash = \"{gzip_digest}\"\n\
         xz_url = \"https://{DIST_HOST}/dist/{date}/{rust_stem}.tar.xz\"\n\
         xz_hash = \"{xz_digest}\"\ncomponents = [\n\
         \x20 {{ pkg = \"cargo\", target = \"{HOST}\" }},\n\
         \x20 {{ pkg = \"rustc\", target = \"{HOST}\" }},\n\
         \x20 {{ pkg = \"rust-std\", target = \"{HOST}\" }},\n\
         \x20 {{ pkg = \"rust-std\", target = \"{TARGET}\" }},\n]\n\n"
    );
    for package in ["cargo", "rustc", "rust-std"] {
        let _ = writeln!(manifest, "[pkg.{package}]\nversion = \"{version}\"\n");
        for target in [HOST, TARGET] {
            if package != "rust-std" && target == TARGET {
                continue;
            }
            let stem = format!("{package}-{version}-{target}");
            let (gz_hash, xz_hash) = &hashes[&(package, target)];
            let _ = write!(
                manifest,
                "[pkg.{package}.target.{target}]\navailable = true\n\
                 url = \"https://{DIST_HOST}/dist/{date}/{stem}.tar.gz\"\n\
                 hash = \"{gz_hash}\"\n\
                 xz_url = \"https://{DIST_HOST}/dist/{date}/{stem}.tar.xz\"\n\
                 xz_hash = \"{xz_hash}\"\n\n"
            );
        }
    }
    manifest.push_str("[profiles]\nminimal = [\"rustc\", \"cargo\", \"rust-std\"]\ndefault = [\"rustc\", \"cargo\", \"rust-std\"]\ncomplete = [\"rustc\", \"cargo\", \"rust-std\"]\n");
    manifest.into_bytes()
}

/// Add one manifest alias and its own correctly named sidecars.
fn push_manifest_alias(files: &mut Vec<(String, Vec<u8>)>, path: &str, manifest: &[u8]) {
    let filename = path.rsplit('/').next().expect("manifest file name");
    let sidecar = format!("{}  {filename}\n", Hash::of(manifest).to_hex()).into_bytes();
    files.push((path.to_string(), manifest.to_vec()));
    files.push((format!("{path}.sha256"), sidecar));
    files.push((format!("{path}.asc"), ARTIFICIAL_ASC.to_vec()));
}

/// Add an artificial installer and its matching sidecar. Linux uses the
/// named `*./` form; the recorded Windows response is a bare hash plus LF.
fn push_installer(files: &mut Vec<(String, Vec<u8>)>, pair: InstallerFilePair) {
    let InstallerFilePair { binary, sha256 } = pair;
    let filename = binary.path.rsplit('/').next().expect("installer file name");
    let bytes = format!("artificial installer stand-in: {}\n", binary.path).into_bytes();
    let hash = Hash::of(&bytes).to_hex();
    let sidecar = if std::path::Path::new(filename)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
    {
        format!("{hash}\n").into_bytes()
    } else {
        format!("{hash} *./{filename}\n").into_bytes()
    };
    files.push((binary.path, bytes));
    files.push((sha256.path, sidecar));
}

/// Construct a two-release artificial upstream for F3 online and e2e tests.
///
/// Every manifest passes [`crate::parse_manifest`]. The old release has dated
/// and versioned aliases; the new release has those plus the sole canonical
/// stable alias. All aliases of one release have byte-identical manifest bytes,
/// while each `.sha256` names its own alias. `manifests.txt` is supplied as an
/// online selection input, not as a snapshot leaf. Installer and script bytes
/// are deliberate stand-ins and must not be used as execution evidence.
///
/// # Panics
/// Panics if a fixed test host/version is rejected or an in-memory encoder fails.
#[must_use]
pub fn pipeline_fixture() -> Fixture {
    let mut files = Vec::new();
    let mut xz_sizes = BTreeMap::new();
    let old_manifest = pipeline_release(OLD_VERSION, OLD_DATE, &mut files, &mut xz_sizes);
    let new_manifest = pipeline_release(NEW_VERSION, NEW_DATE, &mut files, &mut xz_sizes);

    let old_dated = format!("{DIST_HOST}/dist/{OLD_DATE}/channel-rust-stable.toml");
    let old_versioned = format!("{DIST_HOST}/dist/channel-rust-{OLD_VERSION}.toml");
    let new_dated = format!("{DIST_HOST}/dist/{NEW_DATE}/channel-rust-stable.toml");
    let new_versioned = format!("{DIST_HOST}/dist/channel-rust-{NEW_VERSION}.toml");
    let canonical = format!("{DIST_HOST}/dist/channel-rust-stable.toml");
    for (path, manifest) in [
        (old_dated.clone(), &old_manifest),
        (old_versioned, &old_manifest),
        (new_dated.clone(), &new_manifest),
        (new_versioned, &new_manifest),
        (canonical.clone(), &new_manifest),
    ] {
        push_manifest_alias(&mut files, &path, manifest);
    }

    let manifest_list = format!("{old_dated}\n{new_dated}\n").into_bytes();
    files.push((format!("{DIST_HOST}/manifests.txt"), manifest_list));
    let release_stable =
        format!("schema-version = \"1\"\nversion = \"{RUSTUP_VERSION}\"\n").into_bytes();
    files.push((release_stable_file().path, release_stable));
    for host in [HOST, WINDOWS] {
        push_installer(
            &mut files,
            current_installer(host).expect("artificial current installer host"),
        );
        push_installer(
            &mut files,
            archived_installer(RUSTUP_VERSION, host).expect("artificial archive installer"),
        );
    }
    files.push((
        installer_script_file().path,
        b"#!/bin/sh\n# artificial installer script stand-in; do not execute\n".to_vec(),
    ));

    files.sort_by(|left, right| left.0.cmp(&right.0));
    let total_bytes = files.iter().map(|(_, bytes)| bytes.len()).sum();
    let newest_prefix = format!("{DIST_HOST}/dist/{NEW_DATE}/");
    let canonical_sidecar = format!("{canonical}.sha256");
    let studied_downloaded_bytes = files
        .iter()
        .filter(|(path, _)| {
            path == &canonical
                || path == &canonical_sidecar
                || (path.starts_with(&newest_prefix) && path.ends_with(".tar.xz"))
        })
        .map(|(_, bytes)| bytes.len())
        .sum();
    Fixture {
        files,
        total_bytes,
        studied_downloaded_bytes,
        xz_sizes,
    }
}
