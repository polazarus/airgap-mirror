//! The exact inputs (H4) read from real files: a `uv.lock` that `uv`
//! 0.13.9 wrote, and the `pylock.toml` and hashed requirement file it
//! exported from it (`tests/fixtures/h4-lock-2026-12-22/README.md`).

use std::collections::BTreeSet;

use agm_src_pypi::{
    Inputs, Platform, Target, Version, WantedFiles, file_version, fits, is_sdist,
    parse_hashed_requirements, parse_pylock, parse_uv_lock,
};

fn fixture(name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/h4-lock-2026-12-22/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"))
}

fn target(python: &str, platform: &str) -> Target {
    Target::new(python, platform.parse::<Platform>().unwrap()).unwrap()
}

/// This machine, where `uv sync --frozen` ran, and an Apple Silicon Mac.
fn linux_and_mac() -> Vec<Target> {
    vec![
        target("3.13", "manylinux_2_41_x86_64"),
        target("3.12", "macosx_14_0_arm64"),
    ]
}

/// `(project, version, file names)` of each wanted version, sorted.
fn locked(inputs: &Inputs) -> Vec<(String, String, Vec<String>)> {
    let mut wanted: Vec<_> = inputs
        .wanted
        .iter()
        .map(|wanted| {
            let WantedFiles::Locked(files) = &wanted.files else {
                panic!("{}: not locked files", wanted.project);
            };
            let mut names: Vec<String> = files.iter().map(|file| file.filename.clone()).collect();
            names.sort();
            (wanted.project.clone(), wanted.version.to_string(), names)
        })
        .collect();
    wanted.sort();
    wanted
}

fn expected_linux_and_mac() -> Vec<(String, String, Vec<String>)> {
    vec![
        (
            "markupsafe".to_string(),
            "3.0.3".to_string(),
            vec![
                "markupsafe-3.0.3-cp312-cp312-macosx_11_0_arm64.whl".to_string(),
                "markupsafe-3.0.3-cp313-cp313-manylinux2014_x86_64.manylinux_2_17_x86_64.manylinux_2_28_x86_64.whl".to_string(),
                "markupsafe-3.0.3.tar.gz".to_string(),
            ],
        ),
        (
            "six".to_string(),
            "1.17.0".to_string(),
            vec![
                "six-1.17.0-py2.py3-none-any.whl".to_string(),
                "six-1.17.0.tar.gz".to_string(),
            ],
        ),
    ]
}

#[test]
fn a_uv_lock_gives_what_uv_sync_needs_on_each_target() {
    let inputs = parse_uv_lock(&fixture("uv.lock"), &linux_and_mac()).unwrap();
    assert!(inputs.notes.is_empty(), "{:?}", inputs.notes);
    // colorama is for Windows only: no target reaches it.
    assert_eq!(locked(&inputs), expected_linux_and_mac());
    // What `uv sync --frozen` downloaded on this machine is in it.
    let urls: BTreeSet<&str> = inputs
        .wanted
        .iter()
        .flat_map(|wanted| match &wanted.files {
            WantedFiles::Locked(files) => files.iter().map(|file| file.url.as_str()),
            WantedFiles::Hashes(_) | WantedFiles::Fitting { .. } => unreachable!(),
        })
        .collect();
    for url in fixture("uv-sync-downloads.txt").lines() {
        assert!(urls.contains(url), "{url}");
    }
    // A Windows target reaches colorama, and takes its own wheels.
    let windows = parse_uv_lock(&fixture("uv.lock"), &[target("3.12", "win_amd64")]).unwrap();
    let projects: Vec<_> = locked(&windows)
        .into_iter()
        .map(|(project, _, files)| (project, files.len()))
        .collect();
    assert_eq!(
        projects,
        [
            ("colorama".to_string(), 2),
            ("markupsafe".to_string(), 2),
            ("six".to_string(), 2)
        ]
    );
}

#[test]
fn a_pylock_gives_what_its_uv_lock_gives() {
    let inputs = parse_pylock(&fixture("pylock.toml"), &linux_and_mac()).unwrap();
    assert!(inputs.notes.is_empty(), "{:?}", inputs.notes);
    assert_eq!(locked(&inputs), expected_linux_and_mac());
    let uv = parse_uv_lock(&fixture("uv.lock"), &linux_and_mac()).unwrap();
    let files = |inputs: &Inputs| {
        let mut files: Vec<_> = inputs
            .wanted
            .iter()
            .flat_map(|wanted| match &wanted.files {
                WantedFiles::Locked(files) => files.clone(),
                WantedFiles::Hashes(_) | WantedFiles::Fitting { .. } => unreachable!(),
            })
            .collect();
        files.sort();
        files
    };
    assert_eq!(files(&inputs), files(&uv));
}

#[test]
fn a_hashed_requirement_file_gives_versions_and_their_hashes() {
    let inputs = parse_hashed_requirements(&fixture("requirements.txt"), &linux_and_mac()).unwrap();
    let wanted: Vec<_> = inputs
        .wanted
        .iter()
        .map(|wanted| {
            let WantedFiles::Hashes(hashes) = &wanted.files else {
                panic!("not hashes");
            };
            (
                wanted.project.as_str(),
                wanted.version.to_string(),
                hashes.len(),
            )
        })
        .collect();
    // The lock's 55 wheels of markupsafe and its sdist, as `uv export`
    // writes them.
    assert_eq!(
        wanted,
        [
            ("markupsafe", "3.0.3".to_string(), 56),
            ("six", "1.17.0".to_string(), 2)
        ]
    );
    let windows =
        parse_hashed_requirements(&fixture("requirements.txt"), &[target("3.12", "win32")])
            .unwrap();
    assert_eq!(windows.wanted[0].project, "colorama");
}

