//! The simple API in JSON (PEP 691, PEP 700, PEP 714, PEP 792): a
//! project's page and the root (`docs/refs/pypi.md` §2).

use jiff::Timestamp;

use crate::{Error, api_minor, checked_sha256, non_empty, read_json};

/// Whether a file is yanked (PEP 592).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Yanked {
    /// It is not.
    No,
    /// It is, with the reason its project gave, if any.
    Yes(Option<String>),
}

/// The core metadata file of a distribution file, `<url>.metadata` (PEP
/// 658, PEP 714).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MetadataFile {
    /// There is none: every sdist, and some old wheels.
    Absent,
    /// There is one, with its SHA-256 when the page gives it.
    Present(Option<String>),
}

/// A project's status (PEP 792): `active`, `archived`, `quarantined` or
/// `deprecated` as of API version 1.4, kept as written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectStatus {
    /// The status.
    pub status: String,
    /// Why, when the index says.
    pub reason: Option<String>,
}

/// One distribution file of a simple page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimpleFile {
    /// The file's name, e.g. `idna-3.10-py3-none-any.whl`.
    pub filename: String,
    /// The URL the file is fetched from, without a `#` fragment.
    pub url: String,
    /// The SHA-256 of the file, as 64 lowercase hex characters, when the
    /// page gives one.
    pub sha256: Option<String>,
    /// Its Python requirement (`requires-python`), as written.
    pub requires_python: Option<String>,
    /// Its byte length (PEP 700): always in JSON from API 1.1 on, never in
    /// HTML.
    pub size: Option<u64>,
    /// When it was uploaded (PEP 700), when the page says.
    pub upload_time: Option<Timestamp>,
    /// Whether it is yanked.
    pub yanked: Yanked,
    /// Its core metadata file.
    pub metadata: MetadataFile,
}

/// A project's simple page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimplePage {
    /// The project's normalized name; HTML does not give it.
    pub name: Option<String>,
    /// The minor version of the API, the major being 1 (PEP 629).
    pub api_minor: u32,
    /// The index's serial for this project, when given.
    pub last_serial: Option<u64>,
    /// The project's status (PEP 792), when given.
    pub status: Option<ProjectStatus>,
    /// Every version of the project, files or not (PEP 700): JSON from
    /// API 1.1 on; empty from HTML.
    pub versions: Vec<String>,
    /// The files, in the page's order.
    pub files: Vec<SimpleFile>,
}

/// A value that is either `false`/`true` or something else.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum FlagOr<T> {
    Flag(bool),
    Value(T),
}

/// A `hashes` object, of which only `sha256` is read.
#[derive(serde::Deserialize)]
struct Hashes {
    #[serde(default)]
    sha256: Option<String>,
}

/// The `meta` object of a page.
#[derive(serde::Deserialize)]
struct Meta {
    #[serde(rename = "api-version")]
    api_version: String,
    #[serde(rename = "_last-serial", default)]
    last_serial: Option<u64>,
}

#[derive(serde::Deserialize)]
struct FileIn {
    filename: String,
    url: String,
    hashes: Hashes,
    #[serde(rename = "requires-python", default)]
    requires_python: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(rename = "upload-time", default)]
    upload_time: Option<String>,
    #[serde(default)]
    yanked: Option<FlagOr<String>>,
    #[serde(rename = "core-metadata", default)]
    core_metadata: Option<FlagOr<Hashes>>,
    #[serde(rename = "data-dist-info-metadata", default)]
    dist_info_metadata: Option<FlagOr<Hashes>>,
}

