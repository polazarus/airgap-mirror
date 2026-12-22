//! H8: a `uv` repository synced from a recorded GitHub API, its release
//! assets and the Python builds its list names, exchanged and served at
//! `github.com` and under Astral's names (decision 61); and, with the real
//! files, `uv python install` and uv's installer from a site with no
//! setting.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::process::{Command, Output};

use agm_import::ImportStore;
use agm_src_http::FetchError;

use super::github_release::Recorded;
use super::serving::connect_proxy;
use super::*;

const TAG: &str = "0.13.9";
const API: &str = "https://api.github.com/repos/astral-sh/uv/releases/tags/0.13.9";
const RELEASES: &str = "https://github.com/astral-sh/uv/releases/download/0.13.9";
const LIST_NEW: &str = "https://raw.githubusercontent.com/astral-sh/uv/0.13.9/crates/uv-python-managed/download-metadata.json";
const LIST_OLD: &str =
    "https://raw.githubusercontent.com/astral-sh/uv/0.13.9/crates/uv-python/download-metadata.json";
const BUILD: &str = "astral-sh/python-build-standalone/releases/download/20261110/cpython-3.12.16+20261110-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz";
const ARCHIVE: &str = "uv-x86_64-unknown-linux-gnu.tar.gz";

const CONFIG: &str = "[repository.uv]\nkind = \"uv\"\nversions = \"0.13.9\"\n\
    pythons = [\"3.12\"]\ntriples = [\"x86_64-unknown-linux-gnu\"]\n";

/// A release's API answer naming `assets`, each with its digest and size.
fn release_json(assets: &[(&str, &[u8])]) -> Vec<u8> {
    let assets: Vec<serde_json::Value> = assets
        .iter()
        .map(|(name, bytes)| {
            serde_json::json!({
                "name": name,
                "browser_download_url": format!("{RELEASES}/{name}"),
                "digest": format!("sha256:{}", Hash::of(bytes).to_hex()),
                "size": bytes.len(),
            })
        })
        .collect();
    serde_json::to_vec(&serde_json::json!({
        "tag_name": TAG,
        "draft": false,
        "prerelease": false,
        "assets": assets,
    }))
    .unwrap()
}

/// A list of builds: the one the repository takes, as upstream writes its
/// URL (`%2B`), and one of another platform.
fn list_json(build: &[u8]) -> Vec<u8> {
    let entry = |os: &str, sha256: String| {
        serde_json::json!({
            "name": "cpython",
            "arch": { "family": "x86_64", "variant": null },
            "os": os, "libc": if os == "linux" { "gnu" } else { "none" },
            "major": 3, "minor": 12, "patch": 16, "prerelease": "",
            "url": format!("https://github.com/{}", BUILD.replace('+', "%2B")).replace("unknown-linux-gnu", if os == "linux" { "unknown-linux-gnu" } else { "apple-darwin" }),
            "sha256": sha256, "variant": null, "build": "20261110",
        })
    };
    serde_json::to_vec(&serde_json::json!({
        "cpython-3.12.16-linux-x86_64-gnu": entry("linux", Hash::of(build).to_hex()),
        "cpython-3.12.16-darwin-x86_64-none": entry("darwin", "00".repeat(32)),
    }))
    .unwrap()
}

/// A site subscribed to the `uv` repository.
fn uv_site(dir: &Path, name: &str) -> PathBuf {
    let site = dir.join(name);
    agm_site::site::init(&site, name).unwrap();
    agm_site::testing::trust(&site);
    ImportStore::open(&site)
        .unwrap()
        .set_structural_missing("uv", &[])
        .unwrap();
    site
}

/// Sync `upstream` with `config`, plan, export a seed and sign it: the
/// sync's notes and the volume.
fn sync_and_export(dir: &Path, config: &str, upstream: Recorded) -> (Vec<String>, PathBuf) {
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(online_dir.join(CONFIG_FILE), config).unwrap();
    let online = Online::open(&online_dir).unwrap();
    let report = agm_online::sync::sync_with_github_token(
        &online,
        SYNC_TIME.parse().unwrap(),
        &Engine::new(upstream).unwrap(),
        None,
    )
    .unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    let lines = plan(&online, SYNC_TIME).unwrap();
    assert!(lines[0].starts_with("uv: #1 "), "{lines:?}");
    let built = export(&online, &ExportKind::Seed, &dir.join("seed"), SYNC_TIME, 0).unwrap();
    assert_eq!(built.len(), 1);
    agm_site::testing::sign(&built[0].path);
    (report.notes, built[0].path.clone())
}

