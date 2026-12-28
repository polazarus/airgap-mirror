//! I17: `PyPI` pages after holes. `app` 2.0 needs `lib>=2`, `app` 1.0
//! `lib<2`; a scanner removes lib 2.0's wheel on the way. The site's pages
//! then list neither lib 2.0 nor app 2.0, so a real pip asked for `app`
//! installs 1.0 instead of failing on the hole. pip is named by `AGM_PIP`,
//! as in `pypi_clients`; without it only the pages are checked.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use agm_core::store::Hash;
use agm_online::config::CONFIG_FILE;
use agm_online::dir::Online;
use agm_online::release::{ExportKind, export, plan};
use agm_serve::Form;

use super::pypi::pypi_site;
use super::pypi_clients::{client, page, run_command, text};
use super::serving::connect_proxy;
use super::{SYNC_TIME, Upstream, copy_dir, files_below, import, interop_skipped, sync};

/// The wheel of `project` `version`, a module that says its version, and
/// its core metadata.
fn wheel(project: &str, version: &str, requires: &str) -> (Vec<u8>, String) {
    let mut metadata = format!("Metadata-Version: 2.1\nName: {project}\nVersion: {version}\n");
    for line in requires.split(';').filter(|line| !line.is_empty()) {
        metadata.push_str("Requires-Dist: ");
        metadata.push_str(line);
        metadata.push('\n');
    }
    let info = format!("{project}-{version}.dist-info");
    let files = [
        (
            format!("{project}/__init__.py"),
            format!("VERSION = {version:?}\n"),
        ),
        (format!("{info}/METADATA"), metadata.clone()),
        (
            format!("{info}/WHEEL"),
            "Wheel-Version: 1.0\nGenerator: agm-test\nRoot-Is-Purelib: true\nTag: py3-none-any\n"
                .to_string(),
        ),
    ];
    let mut record = String::new();
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .last_modified_time(zip::DateTime::default());
    for (name, text) in &files {
        writer.start_file(name.as_str(), options).unwrap();
        writer.write_all(text.as_bytes()).unwrap();
        record.push_str(name);
        record.push_str(",,\n");
    }
    record.push_str(&info);
    record.push_str("/RECORD,,\n");
    writer
        .start_file(format!("{info}/RECORD"), options)
        .unwrap();
    writer.write_all(record.as_bytes()).unwrap();
    (writer.finish().unwrap().into_inner(), metadata)
}

/// The upstream: `app` 1.0 and 2.0, `lib` 1.0 and 2.0, each a wheel with
/// its `.metadata`, a simple page per project, a JSON API page per
/// version, and the root page.
fn upstream() -> Vec<(String, Vec<u8>)> {
    let releases = [
        ("app", "1.0", "lib<2"),
        ("app", "2.0", "lib>=2"),
        ("lib", "1.0", ""),
        ("lib", "2.0", ""),
    ];
    let mut files = Vec::new();
    let mut pages: std::collections::BTreeMap<&str, (Vec<serde_json::Value>, Vec<&str>)> =
        std::collections::BTreeMap::new();
    for (project, version, requires) in releases {
        let (bytes, metadata) = wheel(project, version, requires);
        let filename = format!("{project}-{version}-py3-none-any.whl");
        let path = format!("files.pythonhosted.org/packages/{project}/{filename}");
        let url = format!("https://{path}");
        let sha256 = Hash::of(&bytes).to_hex();
        let entry = serde_json::json!({
            "core-metadata": {"sha256": Hash::of(metadata.as_bytes()).to_hex()},
            "filename": filename, "hashes": {"sha256": sha256}, "requires-python": null,
            "size": bytes.len(), "upload-time": "2026-12-01T00:00:00Z", "url": url,
            "yanked": false,
        });
        let release = serde_json::json!({
            "info": {
                "name": project, "version": version, "requires_python": null,
                "requires_dist": requires.split(';').filter(|r| !r.is_empty()).collect::<Vec<_>>(),
                "yanked": false, "yanked_reason": null,
            },
            "last_serial": 9,
            "urls": [{
                "core-metadata": {"sha256": Hash::of(metadata.as_bytes()).to_hex()},
                "digests": {"sha256": sha256}, "filename": filename, "packagetype": "bdist_wheel",
                "python_version": "py3", "requires_python": null, "size": bytes.len(),
                "upload_time_iso_8601": "2026-12-01T00:00:00Z", "url": url, "yanked": false,
                "yanked_reason": null,
            }],
        });
        files.push((
            format!("pypi.org/pypi/{project}/{version}/json"),
            release.to_string().into_bytes(),
        ));
        files.push((format!("{path}.metadata"), metadata.into_bytes()));
        files.push((path, bytes));
        let page = pages.entry(project).or_default();
        page.0.push(entry);
        page.1.push(version);
    }
    for (project, (entries, versions)) in &pages {
        let page = serde_json::json!({
            "files": entries, "meta": {"_last-serial": 9, "api-version": "1.4"},
            "name": project, "versions": versions,
        });
        files.push((
            format!("pypi.org/simple/{project}/"),
            page.to_string().into_bytes(),
        ));
    }
    let root = serde_json::json!({
        "meta": {"_last-serial": 9, "api-version": "1.4"},
        "projects": [{"_last-serial": 9, "name": "app"}, {"_last-serial": 9, "name": "lib"}],
    });
    files.push((
        "pypi.org/simple/".to_string(),
        root.to_string().into_bytes(),
    ));
    files
}