#[derive(serde::Deserialize)]
struct StatusIn {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

/// Parse a PEP 691 JSON simple page.
///
/// `meta.api-version` must be `1.<minor>`; `name` and `files` are
/// required, and from API 1.1 on `versions` and each file's `size` (PEP
/// 700). A file's `hashes.sha256`, when present, must be 64 lowercase hex
/// characters, and `upload-time` an RFC 3339 time. `core-metadata` is read,
/// or its old name `data-dist-info-metadata` without it. `project-status`
/// without a `status` is `active` (PEP 792). Every other key is skipped.
///
/// # Errors
/// Returns [`Error::Json`] when the text is not JSON, not an object, or a
/// key read is missing, repeated or of the wrong type; [`Error::Field`]
/// for a bad value; [`Error::MissingField`] for `versions` or `size`
/// missing from API 1.1 on.
pub fn parse_simple_json(text: &str) -> Result<SimplePage, Error> {
    #[derive(serde::Deserialize)]
    struct Page {
        meta: Meta,
        name: String,
        files: Vec<FileIn>,
        #[serde(default)]
        versions: Option<Vec<String>>,
        #[serde(rename = "project-status", default)]
        status: Option<StatusIn>,
    }
    let page: Page = read_json(text)?;
    let api_minor = api_minor(&page.meta.api_version, "meta.api-version")?;
    let versions = match page.versions {
        Some(versions) => versions,
        None if api_minor >= 1 => return Err(Error::missing("versions")),
        None => Vec::new(),
    };
    let mut files = Vec::with_capacity(page.files.len());
    for (position, file) in page.files.into_iter().enumerate() {
        files.push(simple_file(file, &format!("files[{position}]"), api_minor)?);
    }
    let status = page.status.map(|status| ProjectStatus {
        status: status.status.unwrap_or_else(|| "active".to_string()),
        reason: status.reason,
    });
    Ok(SimplePage {
        name: Some(non_empty(&page.name, "name")?),
        api_minor,
        last_serial: page.meta.last_serial,
        status,
        versions,
        files,
    })
}

/// One file of a JSON page, checked.
fn simple_file(file: FileIn, parent: &str, api_minor: u32) -> Result<SimpleFile, Error> {
    let sha256 = match file.hashes.sha256 {
        Some(hash) => Some(checked_sha256(&hash, &format!("{parent}.hashes.sha256"))?),
        None => None,
    };
    if file.size.is_none() && api_minor >= 1 {
        return Err(Error::missing(format!("{parent}.size")));
    }
    let upload_time = match file.upload_time {
        Some(time) => Some(time.parse::<Timestamp>().map_err(|_| {
            Error::wrong(format!("{parent}.upload-time"), "expected an RFC 3339 time")
        })?),
        None => None,
    };
    let yanked = match file.yanked {
        None | Some(FlagOr::Flag(false)) => Yanked::No,
        Some(FlagOr::Flag(true)) => Yanked::Yes(None),
        Some(FlagOr::Value(reason)) => Yanked::Yes(Some(reason)),
    };
    let metadata = match file.core_metadata.or(file.dist_info_metadata) {
        None | Some(FlagOr::Flag(false)) => MetadataFile::Absent,
        Some(FlagOr::Flag(true)) => MetadataFile::Present(None),
        Some(FlagOr::Value(hashes)) => MetadataFile::Present(match hashes.sha256 {
            Some(hash) => Some(checked_sha256(
                &hash,
                &format!("{parent}.core-metadata.sha256"),
            )?),
            None => None,
        }),
    };
    Ok(SimpleFile {
        filename: non_empty(&file.filename, &format!("{parent}.filename"))?,
        url: non_empty(&file.url, &format!("{parent}.url"))?,
        sha256,
        requires_python: file.requires_python,
        size: file.size,
        upload_time,
        yanked,
        metadata,
    })
}

/// One project of the root page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootProject {
    /// The project's name as its owner spelled it: not always normalized,
    /// not always a valid PEP 508 name (`docs/refs/pypi.md` §2).
    pub name: String,
    /// The index's serial when the project last changed.
    pub last_serial: Option<u64>,
}

/// The root of the simple API: every project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootPage {
    /// The index's serial.
    pub last_serial: Option<u64>,
    /// The projects, in the page's order.
    pub projects: Vec<RootProject>,
}