#[test]
fn a_uv_snapshot_serves_assets_and_builds_at_github_and_astral() {
    let dir = agm_testutil::TestDir::new("e2e-uv");
    let archive = b"uv archive".to_vec();
    let installer = b"#!/bin/sh\necho installer\n".to_vec();
    let build = b"a python build".to_vec();
    let assets: Vec<(&str, &[u8])> = vec![
        (ARCHIVE, &archive),
        ("uv-x86_64-unknown-linux-gnu.tar.gz.sha256", b"sum"),
        ("uv-installer.sh", &installer),
        ("sha256.sum", b"sums"),
        ("dist-manifest.json", b"{}"),
        // Not needed for this triple: not fetched.
        ("uv-aarch64-apple-darwin.tar.gz", b"other"),
    ];
    let mut recorded = BTreeMap::from([
        (API.to_string(), release_json(&assets)),
        // Only at the older place: the sync falls back to it.
        (LIST_OLD.to_string(), list_json(&build)),
        (
            format!("https://github.com/{}", BUILD.replace('+', "%2B")),
            build.clone(),
        ),
    ]);
    for (name, bytes) in &assets {
        recorded.insert(format!("{RELEASES}/{name}"), bytes.to_vec());
    }
    let (notes, volume) = sync_and_export(&dir, CONFIG, Recorded(recorded));
    // The release lacks its PowerShell installer: a note.
    assert!(
        notes
            .iter()
            .any(|note| note.contains("has no asset uv-installer.ps1")),
        "{notes:?}"
    );

    let site = uv_site(&dir, "site");
    import(&volume, &site);
    let release = format!("astral-sh/uv/releases/download/{TAG}");
    for (host, path, bytes) in [
        ("github.com", format!("{release}/{ARCHIVE}"), &archive),
        (
            "releases.astral.sh",
            format!("github/uv/releases/download/{TAG}/{ARCHIVE}"),
            &archive,
        ),
        ("github.com", BUILD.to_string(), &build),
        ("github.com", BUILD.replace('+', "%2B"), &build),
        (
            "releases.astral.sh",
            BUILD.replace("astral-sh/", "github/").replace('+', "%2B"),
            &build,
        ),
        ("astral.sh", "uv/install.sh".to_string(), &installer),
        ("astral.sh", format!("uv/{TAG}/install.sh"), &installer),
        (
            "releases.astral.sh",
            "installers/uv/latest/uv-installer.sh".to_string(),
            &installer,
        ),
        (
            "releases.astral.sh",
            format!("installers/uv/{TAG}/uv-installer.sh"),
            &installer,
        ),
    ] {
        assert_eq!(
            &get_host(&site, host, &path).unwrap(),
            bytes,
            "{host}/{path}"
        );
    }
    assert_eq!(
        get_host(
            &site,
            "github.com",
            &format!("{release}/uv-aarch64-apple-darwin.tar.gz")
        ),
        Err(FetchError::Status { status: 404 })
    );

    // Every leaf is payload: without it, each path is a hole.
    let stripped = dir.join("stripped").join(volume.file_name().unwrap());
    copy_dir(&volume, &stripped);
    fs::remove_dir_all(stripped.join("payload")).unwrap();
    let holed = uv_site(&dir, "holed");
    import(&stripped, &holed);
    assert_eq!(
        get_host(&holed, "astral.sh", "uv/install.sh"),
        Err(FetchError::Status { status: 410 })
    );
}

/// The recorded upstream of the real files in `fixtures`: the API's
/// answer for uv 0.13.9 (`release.json`), its list
/// (`download-metadata.json`), the assets of the `x86_64` Linux triple and
/// the `CPython` 3.12 build it names, each under its file name
/// (`docs/refs/uv.md` §7).
fn real_upstream(fixtures: &Path) -> Recorded {
    let read = |name: &str| fs::read(fixtures.join(name)).unwrap();
    let release: serde_json::Value = serde_json::from_slice(&read("release.json")).unwrap();
    let mut recorded = BTreeMap::from([
        (API.to_string(), read("release.json")),
        (LIST_NEW.to_string(), read("download-metadata.json")),
    ]);
    for asset in release["assets"].as_array().unwrap() {
        let name = asset["name"].as_str().unwrap();
        if fixtures.join(name).is_file() {
            let url = asset["browser_download_url"].as_str().unwrap();
            recorded.insert(url.to_string(), read(name));
        }
    }
    let build = BUILD.rsplit('/').next().unwrap();
    recorded.insert(
        format!("https://github.com/{}", BUILD.replace('+', "%2B")),
        read(build),
    );
    Recorded(recorded)
}

/// `program args…` with only the site's CA trusted, every host reached
/// through `proxy`, and no uv setting.
fn run(program: &OsString, args: &[&str], dir: &Path, ca: &Path, proxy: SocketAddr) -> Output {
    let proxy = format!("http://{proxy}");
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(dir)
        .env("HOME", dir.join("home"))
        .env("XDG_CONFIG_HOME", dir.join("home/config"))
        .env("XDG_CACHE_HOME", dir.join("home/cache"))
        .env("XDG_DATA_HOME", dir.join("home/data"))
        .env("XDG_BIN_HOME", dir.join("home/bin"))
        .env("UV_NO_CONFIG", "1")
        .env("UV_CACHE_DIR", dir.join("home/uv-cache"))
        .env("UV_PYTHON_INSTALL_DIR", dir.join("home/pythons"))
        .env("UV_PYTHON_BIN_DIR", dir.join("home/bin"))
        .env("SSL_CERT_FILE", ca)
        .env("CURL_CA_BUNDLE", ca)
        .env("NO_PROXY", "")
        .env("no_proxy", "");
    for name in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        command.env(name, &proxy);
    }
    for name in [
        "HTTP_PROXY",
        "http_proxy",
        "SSL_CERT_DIR",
        "UV_PYTHON_INSTALL_MIRROR",
        "UV_PYTHON_DOWNLOADS_JSON_URL",
        "UV_INSTALLER_GITHUB_BASE_URL",
        "UV_INSTALLER_GHE_BASE_URL",
        "UV_DOWNLOAD_URL",
        "UV_PYTHON",
        "VIRTUAL_ENV",
    ] {
        command.env_remove(name);
    }
    command.output().unwrap()
}