#[test]
fn what_a_lockfile_names_off_pypi_is_a_note() {
    let text = fixture("uv.lock").replace(
        "name = \"six\"\nversion = \"1.17.0\"\nsource = { registry = \"https://pypi.org/simple\" }",
        "name = \"six\"\nversion = \"1.17.0\"\nsource = { registry = \"https://example.org/simple\" }",
    );
    let inputs = parse_uv_lock(&text, &linux_and_mac()).unwrap();
    assert_eq!(
        inputs.notes,
        ["six: from https://example.org/simple, not PyPI, not mirrored"]
    );
    assert_eq!(inputs.wanted.len(), 1);
}

#[test]
fn what_the_readers_do_not_know_is_refused() {
    let targets = linux_and_mac();
    let uv = fixture("uv.lock");
    for (text, error) in [
        (
            uv.replace("version = 1\n", "version = 2\n"),
            "version: only format 1 is read",
        ),
        (
            format!("{uv}\n[extra]\n"),
            "extra: a key this reader does not know",
        ),
        (
            uv.replace("revision = 5\n", "revision = 5\nnew-key = 1\n"),
            "new-key: a key this reader does not know",
        ),
        (
            uv.replace("{ name = \"six\" },", "{ name = \"sax\" },"),
            "package[1].dependencies[2]: no package sax in the lockfile",
        ),
    ] {
        assert_eq!(
            parse_uv_lock(&text, &targets).unwrap_err().to_string(),
            error
        );
    }
    let pylock = fixture("pylock.toml");
    let text = pylock.replace("lock-version = \"1.0\"", "lock-version = \"2.0\"");
    assert_eq!(
        parse_pylock(&text, &targets).unwrap_err().to_string(),
        "lock-version: only major version 1 is read"
    );
    for (text, error) in [
        (
            "six @ https://example.org/six.tar.gz\n",
            "line 1: a URL requirement is not mirrored",
        ),
        (
            "six>=1 --hash=sha256:562042078c2752549f6d8a7c86dbc5dd708088a7be6d80672ec7b07100b72468\n",
            "line 1: a requirement with hashes must be one exact version (==)",
        ),
        (
            "six>=1 --hash=sha256:00\n",
            "line 1: --hash: expected sha256:<64 lowercase hex characters>",
        ),
        (
            "-r other.txt\n",
            "line 1: -r: an option this reader does not take",
        ),
        (
            "--extra-index-url https://example.org\n",
            "line 1: --extra-index-url: an option this reader does not take",
        ),
        (
            "-i https://example.org/simple\n",
            "line 1: an index that is not PyPI's",
        ),
        (
            "six==1.* \\\n  --hash=sha256:562042078c2752549f6d8a7c86dbc5dd708088a7be6d80672ec7b07100b72468\n",
            "line 1: a requirement with hashes must be one exact version (==)",
        ),
    ] {
        assert_eq!(
            parse_hashed_requirements(text, &targets)
                .unwrap_err()
                .to_string(),
            error,
            "{text}"
        );
    }
    let accepted = "--index-url https://pypi.org/simple/\n--require-hashes\n# a comment\n\
                    six==1.17.0 ; python_version >= \"3\" \\\n    --hash=sha256:562042078c2752549f6d8a7c86dbc5dd708088a7be6d80672ec7b07100b72468\n    # via h4\n";
    let inputs = parse_hashed_requirements(accepted, &targets).unwrap();
    assert_eq!(inputs.wanted.len(), 1);
    // Requirements without hashes are pins, their markers left to the
    // closure.
    let inputs = parse_hashed_requirements(
        "requests>=2.31\nclick ; sys_platform == 'cygwin'\n",
        &targets,
    )
    .unwrap();
    assert_eq!(inputs.wanted, []);
    let pins: Vec<String> = inputs.pins.iter().map(ToString::to_string).collect();
    assert_eq!(
        pins,
        ["requests>=2.31", "click; sys_platform == \"cygwin\""]
    );
}

#[test]
fn file_names_give_their_version() {
    let version = |text: &str| Some(text.parse::<Version>().unwrap());
    assert_eq!(file_version("six-1.17.0.tar.gz", "six"), version("1.17.0"));
    assert_eq!(
        file_version("python-dateutil-2.8.2.tar.gz", "python-dateutil"),
        version("2.8.2")
    );
    assert_eq!(
        file_version("MarkupSafe-2.0.1.zip", "markupsafe"),
        version("2.0.1")
    );
    assert_eq!(
        file_version("zope.interface-6.0-cp312-cp312-win32.whl", "zope-interface"),
        version("6.0")
    );
    assert_eq!(file_version("six-1.17.0.tar.gz", "sax"), None);
    assert_eq!(file_version("six-1.17.0.egg", "six"), None);
    assert!(is_sdist("Six-1.0.TAR.GZ") && !is_sdist("six-1.0-py3-none-any.whl"));
    let linux = [target("3.12", "manylinux_2_28_x86_64")];
    assert!(fits("six-1.0.zip", &linux).unwrap());
    assert!(!fits("six-1.0-py2.7.egg", &linux).unwrap());
    assert!(!fits("six-1.0-cp313-cp313-win_amd64.whl", &linux).unwrap());
    assert!(fits("bad.whl", &linux).is_err());
}