/// Parse the JSON root of the simple API, `/simple/`.
///
/// # Errors
/// Returns [`Error::Json`] as [`parse_simple_json`] does, and
/// [`Error::Field`] for a bad API version or an empty name.
pub fn parse_root_json(text: &str) -> Result<RootPage, Error> {
    #[derive(serde::Deserialize)]
    struct Page {
        meta: Meta,
        projects: Vec<ProjectIn>,
    }
    #[derive(serde::Deserialize)]
    struct ProjectIn {
        name: String,
        #[serde(rename = "_last-serial", default)]
        last_serial: Option<u64>,
    }
    let page: Page = read_json(text)?;
    api_minor(&page.meta.api_version, "meta.api-version")?;
    let projects = page
        .projects
        .into_iter()
        .enumerate()
        .map(|(position, project)| {
            Ok(RootProject {
                name: non_empty(&project.name, &format!("projects[{position}].name"))?,
                last_serial: project.last_serial,
            })
        })
        .collect::<Result<_, Error>>()?;
    Ok(RootPage {
        last_serial: page.meta.last_serial,
        projects,
    })
}

#[cfg(test)]
mod tests {
    use agm_core::store::Hash;

    use super::*;

    fn hash(tag: &str) -> String {
        Hash::of(tag.as_bytes()).to_hex()
    }

    /// A page of API version `version` with one file, `extra` added to it.
    fn page(version: &str, extra: &str) -> String {
        format!(
            concat!(
                "{{\"meta\":{{\"api-version\":\"{version}\"}},\"name\":\"demo\",\"versions\":[\"1.0\"],",
                "\"files\":[{{\"filename\":\"demo-1.0.tar.gz\",",
                "\"url\":\"https://files.pythonhosted.org/packages/aa/demo-1.0.tar.gz\",",
                "\"hashes\":{{\"sha256\":\"{sha}\",\"md5\":\"x\"}}{extra}}}]}}"
            ),
            version = version,
            sha = hash("demo"),
            extra = extra,
        )
    }

    fn json_error<T: std::fmt::Debug>(result: Result<T, Error>) -> String {
        match result {
            Err(Error::Json(error)) => error,
            other => panic!("expected a JSON error, got {other:?}"),
        }
    }

    #[test]
    fn a_page_gives_every_field_a_served_page_keeps() {
        let extra = format!(
            concat!(
                ",\"size\":12,\"upload-time\":\"2026-12-10T23:00:32.737868Z\",",
                "\"requires-python\":\">=3.10\",\"yanked\":\"broken\",",
                "\"core-metadata\":{{\"sha256\":\"{}\"}}"
            ),
            hash("m")
        );
        let text = page("1.4", &extra);
        let page = parse_simple_json(&text).expect("the page parses");
        let file = &page.files[0];
        assert_eq!(page.api_minor, 4);
        assert_eq!(page.versions, ["1.0"]);
        assert_eq!(file.size, Some(12));
        assert_eq!(
            file.upload_time,
            Some("2026-12-10T23:00:32.737868Z".parse().unwrap())
        );
        assert_eq!(file.requires_python.as_deref(), Some(">=3.10"));
        assert_eq!(file.yanked, Yanked::Yes(Some("broken".to_string())));
        assert_eq!(file.metadata, MetadataFile::Present(Some(hash("m"))));
    }

    #[test]
    fn yanks_and_metadata_files_take_both_forms() {
        let read =
            |extra: &str| parse_simple_json(&page("1.0", extra)).map(|page| page.files[0].clone());
        let file = read("").unwrap();
        assert_eq!(
            (file.yanked, file.metadata),
            (Yanked::No, MetadataFile::Absent)
        );
        let file = read(",\"yanked\":true,\"data-dist-info-metadata\":true").unwrap();
        assert_eq!(
            (file.yanked, file.metadata),
            (Yanked::Yes(None), MetadataFile::Present(None))
        );
        // The new name wins over the old one.
        let file = read(",\"core-metadata\":false,\"data-dist-info-metadata\":true").unwrap();
        assert_eq!(file.metadata, MetadataFile::Absent);
        assert!(json_error(read(",\"yanked\":7")).contains("did not match any variant"));
        assert!(matches!(
            read(",\"core-metadata\":{\"sha256\":\"ABC\"}"),
            Err(Error::Field { field, .. }) if field == "files[0].core-metadata.sha256"
        ));
        assert!(matches!(
            read(",\"upload-time\":\"yesterday\""),
            Err(Error::Field { field, .. }) if field == "files[0].upload-time"
        ));
    }