/// The output's text, both streams.
fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// H8: uv 0.13.9 installs `CPython` 3.12 from a site, and uv's installer,
/// fetched from `astral.sh/uv/install.sh`, installs uv from it; neither
/// is told of the site. Needs the real files in `AGM_UV_FIXTURES`
/// (`docs/refs/uv.md` §7), uv 0.13.9 as `AGM_UV` or on the `PATH`, and
/// curl.
#[test]
#[ignore = "needs AGM_UV_FIXTURES, the real uv 0.13.9 files"]
fn real_uv_python_install_and_installer_from_a_site() {
    let fixtures = PathBuf::from(std::env::var_os("AGM_UV_FIXTURES").expect("AGM_UV_FIXTURES"));
    let uv = std::env::var_os("AGM_UV").unwrap_or_else(|| OsString::from("uv"));
    let version = Command::new(&uv).arg("--version").output().unwrap();
    assert!(
        String::from_utf8_lossy(&version.stdout).starts_with("uv 0.13.9"),
        "the list is uv 0.13.9's: {}",
        text(&version)
    );
    let dir = agm_testutil::TestDir::new("e2e-uv-real");
    let (notes, volume) = sync_and_export(&dir, CONFIG, real_upstream(&fixtures));
    assert!(
        notes.iter().all(|note| !note.contains("no build")),
        "{notes:?}"
    );
    let site = uv_site(&dir, "site");
    import(&volume, &site);
    let (https, _http, _runtime) = super::setup::serve_site(&site);
    let proxy = connect_proxy(https);
    let ca = site.join(agm_site::site::CA_DIR).join("ca.pem");
    let work = dir.join("work");
    fs::create_dir_all(work.join("home")).unwrap();

    let installed = run(&uv, &["python", "install", "3.12"], &work, &ca, proxy);
    assert!(installed.status.success(), "{}", text(&installed));
    let found = run(
        &uv,
        &["python", "find", "--managed-python", "3.12"],
        &work,
        &ca,
        proxy,
    );
    assert!(found.status.success(), "{}", text(&found));
    let python = String::from_utf8(found.stdout).unwrap();
    let ran = Command::new(python.trim())
        .args(["-c", "import sys; print(sys.version)"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&ran.stdout).starts_with("3.12.16"),
        "{}",
        text(&ran)
    );

    // The installer as users run it: fetched from its short URL, then run
    // by sh; it installs into a directory of its own.
    let curl = OsString::from("curl");
    let script = work.join("install.sh");
    let fetched = run(
        &curl,
        &[
            "-q",
            "-sSf",
            "-o",
            script.to_str().unwrap(),
            "https://astral.sh/uv/install.sh",
        ],
        &work,
        &ca,
        proxy,
    );
    assert!(fetched.status.success(), "{}", text(&fetched));
    let target = work.join("installed");
    let output = run_installer(&script, &work, &ca, proxy, &target);
    assert!(output.status.success(), "{}", text(&output));
    let version = Command::new(target.join("uv"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&version.stdout).starts_with("uv 0.13.9"),
        "{}",
        text(&version)
    );
}

/// The installer `script`, run by `sh` as [`run`] runs a client, told only
/// to install into `target` and leave the shell's files alone.
fn run_installer(
    script: &Path,
    work: &Path,
    ca: &Path,
    proxy: SocketAddr,
    target: &Path,
) -> Output {
    let mut command = Command::new("sh");
    let proxy_url = format!("http://{proxy}");
    command
        .arg(script)
        .current_dir(work)
        .env("HOME", work.join("home"))
        .env("UV_UNMANAGED_INSTALL", target)
        .env("UV_NO_MODIFY_PATH", "1")
        .env("SSL_CERT_FILE", ca)
        .env("CURL_CA_BUNDLE", ca)
        .env("NO_PROXY", "")
        .env("no_proxy", "");
    for name in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        command.env(name, &proxy_url);
    }
    for name in [
        "HTTP_PROXY",
        "http_proxy",
        "UV_INSTALLER_GITHUB_BASE_URL",
        "UV_INSTALLER_GHE_BASE_URL",
        "UV_DOWNLOAD_URL",
        "INSTALLER_DOWNLOAD_URL",
    ] {
        command.env_remove(name);
    }
    command.output().unwrap()
}
