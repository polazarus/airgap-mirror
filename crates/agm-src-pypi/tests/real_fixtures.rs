//! The parsers against what `pypi.org` published on 2026-12-21
//! (`tests/fixtures/pypi-2026-12-21/README.md`, `docs/refs/pypi.md` §2).

use agm_core::store::Hash;
use agm_src_pypi::{
    Environment, MetadataFile, Requirement, Specifiers, Version, WheelName, Yanked,
    parse_core_metadata, parse_release_json, parse_root_json, parse_simple_html, parse_simple_json,
    plan_snapshot,
};

/// A fixture's text.
fn fixture(name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/pypi-2026-12-21/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"))
}

#[test]
fn both_forms_of_a_page_list_the_same_files() {
    let json = parse_simple_json(&fixture("simple-idna.json")).unwrap();
    let html = parse_simple_html(&fixture("simple-idna.html")).unwrap();
    assert_eq!(json.name.as_deref(), Some("idna"));
    assert_eq!((json.api_minor, html.api_minor), (4, 4));
    assert_eq!(json.last_serial, Some(44_917_849));
    assert_eq!(html.last_serial, json.last_serial);
    assert_eq!(json.status.as_ref().unwrap().status, "active");
    assert_eq!(html.status, json.status);
    assert_eq!((json.files.len(), json.versions.len()), (79, 44));
    assert_eq!(html.versions, Vec::<String>::new());
    for (json, html) in json.files.iter().zip(&html.files) {
        assert_eq!(json.filename, html.filename);
        assert_eq!(json.url, html.url);
        assert_eq!(json.sha256, html.sha256);
        assert_eq!(json.requires_python, html.requires_python);
        assert_eq!(json.yanked, html.yanked);
        assert_eq!(json.metadata, html.metadata);
        assert!(json.size.is_some() && json.upload_time.is_some());
    }
    let wheels = json.files.iter().filter(|file| {
        std::path::Path::new(&file.filename)
            .extension()
            .is_some_and(|ext| ext == "whl")
    });
    assert!(
        wheels
            .clone()
            .all(|file| file.metadata != MetadataFile::Absent)
    );
    assert_eq!(wheels.count(), 35);
    assert!(
        json.files
            .iter()
            .filter(|file| file.filename.ends_with(".tar.gz"))
            .all(|file| file.metadata == MetadataFile::Absent)
    );
}

#[test]
fn yanked_files_keep_their_reason_in_both_forms() {
    let json = parse_simple_json(&fixture("simple-pluggy.json")).unwrap();
    let html = parse_simple_html(&fixture("simple-pluggy.html")).unwrap();
    let yanked: Vec<_> = json
        .files
        .iter()
        .filter(|file| file.yanked != Yanked::No)
        .collect();
    assert_eq!(yanked.len(), 2);
    assert!(
        matches!(&yanked[0].yanked, Yanked::Yes(Some(reason)) if reason.starts_with("Caused breakage"))
    );
    assert_eq!(
        html.files
            .iter()
            .filter(|file| file.yanked != Yanked::No)
            .count(),
        2
    );
    let six = parse_simple_json(&fixture("simple-six.json")).unwrap();
    assert_eq!(six.files.len(), 48);
    assert!(six.files.iter().any(|file| file.requires_python.is_none()));
}

#[test]
fn the_metadata_file_is_the_one_the_page_names() {
    let text = fixture("idna-3.10-py3-none-any.whl.metadata");
    let page = parse_simple_json(&fixture("simple-idna.json")).unwrap();
    let wheel = page
        .files
        .iter()
        .find(|file| file.filename == "idna-3.10-py3-none-any.whl")
        .unwrap();
    assert_eq!(
        wheel.metadata,
        MetadataFile::Present(Some(Hash::of(text.as_bytes()).to_hex()))
    );
    let metadata = parse_core_metadata(&text).unwrap();
    assert_eq!(metadata.metadata_version, "2.1");
    assert_eq!(
        (metadata.name.as_str(), metadata.version.as_str()),
        ("idna", "3.10")
    );
    assert_eq!(metadata.requires_python.as_deref(), Some(">=3.6"));
    assert_eq!(metadata.requires_dist.len(), 4);
    assert_eq!(metadata.provides_extra, ["all"]);
}