    #[test]
    fn api_1_1_requires_versions_and_sizes() {
        assert_eq!(
            parse_simple_json(&page("1.1", "")),
            Err(Error::missing("files[0].size"))
        );
        assert!(parse_simple_json(&page("1.0", "")).is_ok());
        let without = page("1.1", ",\"size\":1").replace(",\"versions\":[\"1.0\"]", "");
        assert_eq!(parse_simple_json(&without), Err(Error::missing("versions")));
        assert!(matches!(
            parse_simple_json(&page("2.0", "")),
            Err(Error::Field { field, .. }) if field == "meta.api-version"
        ));
    }

    #[test]
    fn a_project_status_without_a_status_is_active() {
        let text = page("1.4", ",\"size\":1").replacen(
            "\"name\"",
            "\"project-status\":{\"reason\":\"why\"},\"name\"",
            1,
        );
        let status = parse_simple_json(&text).unwrap().status.unwrap();
        assert_eq!(status.status, "active");
        assert_eq!(status.reason.as_deref(), Some("why"));
    }

    #[test]
    fn bad_hashes_names_and_shapes_are_refused() {
        let good = hash("x");
        for bad in [good.to_uppercase(), good[..63].to_string(), "z".repeat(64)] {
            let text = page("1.0", "").replace(&hash("demo"), &bad);
            assert!(
                matches!(
                    parse_simple_json(&text),
                    Err(Error::Field { field, what })
                        if field == "files[0].hashes.sha256"
                            && what == "expected 64 lowercase hex characters"
                ),
                "{bad}"
            );
        }
        let text = page("1.0", "").replace(
            "\"url\":\"https://files.pythonhosted.org/packages/aa/demo-1.0.tar.gz\"",
            "\"url\":\"\"",
        );
        assert!(matches!(
            parse_simple_json(&text),
            Err(Error::Field { field, .. }) if field == "files[0].url"
        ));
        assert_eq!(
            json_error(parse_simple_json("[]")),
            "expected a JSON object"
        );
        assert!(json_error(parse_simple_json("{\"files\":[]}")).contains("missing field `meta`"));
        let twice = page("1.0", ",\"size\":1,\"size\":2");
        assert!(json_error(parse_simple_json(&twice)).contains("duplicate field `size`"));
    }

    /// Keys this crate does not read are skipped, whatever they hold.
    #[test]
    fn unknown_keys_are_skipped_floats_included() {
        let text = page("1.4", ",\"size\":1,\"score\":0.5,\"provenance\":null").replacen(
            "\"name\"",
            "\"future\":[1.5,{}],\"name\"",
            1,
        );
        assert!(parse_simple_json(&text).is_ok());
    }

    #[test]
    fn the_root_gives_names_and_serials() {
        let text = "{\"meta\":{\"_last-serial\":9,\"api-version\":\"1.4\"},\"projects\":[{\"_last-serial\":3,\"name\":\"Demo_X\"}]}";
        let root = parse_root_json(text).unwrap();
        assert_eq!(root.last_serial, Some(9));
        assert_eq!(
            root.projects,
            [RootProject {
                name: "Demo_X".to_string(),
                last_serial: Some(3)
            }]
        );
        let empty = text.replace("Demo_X", "");
        assert!(matches!(parse_root_json(&empty), Err(Error::Field { .. })));
    }
}