/// A copy of `volume` whose payload lacks every file named `name`, as a
/// scanner that removed it.
fn scanned(dir: &Path, volume: &Path, name: &str) -> PathBuf {
    let copy = dir.join("scanned").join(volume.file_name().unwrap());
    copy_dir(volume, &copy);
    let mut removed = 0;
    for path in files_below(&copy) {
        if !path.to_string_lossy().contains("/payload/") {
            continue;
        }
        let mut archive = zip::ZipArchive::new(fs::File::open(&path).unwrap()).unwrap();
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for index in 0..archive.len() {
            let file = archive.by_index_raw(index).unwrap();
            if file.name().unwrap().ends_with(name) {
                removed += 1;
                continue;
            }
            writer.raw_copy_file(file).unwrap();
        }
        fs::write(&path, writer.finish().unwrap().into_inner()).unwrap();
    }
    assert_eq!(removed, 1, "{name} in the payload");
    copy
}

#[test]
fn pip_resolves_around_a_hole() {
    let dir = agm_testutil::TestDir::new("e2e-pypi-holes");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.pypi]\nkind = \"pypi\"\n\
         targets = [{ python = [\"3.13\"], platform = [\"manylinux_2_41_x86_64\"] }]\n\
         pins = [\"app==1.0\", \"app==2.0\"]\n",
    )
    .unwrap();
    let files = upstream();
    let upstream = Upstream::start_paths(&dir, 1, &files);
    let online = Online::open(&online_dir).unwrap();
    let report = sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    drop(upstream);
    plan(&online, SYNC_TIME).unwrap();
    let built = export(&online, &ExportKind::Seed, &dir.join("seed"), SYNC_TIME, 0).unwrap();
    agm_site::testing::sign(&built[0].path);

    // Whole, the site serves both versions of each.
    let whole = pypi_site(&dir, "whole");
    import(&built[0].path, &whole);
    let versions = |site: &Path, project: &str| {
        let (json, _) = page(site, &format!("simple/{project}/"), Form::Json).unwrap();
        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        json["versions"].clone()
    };
    assert_eq!(versions(&whole, "app"), serde_json::json!(["1.0", "2.0"]));

    // Without lib 2.0's wheel, app 2.0 goes from the pages too.
    let site = pypi_site(&dir, "site");
    import(
        &scanned(&dir, &built[0].path, "lib-2.0-py3-none-any.whl"),
        &site,
    );
    assert_eq!(versions(&site, "lib"), serde_json::json!(["1.0"]));
    assert_eq!(versions(&site, "app"), serde_json::json!(["1.0"]));
    assert!(page(&site, "pypi/app/2.0/json", Form::Json).is_none());

    let Some(python) = client("AGM_PIP", None, &["-m", "pip", "--version"]) else {
        interop_skipped("AGM_PIP does not run: pip around a hole is skipped");
        return;
    };
    let ca = site.join(agm_site::site::CA_DIR).join("ca.pem");
    let (https, _http, _runtime) = super::setup::serve_site(&site);
    let proxy = connect_proxy(https);
    let work = dir.join("work");
    fs::create_dir_all(work.join("home")).unwrap();
    let target = work.join("installed");
    let mut command = Command::new(&python);
    command.env("PIP_TARGET", &target);
    let output = run_command(command, &["-m", "pip", "install", "app"], &work, &ca, proxy);
    assert!(output.status.success(), "{}", text(&output));
    let imported = Command::new(&python)
        .args([
            "-I",
            "-c",
            "import sys; sys.path.insert(0, sys.argv[1]); import app, lib; \
             print(app.VERSION, lib.VERSION)",
        ])
        .arg(&target)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&imported.stdout).trim(),
        "1.0 1.0",
        "{}",
        text(&imported)
    );
}
