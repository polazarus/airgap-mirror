//! The pages a site serves (H7, DESIGN §7.2, decision 60): each project's
//! simple page cut to the files the site holds, in PEP 691 JSON and in
//! HTML (PEP 503, 592, 629, 658 and 714), the root listing the projects
//! served, and a version's JSON API page cut the same way. They are
//! written from the parsed page, so what `agm` does not read is not
//! served; every form is deterministic.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde_json::{Map, Value, json};

use crate::lock::file_version;
use crate::marker::Environment;
use crate::name::normalize_name;
use crate::requirement::{Requirement, VersionOrUrl};
use crate::simple::{MetadataFile, SimpleFile, SimplePage, Yanked};
use crate::version::Version;

/// The API version the derived pages declare (PEP 629, PEP 700): sizes
/// and `versions` are written, project status and serials are not.
const API_VERSION: &str = "1.1";

/// `page` of `project` cut to the files `keep` keeps: `keep` gives
/// `None` to leave a file out, `Some(metadata)` to keep it, its `.metadata`
/// file listed only when `metadata`. `versions` keeps the versions of the
/// files kept; a file whose version its name does not give keeps none.
#[must_use]
pub fn filter_page(
    page: &SimplePage,
    project: &str,
    mut keep: impl FnMut(&SimpleFile) -> Option<bool>,
) -> SimplePage {
    let mut files = Vec::new();
    let mut versions = BTreeSet::new();
    for file in &page.files {
        let Some(metadata) = keep(file) else {
            continue;
        };
        let mut file = file.clone();
        if !metadata {
            file.metadata = MetadataFile::Absent;
        }
        versions.extend(file_version(&file.filename, project));
        files.push(file);
    }
    let versions = page
        .versions
        .iter()
        .filter(|version| {
            version
                .parse::<Version>()
                .is_ok_and(|version| versions.contains(&version))
        })
        .cloned()
        .collect();
    SimplePage {
        name: Some(project.to_string()),
        api_minor: 1,
        last_serial: None,
        status: None,
        versions,
        files,
    }
}

/// `pages`, each project's cut page by its normalized name, without
/// every file one of whose required dependencies no file left meets,
/// repeated until nothing changes (I17, protocol §7.1.1), as the cargo
/// index drops a version whose dependency is a hole: a client then
/// resolves around the hole to another version instead of failing to
/// install. `requires` gives the requirements of a file by its URL; a file
/// it does not name has none known, and stays.
///
/// A requirement counts when it applies with no extra asked for, whatever
/// the platform and Python (markers on them hold for some client, and a
/// universal lock needs them all), on a project of `pages`, by version
/// specifiers. One only an extra asks for, one on a project `pages` does
/// not hold (the snapshot never carried it) and a URL do not. `versions`
/// keeps the versions of the files kept. Returns each project's versions
/// left out, as `(project, version)`.
pub fn drop_unmet(
    pages: &mut BTreeMap<String, SimplePage>,
    requires: &BTreeMap<String, Vec<Requirement>>,
) -> BTreeSet<(String, Version)> {
    let anywhere = Environment::default();
    // Each file's counted requirements, by project and version clause.
    let counted: BTreeMap<&str, Vec<(String, &crate::specifier::Specifiers)>> = requires
        .iter()
        .map(|(url, list)| {
            let list = list
                .iter()
                .filter(|requirement| requirement.applies(&anywhere))
                .filter_map(|requirement| match &requirement.version_or_url {
                    VersionOrUrl::Specifiers(specifiers) => normalize_name(&requirement.name)
                        .ok()
                        .filter(|name| pages.contains_key(name))
                        .map(|name| (name, specifiers)),
                    VersionOrUrl::Url(_) => None,
                })
                .collect();
            (url.as_str(), list)
        })
        .collect();
    let before = page_versions(pages);
    loop {
        let kept = page_versions(pages);
        let met = |file: &SimpleFile| {
            counted.get(file.url.as_str()).is_none_or(|list| {
                list.iter().all(|(name, specifiers)| {
                    !specifiers
                        .filter(kept.get(name).into_iter().flatten())
                        .is_empty()
                })
            })
        };
        let mut changed = false;
        for page in pages.values_mut() {
            let count = page.files.len();
            page.files.retain(&met);
            changed |= page.files.len() != count;
        }
        if !changed {
            break;
        }
    }
    let after = page_versions(pages);
    let mut gone = BTreeSet::new();
    for (project, page) in pages.iter_mut() {
        let kept = &after[project];
        page.versions.retain(|version| {
            version
                .parse::<Version>()
                .map_or(true, |version| kept.contains(&version))
        });
        for version in before[project].difference(kept) {
            gone.insert((project.clone(), version.clone()));
        }
    }
    gone
}

