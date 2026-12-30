//! H7: real pip (current and 22.0.2), `uv pip install` and `poetry
//! install` against a site a `pypi` repository was synced, planned,
//! exported and imported into, with no index setting: only the site's CA
//! and a proxy that reaches it for every host. The clients are named by
//! `AGM_PIP` and `AGM_PIP_OLD` (a Python with that pip), `AGM_POETRY` and
//! `AGM_UV` (default `uv`); one that is missing skips its part, or fails
//! it under `AGM_REQUIRE_INTEROP`.

use std::ffi::OsString;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use agm_online::dir::Online;
use agm_online::release::{ExportKind, export, plan};
use agm_serve::{Form, Lookup, PYPI_HOST, Response};

use super::pypi::{lock_online, pypi_site, pypi_upstream};
use super::serving::connect_proxy;
use super::{SYNC_TIME, Upstream, copy_dir, import, interop_skipped, sync};

/// The H4 fixture's lockfile synced, planned and exported; the volume.
fn volume(dir: &Path) -> PathBuf {
    let online_dir = lock_online(dir);
    let files = pypi_upstream();
    let upstream = Upstream::start_paths(dir, 1, &files);
    let online = Online::open(&online_dir).unwrap();
    let report = sync(&online, SYNC_TIME.parse().unwrap(), &upstream.fetcher()).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    plan(&online, SYNC_TIME).unwrap();
    let built = export(&online, &ExportKind::Seed, &dir.join("seed"), SYNC_TIME, 0).unwrap();
    agm_site::testing::sign(&built[0].path);
    built[0].path.clone()
}

/// The text of the file the site answers at `path` of `pypi.org` in
/// `form`, with its content type; `None` for any other answer.
pub(super) fn page(site: &Path, path: &str, form: Form) -> Option<(String, String)> {
    let (view, _, _) = agm_site::site::open_site(site).unwrap();
    match view.lookup_form(PYPI_HOST, path, form).unwrap() {
        Response::File {
            hash,
            size,
            content_type,
            ..
        } => {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut view.open_range(hash, 0, size).unwrap(), &mut text)
                .unwrap();
            Some((text, content_type.unwrap()))
        }
        _ => None,
    }
}

/// A client named by `variable`, or `default` on the `PATH`; `None`, the
/// part skipped, when it does not run.
pub(super) fn client(variable: &str, default: Option<&str>, args: &[&str]) -> Option<OsString> {
    let program = std::env::var_os(variable).or_else(|| default.map(OsString::from))?;
    match Command::new(&program).args(args).output() {
        Ok(output) if output.status.success() => Some(program),
        _ => None,
    }
}

/// `program args…` with only the site's CA trusted and every host reached
/// through `proxy`; no index, mirror or configuration variable.
fn run(program: &OsString, args: &[&str], dir: &Path, ca: &Path, proxy: SocketAddr) -> Output {
    run_command(Command::new(program), args, dir, ca, proxy)
}

/// [`run`] of a command already made, with variables of its own.
pub(super) fn run_command(
    mut command: Command,
    args: &[&str],
    dir: &Path,
    ca: &Path,
    proxy: SocketAddr,
) -> Output {
    let proxy = format!("http://{proxy}");
    command
        .args(args)
        .current_dir(dir)
        .env("HOME", dir.join("home"))
        .env("XDG_CONFIG_HOME", dir.join("home/config"))
        .env("XDG_CACHE_HOME", dir.join("home/cache"))
        .env("PIP_CONFIG_FILE", "/dev/null")
        .env("PIP_NO_CACHE_DIR", "1")
        .env("PIP_DISABLE_PIP_VERSION_CHECK", "1")
        .env("PIP_CERT", ca)
        .env("UV_NO_CONFIG", "1")
        .env("UV_CACHE_DIR", dir.join("home/uv-cache"))
        .env("POETRY_CACHE_DIR", dir.join("home/poetry-cache"))
        .env("POETRY_CONFIG_DIR", dir.join("home/poetry-config"))
        .env("POETRY_VIRTUALENVS_IN_PROJECT", "true")
        .env("POETRY_NO_INTERACTION", "1")
        // The project's venv on the Python Poetry runs on, the target's,
        // not the first `python3` on the PATH: the site carries wheels
        // for the target only (Ubuntu 26.04's is newer, R35).
        .env("POETRY_VIRTUALENVS_USE_POETRY_PYTHON", "true")
        .env("SSL_CERT_FILE", ca)
        .env("REQUESTS_CA_BUNDLE", ca)
        .env("NO_PROXY", "")
        .env("no_proxy", "");
    for name in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        command.env(name, &proxy);
    }
    for name in [
        "HTTP_PROXY",
        "http_proxy",
        "PIP_INDEX_URL",
        "PIP_EXTRA_INDEX_URL",
        "UV_INDEX_URL",
        "UV_DEFAULT_INDEX",
        "UV_INDEX",
        "UV_EXTRA_INDEX_URL",
        "SSL_CERT_DIR",
        "CURL_CA_BUNDLE",
        "VIRTUAL_ENV",
    ] {
        command.env_remove(name);
    }
    command.output().unwrap()
}