#[test]
fn the_release_page_lists_the_version_files() {
    let release = parse_release_json(&fixture("idna-3.10.json")).unwrap();
    assert_eq!(
        (release.name.as_str(), release.version.as_str()),
        ("idna", "3.10")
    );
    assert_eq!(release.requires_dist[0], "ruff>=0.6.2; extra == \"all\"");
    let page = parse_simple_json(&fixture("simple-idna.json")).unwrap();
    for file in &release.files {
        let listed = page
            .files
            .iter()
            .find(|listed| listed.filename == file.filename)
            .unwrap();
        assert_eq!(listed.sha256.as_deref(), Some(file.sha256.as_str()));
        assert_eq!(listed.url, file.url);
    }
    assert_eq!(release.files.len(), 2);
}

#[test]
fn the_root_lists_names_as_spelled_with_serials() {
    let root = parse_root_json(&fixture("simple-root-cut.json")).unwrap();
    assert_eq!(root.projects.len(), 28);
    assert_eq!(root.projects[1].name, "0-._.-._.-._.-._.-._.-._.-0");
    assert!(
        root.projects
            .iter()
            .all(|project| project.last_serial.is_some())
    );
    assert!(root.last_serial > root.projects[0].last_serial);
}

#[test]
fn a_plan_of_a_real_page_carries_every_file_and_metadata_file() {
    let page = parse_simple_json(&fixture("simple-idna.json")).unwrap();
    let plan = plan_snapshot(
        &[("idna".to_string(), page)],
        agm_src_pypi::DEFAULT_BASE_URL,
    );
    // The names, a simple page, 44 JSON pages, 79 files, 35 metadata files.
    assert_eq!(plan.files.len(), 1 + 1 + 44 + 79 + 35);
    assert!(
        plan.files
            .iter()
            .any(|file| file.path == "pypi.org/pypi/idna/3.10/json")
    );
}

/// Python's rules on what the pages and metadata publish: every version,
/// wheel name, `Requires-Python` and requirement.
#[test]
fn published_versions_names_and_requirements_parse() {
    for page in ["simple-idna.json", "simple-six.json", "simple-pluggy.json"] {
        let page = parse_simple_json(&fixture(page)).unwrap();
        for version in &page.versions {
            version.parse::<Version>().unwrap();
        }
        for file in &page.files {
            if let Some(python) = &file.requires_python {
                python.parse::<Specifiers>().unwrap();
            }
            if std::path::Path::new(&file.filename)
                .extension()
                .is_some_and(|extension| extension == "whl")
            {
                let wheel: WheelName = file.filename.parse().unwrap();
                assert!(
                    page.versions
                        .iter()
                        .any(|version| version.parse::<Version>().unwrap() == wheel.version)
                );
            }
        }
    }
    let metadata = parse_core_metadata(&fixture("idna-3.10-py3-none-any.whl.metadata")).unwrap();
    let release = parse_release_json(&fixture("idna-3.10.json")).unwrap();
    // The JSON API writes them anew: `ruff>=0.6.2; extra == "all"` for the
    // metadata's `ruff >= 0.6.2 ; extra == "all"`. Parsed, they are equal.
    let parsed = |lines: &[String]| -> Vec<Requirement> {
        lines.iter().map(|line| line.parse().unwrap()).collect()
    };
    assert_ne!(metadata.requires_dist, release.requires_dist);
    assert_eq!(
        parsed(&metadata.requires_dist),
        parsed(&release.requires_dist)
    );
    let mut environment = Environment::default();
    for line in &metadata.requires_dist {
        let requirement: Requirement = line.parse().unwrap();
        // Each is for the extra `all` only.
        assert!(!requirement.applies(&environment), "{line}");
    }
    environment.extras.insert("all".to_string());
    for line in &metadata.requires_dist {
        assert!(
            line.parse::<Requirement>().unwrap().applies(&environment),
            "{line}"
        );
    }
    let python: Specifiers = metadata.requires_python.unwrap().parse().unwrap();
    assert!(python.contains(&"3.6".parse().unwrap(), None));
    assert!(!python.contains(&"3.5.9".parse().unwrap(), None));
}