/// The versions of each page's files.
fn page_versions(pages: &BTreeMap<String, SimplePage>) -> BTreeMap<String, BTreeSet<Version>> {
    pages
        .iter()
        .map(|(project, page)| {
            let versions = page
                .files
                .iter()
                .filter_map(|file| file_version(&file.filename, project))
                .collect();
            (project.clone(), versions)
        })
        .collect()
}

/// The PEP 691 JSON form of `page`, the page of `project`.
#[must_use]
pub fn page_json(page: &SimplePage, project: &str) -> Vec<u8> {
    let files: Vec<Value> = page.files.iter().map(file_json).collect();
    let document = json!({
        "meta": { "api-version": API_VERSION },
        "name": project,
        "versions": page.versions,
        "files": files,
    });
    let mut bytes = serde_json::to_vec(&document).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

/// One file of [`page_json`].
fn file_json(file: &SimpleFile) -> Value {
    let mut object = Map::new();
    object.insert("filename".into(), file.filename.clone().into());
    object.insert("url".into(), file.url.clone().into());
    let mut hashes = Map::new();
    if let Some(sha256) = &file.sha256 {
        hashes.insert("sha256".into(), sha256.clone().into());
    }
    object.insert("hashes".into(), hashes.into());
    if let Some(python) = &file.requires_python {
        object.insert("requires-python".into(), python.clone().into());
    }
    if let Some(size) = file.size {
        object.insert("size".into(), size.into());
    }
    if let Some(time) = file.upload_time {
        object.insert("upload-time".into(), time.to_string().into());
    }
    let yanked = match &file.yanked {
        Yanked::No => Value::Bool(false),
        Yanked::Yes(None) => Value::Bool(true),
        Yanked::Yes(Some(reason)) => reason.clone().into(),
    };
    object.insert("yanked".into(), yanked);
    let metadata = match &file.metadata {
        MetadataFile::Absent => Value::Bool(false),
        MetadataFile::Present(None) => Value::Bool(true),
        MetadataFile::Present(Some(sha256)) => json!({ "sha256": sha256 }),
    };
    // PEP 714: the new key, and the old one older clients read.
    object.insert("core-metadata".into(), metadata.clone());
    object.insert("dist-info-metadata".into(), metadata);
    object.into()
}

/// The HTML form of `page`, the page of `project` (PEP 503).
#[must_use]
pub fn page_html(page: &SimplePage, project: &str) -> Vec<u8> {
    let name = escape(project);
    let mut html = format!(
        "<!DOCTYPE html>\n<html>\n  <head>\n    \
         <meta name=\"pypi:repository-version\" content=\"{API_VERSION}\">\n    \
         <title>Links for {name}</title>\n  </head>\n  <body>\n    \
         <h1>Links for {name}</h1>\n"
    );
    for file in &page.files {
        let mut href = file.url.clone();
        if let Some(sha256) = &file.sha256 {
            let _ = write!(href, "#sha256={sha256}");
        }
        let _ = write!(html, "    <a href=\"{}\"", escape(&href));
        if let Some(python) = &file.requires_python {
            let _ = write!(html, " data-requires-python=\"{}\"", escape(python));
        }
        if let Yanked::Yes(reason) = &file.yanked {
            let reason = reason.as_deref().unwrap_or_default();
            let _ = write!(html, " data-yanked=\"{}\"", escape(reason));
        }
        if let MetadataFile::Present(sha256) = &file.metadata {
            let value = sha256
                .as_ref()
                .map_or_else(|| "true".to_string(), |sha256| format!("sha256={sha256}"));
            let _ = write!(
                html,
                " data-dist-info-metadata=\"{value}\" data-core-metadata=\"{value}\""
            );
        }
        let _ = writeln!(html, ">{}</a><br />", escape(&file.filename));
    }
    html.push_str("  </body>\n</html>\n");
    html.into_bytes()
}

/// The PEP 691 JSON form of the root listing `projects`, normalized names.
#[must_use]
pub fn root_json(projects: &[String]) -> Vec<u8> {
    let projects: Vec<Value> = projects
        .iter()
        .map(|name| json!({ "name": name }))
        .collect();
    let document = json!({
        "meta": { "api-version": API_VERSION },
        "projects": projects,
    });
    let mut bytes = serde_json::to_vec(&document).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

/// The HTML form of the root listing `projects` (PEP 503).
#[must_use]
pub fn root_html(projects: &[String]) -> Vec<u8> {
    let mut html = format!(
        "<!DOCTYPE html>\n<html>\n  <head>\n    \
         <meta name=\"pypi:repository-version\" content=\"{API_VERSION}\">\n    \
         <title>Simple index</title>\n  </head>\n  <body>\n"
    );
    for name in projects {
        let name = escape(name);
        let _ = writeln!(html, "    <a href=\"/simple/{name}/\">{name}</a><br />");
    }
    html.push_str("  </body>\n</html>\n");
    html.into_bytes()
}

/// A version's JSON API page (`/pypi/<p>/<v>/json`) with its `urls` cut
/// to those `keep` keeps; every other key as upstream wrote it.
///
/// # Errors
/// Returns why the page is not a JSON object with a `urls` array of
/// objects with a `url` string.
pub fn filter_release_json(text: &str, keep: impl Fn(&str) -> bool) -> Result<Vec<u8>, String> {
    let mut document: Value =
        serde_json::from_str(text).map_err(|error| format!("not JSON: {error}"))?;
    let urls = document
        .get_mut("urls")
        .and_then(Value::as_array_mut)
        .ok_or("no `urls` array")?;
    let mut kept = Vec::with_capacity(urls.len());
    for file in urls.drain(..) {
        let url = file
            .get("url")
            .and_then(Value::as_str)
            .ok_or("a file of `urls` has no `url`")?;
        if keep(url) {
            kept.push(file);
        }
    }
    *urls = kept;
    let mut bytes = serde_json::to_vec(&document).map_err(|error| error.to_string())?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// `text` with `&`, `<`, `>` and `"` escaped, for HTML text and
/// attributes.
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            other => escaped.push(other),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::html::parse_simple_html;
    use crate::simple::parse_simple_json;

    /// I17: `app` 2.0 needs `lib>=2`, whose only file is a hole; `app` 1.0
    /// needs `lib<2`, kept. `top` needs any `app`, so it stays; `tool`
    /// needs `lib>=2` only on Windows, which counts too; `extra` needs
    /// `lib>=2` only with an extra, and `ext` a project the snapshot never
    /// carried: both stay. The pages left say so in `versions` too.
    #[test]
    fn a_file_whose_dependency_is_a_hole_goes_with_what_needs_it() {
        let page = |project: &str, versions: &[&str]| SimplePage {
            name: Some(project.to_string()),
            api_minor: 1,
            last_serial: None,
            status: None,
            versions: versions.iter().map(|v| (*v).to_string()).collect(),
            files: versions
                .iter()
                .map(|v| {
                    file(
                        &format!("{project}-{v}-py3-none-any.whl"),
                        Yanked::No,
                        MetadataFile::Absent,
                    )
                })
                .collect(),
        };
        let url = |project: &str, version: &str| {
            format!(
                "https://files.pythonhosted.org/packages/aa/{project}-{version}-py3-none-any.whl"
            )
        };
        let mut lib = page("lib", &["1.0", "2.0"]);
        lib.files
            .retain(|file| file.filename.starts_with("lib-1.0"));
        let mut pages = BTreeMap::from([
            ("lib".to_string(), lib),
            ("app".to_string(), page("app", &["1.0", "2.0"])),
            ("top".to_string(), page("top", &["1.0"])),
            ("tool".to_string(), page("tool", &["1.0"])),
            ("extra".to_string(), page("extra", &["1.0"])),
        ]);
        let requires = |list: &[&str]| -> Vec<Requirement> {
            list.iter().map(|text| text.parse().unwrap()).collect()
        };
        let needs = BTreeMap::from([
            (url("app", "1.0"), requires(&["lib<2"])),
            (url("app", "2.0"), requires(&["LIB>=2"])),
            (url("top", "1.0"), requires(&["app"])),
            (
                url("tool", "1.0"),
                requires(&["lib>=2; sys_platform == 'win32'"]),
            ),
            (
                url("extra", "1.0"),
                requires(&["lib>=2; extra == 'fast'", "ext>=1"]),
            ),
        ]);
        let gone = drop_unmet(&mut pages, &needs);
        let gone: Vec<String> = gone
            .iter()
            .map(|(project, version)| format!("{project} {version}"))
            .collect();
        assert_eq!(gone, ["app 2.0", "tool 1.0"]);
        assert_eq!(pages["lib"].versions, ["1.0"]);
        assert_eq!(pages["app"].versions, ["1.0"]);
        assert_eq!(pages["top"].files.len(), 1);
        assert_eq!(pages["extra"].files.len(), 1);
        assert!(pages["tool"].files.is_empty() && pages["tool"].versions.is_empty());

        // Without app 1.0, top goes too: the drop is repeated.
        pages.get_mut("app").unwrap().files.clear();
        let gone = drop_unmet(&mut pages, &needs);
        assert!(gone.contains(&("top".to_string(), "1.0".parse().unwrap())));
    }

    fn file(filename: &str, yanked: Yanked, metadata: MetadataFile) -> SimpleFile {
        SimpleFile {
            filename: filename.to_string(),
            url: format!("https://files.pythonhosted.org/packages/aa/{filename}"),
            sha256: Some("ab".repeat(32)),
            requires_python: Some(">=3.8, <4".to_string()),
            size: Some(10),
            upload_time: Some("2024-09-15T18:07:39.051534Z".parse().unwrap()),
            yanked,
            metadata,
        }
    }

    fn page() -> SimplePage {
        SimplePage {
            name: Some("demo".to_string()),
            api_minor: 4,
            last_serial: Some(7),
            status: None,
            versions: ["1.0", "1.1", "2.0"].map(str::to_string).to_vec(),
            files: vec![
                file("demo-1.0.tar.gz", Yanked::No, MetadataFile::Absent),
                file(
                    "demo-1.1-py3-none-any.whl",
                    Yanked::Yes(Some("broken \"<x>\"".to_string())),
                    MetadataFile::Present(Some("cd".repeat(32))),
                ),
                file(
                    "demo-2.0-py3-none-any.whl",
                    Yanked::No,
                    MetadataFile::Present(None),
                ),
            ],
        }
    }

    /// Keep 1.0's sdist and 1.1's wheel without its metadata file.
    fn cut() -> SimplePage {
        filter_page(&page(), "demo", |file| match file.filename.as_str() {
            "demo-1.0.tar.gz" => Some(true),
            "demo-1.1-py3-none-any.whl" => Some(false),
            _ => None,
        })
    }

    #[test]
    fn a_page_is_cut_to_the_files_kept_and_their_versions() {
        let cut = cut();
        assert_eq!(cut.versions, ["1.0", "1.1"]);
        assert_eq!(cut.files.len(), 2);
        assert_eq!(cut.files[1].metadata, MetadataFile::Absent);
        assert_eq!(cut.last_serial, None);
    }

    #[test]
    fn both_forms_read_back_as_the_cut_page() {
        let cut = cut();
        let json = String::from_utf8(page_json(&cut, "demo")).unwrap();
        assert_eq!(parse_simple_json(&json).unwrap(), cut);
        let html = String::from_utf8(page_html(&cut, "demo")).unwrap();
        let read = parse_simple_html(&html).unwrap();
        assert_eq!(read.files.len(), 2);
        for (read, cut) in read.files.iter().zip(&cut.files) {
            assert_eq!(
                (&read.url, &read.sha256, &read.requires_python, &read.yanked),
                (&cut.url, &cut.sha256, &cut.requires_python, &cut.yanked)
            );
        }
        assert!(html.contains("data-yanked=\"broken &quot;&lt;x&gt;&quot;\""));
        assert!(html.contains("data-requires-python=\"&gt;=3.8, &lt;4\""));
        let whole = page_html(&page(), "demo");
        let whole = String::from_utf8(whole).unwrap();
        assert_eq!(
            parse_simple_html(&whole).unwrap().files[2].metadata,
            MetadataFile::Present(None)
        );
    }

    #[test]
    fn the_json_form_is_this_text() {
        let cut = filter_page(&page(), "demo", |file| {
            (file.filename == "demo-1.0.tar.gz").then_some(false)
        });
        let hash = "ab".repeat(32);
        assert_eq!(
            String::from_utf8(page_json(&cut, "demo")).unwrap(),
            format!(
                "{{\"files\":[{{\"core-metadata\":false,\"dist-info-metadata\":false,\
                 \"filename\":\"demo-1.0.tar.gz\",\"hashes\":{{\"sha256\":\"{hash}\"}},\
                 \"requires-python\":\">=3.8, <4\",\"size\":10,\
                 \"upload-time\":\"2024-09-15T18:07:39.051534Z\",\
                 \"url\":\"https://files.pythonhosted.org/packages/aa/demo-1.0.tar.gz\",\
                 \"yanked\":false}}],\"meta\":{{\"api-version\":\"1.1\"}},\
                 \"name\":\"demo\",\"versions\":[\"1.0\"]}}\n"
            )
        );
    }

    #[test]
    fn the_root_lists_the_projects_in_both_forms() {
        let projects = ["demo".to_string(), "six".to_string()];
        assert_eq!(
            root_json(&projects),
            b"{\"meta\":{\"api-version\":\"1.1\"},\"projects\":[{\"name\":\"demo\"},{\"name\":\"six\"}]}\n"
        );
        let html = String::from_utf8(root_html(&projects)).unwrap();
        assert!(html.contains("<a href=\"/simple/six/\">six</a><br />"));
    }

    #[test]
    fn a_release_page_keeps_its_keys_and_the_urls_kept() {
        let text = r#"{"info":{"name":"demo","requires_dist":null},"last_serial":3,
            "urls":[{"url":"https://x/a.whl","size":1},{"url":"https://x/b.whl"}],
            "vulnerabilities":[]}"#;
        let cut = filter_release_json(text, |url| url.ends_with("a.whl")).unwrap();
        assert_eq!(
            String::from_utf8(cut).unwrap(),
            "{\"info\":{\"name\":\"demo\",\"requires_dist\":null},\"last_serial\":3,\
             \"urls\":[{\"size\":1,\"url\":\"https://x/a.whl\"}],\"vulnerabilities\":[]}\n"
        );
        assert!(filter_release_json("{}", |_| true).is_err());
        assert!(filter_release_json(r#"{"urls":[{}]}"#, |_| true).is_err());
    }
}