/// The output's text, both streams.
pub(super) fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn the_site_serves_cut_pages_in_both_forms() {
    let dir = agm_testutil::TestDir::new("e2e-pypi-pages");
    let volume = volume(&dir);
    let site = pypi_site(&dir, "site");
    import(&volume, &site);
    let (html, html_type) = page(&site, "/simple/six/", Form::Html).unwrap();
    assert_eq!(html_type, "text/html; charset=utf-8");
    let (json, json_type) = page(&site, "/simple/six/", Form::Json).unwrap();
    assert_eq!(json_type, "application/vnd.pypi.simple.v1+json");
    // six 1.17.0 alone, both files: the lockfile's.
    let six: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(six["versions"], serde_json::json!(["1.17.0"]));
    assert_eq!(six["files"].as_array().unwrap().len(), 2);
    assert_eq!(html.matches("<a href=").count(), 2);
    let (root, _) = page(&site, "/simple/", Form::Html).unwrap();
    assert_eq!(root.matches("<a href=").count(), 2);
    assert!(root.contains("/simple/markupsafe/") && root.contains("/simple/six/"));
    let (release, release_type) = page(&site, "/pypi/six/1.17.0/json", Form::Html).unwrap();
    assert_eq!(release_type, "application/json");
    let release: serde_json::Value = serde_json::from_str(&release).unwrap();
    assert_eq!(release["urls"].as_array().unwrap().len(), 2);
    assert!(page(&site, "/simple/requests/", Form::Json).is_none());

    // The static tree holds the HTML form and answers as `agm serve` does.
    super::serving::static_tree_answers_as_serve(&site, &dir.join("static"));
    let six =
        fs::read_to_string(dir.join("static/current/pypi.org/simple/six/.agm-index")).unwrap();
    assert_eq!(six, html);

    // With no payload, no file is left: no project is served.
    let stripped = dir.join("stripped").join(volume.file_name().unwrap());
    copy_dir(&volume, &stripped);
    fs::remove_dir_all(stripped.join("payload")).unwrap();
    let holed = pypi_site(&dir, "holed");
    import(&stripped, &holed);
    assert!(page(&holed, "/simple/six/", Form::Html).is_none());
    let (root, _) = page(&holed, "/simple/", Form::Html).unwrap();
    assert_eq!(root.matches("<a href=").count(), 0);
}

/// H9: pip, set up from the site's setup page alone: the command it
/// shows, in a fresh virtual environment, with `PIP_CERT`, the variable it
/// names where the CA is not in the system's store.
#[test]
fn pip_installs_from_the_setup_page_alone() {
    let Some(python) = client("AGM_PIP", None, &["-m", "pip", "--version"]) else {
        interop_skipped("AGM_PIP does not run: the setup page's pip test is skipped");
        return;
    };
    let dir = agm_testutil::TestDir::new("e2e-pypi-setup-page");
    let volume = volume(&dir);
    let site = pypi_site(&dir, "site");
    import(&volume, &site);
    let ca = site.join(agm_site::site::CA_DIR).join("ca.pem");
    let (https, _http, _runtime) = super::setup::serve_site(&site);
    let proxy = connect_proxy(https);
    let page =
        super::serving::https_get(&super::serving::tls_client(&ca), https, PYPI_HOST, ".agm/")
            .unwrap()
            .1;
    let page = String::from_utf8(page).unwrap();
    assert!(page.contains("<code>PIP_CERT</code>"), "{page}");
    let shown = page
        .split("<pre>python -m pip install ")
        .nth(1)
        .and_then(|rest| rest.split("</pre>").next())
        .expect("the page shows a pip command");
    assert_eq!(shown, "markupsafe");
    let work = dir.join("work");
    fs::create_dir_all(work.join("home")).unwrap();
    // The page's command as it is; `PIP_TARGET` keeps the install out of
    // the Python's own environment.
    let target = work.join("installed");
    let mut command = Command::new(&python);
    command.env("PIP_TARGET", &target);
    let output = run_command(command, &["-m", "pip", "install", shown], &work, &ca, proxy);
    assert!(output.status.success(), "{}", text(&output));
    let imported = Command::new(&python)
        .args(["-I", "-c", "import sys; sys.path.insert(0, sys.argv[1]); import markupsafe; print(markupsafe.escape('<'))"])
        .arg(&target)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&imported.stdout).trim(),
        "&lt;",
        "{}",
        text(&imported)
    );
}

#[test]
fn real_pip_uv_and_poetry_install_from_a_site() {
    let pip = client("AGM_PIP", None, &["-m", "pip", "--version"]);
    let old_pip = client("AGM_PIP_OLD", None, &["-m", "pip", "--version"]);
    let uv = client("AGM_UV", Some("uv"), &["--version"]);
    let poetry = client("AGM_POETRY", None, &["--version"]);
    for (name, found) in [
        ("AGM_PIP", pip.is_some()),
        ("AGM_PIP_OLD", old_pip.is_some()),
        ("uv (AGM_UV)", uv.is_some()),
        ("AGM_POETRY", poetry.is_some()),
    ] {
        if !found {
            interop_skipped(&format!(
                "{name} does not run: its part of the pypi client test is skipped"
            ));
        }
    }
    let dir = agm_testutil::TestDir::new("e2e-pypi-clients");
    let volume = volume(&dir);
    let site = pypi_site(&dir, "site");
    import(&volume, &site);
    let ca = site.join(agm_site::site::CA_DIR).join("ca.pem");
    let (https, _http, _runtime) = super::setup::serve_site(&site);
    let proxy = connect_proxy(https);
    let work = dir.join("work");
    fs::create_dir_all(work.join("home")).unwrap();
    let install = |program: &OsString, args: &[&str]| run(program, args, &work, &ca, proxy);

    if let Some(python) = &pip {
        let output = install(
            python,
            &[
                "-m",
                "pip",
                "install",
                "--target",
                "pip",
                "six",
                "markupsafe",
            ],
        );
        assert!(output.status.success(), "{}", text(&output));
        assert!(work.join("pip/six.py").is_file());
        assert!(work.join("pip/markupsafe").is_dir());
        // What is not carried fails, as a project PyPI does not have.
        let output = install(
            python,
            &["-m", "pip", "install", "--target", "none", "requests"],
        );
        assert!(!output.status.success());
        assert!(
            text(&output).contains("No matching distribution"),
            "{}",
            text(&output)
        );
    }
    if let Some(python) = &old_pip {
        // pip 22.0.2 reads HTML alone; six is the wheel its Python installs.
        let output = install(python, &["-m", "pip", "install", "--target", "old", "six"]);
        assert!(output.status.success(), "{}", text(&output));
        assert!(work.join("old/six.py").is_file());
    }
    if let (Some(uv), Some(python)) = (&uv, &pip) {
        let python = python.to_str().unwrap();
        let output = install(
            uv,
            &[
                "pip",
                "install",
                "--python",
                python,
                "--target",
                "uv",
                "six",
                "markupsafe",
            ],
        );
        assert!(output.status.success(), "{}", text(&output));
        assert!(work.join("uv/six.py").is_file());
        assert!(work.join("uv/markupsafe").is_dir());
    }
    if let Some(poetry) = &poetry {
        let project = work.join("project");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("pyproject.toml"),
            "[project]\nname = \"demo\"\nversion = \"0.1.0\"\nrequires-python = \">=3.13\"\n\
             dependencies = [\"six==1.17.0\", \"markupsafe==3.0.3\"]\n\n\
             [tool.poetry]\npackage-mode = false\n",
        )
        .unwrap();
        let output = run(poetry, &["install"], &project, &ca, proxy);
        assert!(output.status.success(), "{}", text(&output));
        assert!(project.join("poetry.lock").is_file());
        assert!(project.join(".venv").is_dir());
    }
}
