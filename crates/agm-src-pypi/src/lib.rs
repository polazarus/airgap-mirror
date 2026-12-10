//! `PyPI` source: simple and JSON pages to a snapshot plan (DESIGN §7.2,
//! §7.3; protocol §3.3).
//!
//! A `PyPI` project has two raw index pages. The simple page lists every
//! distribution file of the project, as PEP 691 JSON
//! ([`parse_simple_json`]) or as PEP 503 HTML ([`parse_simple_html`]);
//! both forms give a [`SimpleIndex`]. The JSON API page carries the
//! project's releases, which [`parse_project_json`] reads into a
//! [`JsonProject`].
//!
//! [`plan_snapshot`] turns those pages into the raw files a snapshot of a
//! `PyPI` repository carries (protocol §3.3): the JSON page and the simple
//! page of every project, `pypi.org/.agm-names`, and every distribution
//! file, below the host its URL names.
//!
//! A snapshot path starts with the host the file is served from, because
//! the top level of a snapshot tree is the host name. There is no network
//! code here: fetching is the caller's part.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use agm_core::cjson;
use agm_core::store::Hash;

/// The name of the public name list, at the top of the `PyPI` host
/// (protocol §3.3).
const NAMES_FILE: &str = ".agm-names";

/// The base URL of the `PyPI` pages, when the caller has no override.
pub const DEFAULT_BASE_URL: &str = "https://pypi.org";

// ---------------------------------------------------------------------------
// errors
// ---------------------------------------------------------------------------

/// An error in a `PyPI` simple or JSON page, or in an anchor of a simple
/// page.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// The text is not valid JSON.
    Json(cjson::Error),
    /// A JSON document is not a JSON object.
    NotAnObject,
    /// A field this format defines is absent.
    MissingField {
        /// The field's path, e.g. `files[0].filename`.
        field: String,
    },
    /// A field this format defines has the wrong type or value.
    Field {
        /// The field's path, e.g. `files[0].url`.
        field: String,
        /// What is wrong with it.
        what: &'static str,
    },
    /// An HTML tag or anchor is not well-formed.
    Html {
        /// The byte offset where the element starts.
        at: usize,
        /// What is wrong with it.
        what: &'static str,
    },
}

impl Error {
    /// A missing required field.
    fn missing(field: impl Into<String>) -> Self {
        Error::MissingField {
            field: field.into(),
        }
    }

    /// A field with the wrong type or value.
    fn wrong(field: impl Into<String>, what: &'static str) -> Self {
        Error::Field {
            field: field.into(),
            what,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Json(error) => write!(f, "invalid JSON: {error}"),
            Error::NotAnObject => write!(f, "expected a JSON object"),
            Error::MissingField { field } => write!(f, "missing {field:?}"),
            Error::Field { field, what } => write!(f, "{field:?}: {what}"),
            Error::Html { at, what } => write!(f, "HTML at byte {at}: {what}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Json(error) => Some(error),
            Error::NotAnObject
            | Error::MissingField { .. }
            | Error::Field { .. }
            | Error::Html { .. } => None,
        }
    }
}

/// A required string that may not be empty.
fn non_empty(value: &str, field: &str) -> Result<String, Error> {
    if value.is_empty() {
        return Err(Error::wrong(field, "expected a non-empty string"));
    }
    Ok(value.to_string())
}

/// A hash that is present, checked: 64 lowercase hex characters.
fn checked_sha256(hash: &str, field: &str) -> Result<String, Error> {
    if Hash::from_hex(hash).is_err() {
        return Err(Error::wrong(field, "expected 64 lowercase hex characters"));
    }
    Ok(hash.to_string())
}

// ---------------------------------------------------------------------------
// simple index
// ---------------------------------------------------------------------------

/// One distribution file of a simple page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimpleFile {
    /// The file's name, e.g. `demo-1.0.0-py3-none-any.whl`.
    pub filename: String,
    /// The URL the file is fetched from, without a `#` fragment.
    pub url: String,
    /// The SHA-256 of the file, as 64 lowercase hex characters, when the
    /// page gives one.
    pub sha256: Option<String>,
}

/// The distribution files a project's simple page lists (PEP 503, PEP
/// 691).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimpleIndex {
    /// The files, in the page's order.
    pub files: Vec<SimpleFile>,
}

/// Parse a PEP 691 JSON simple page.
///
/// Every entry of `files` becomes a [`SimpleFile`]: `filename` and `url`
/// are required and may not be empty, and a `hashes.sha256` that is
/// present must be 64 lowercase hex characters. The other fields and
/// other hashes the page carries (`yanked`, `requires-python`, `md5`,
/// `meta`, …) are ignored.
///
/// # Errors
/// Returns [`Error::Json`] when the text is not JSON, [`Error::NotAnObject`]
/// when it is not an object, [`Error::MissingField`] for an absent
/// `files`, `filename` or `url`, and [`Error::Field`] for one of those
/// with a wrong type, an empty `filename` or `url`, or a bad `sha256`.
pub fn parse_simple_json(text: &str) -> Result<SimpleIndex, Error> {
    let value = cjson::from_cjson(text).map_err(Error::Json)?;
    let object = value.as_object().ok_or(Error::NotAnObject)?;
    let Some(value) = object.get("files") else {
        return Err(Error::missing("files"));
    };
    let entries = value
        .as_array()
        .ok_or_else(|| Error::wrong("files", "expected an array"))?;
    let mut files = Vec::with_capacity(entries.len());
    for (position, value) in entries.iter().enumerate() {
        let parent = format!("files[{position}]");
        let Some(entry) = value.as_object() else {
            return Err(Error::wrong(parent, "expected an object"));
        };
        let string = |field: &str| -> Result<String, Error> {
            let path = format!("{parent}.{field}");
            let Some(value) = entry.get(field) else {
                return Err(Error::missing(path));
            };
            let Some(value) = value.as_str() else {
                return Err(Error::wrong(path, "expected a string"));
            };
            non_empty(value, &path)
        };
        let filename = string("filename")?;
        let url = string("url")?;
        // An absent or null `hashes` is no hash, and so is a `hashes`
        // object without `sha256`.
        let path = format!("{parent}.hashes");
        let sha256 = match entry.get("hashes").filter(|hashes| !hashes.is_null()) {
            None => None,
            Some(value) => {
                let Some(hashes) = value.as_object() else {
                    return Err(Error::wrong(path, "expected an object"));
                };
                let path = format!("{path}.sha256");
                match hashes.get("sha256").filter(|value| !value.is_null()) {
                    None => None,
                    Some(value) => {
                        let Some(text) = value.as_str() else {
                            return Err(Error::wrong(path, "expected a string"));
                        };
                        Some(checked_sha256(text, &path)?)
                    }
                }
            }
        };
        files.push(SimpleFile {
            filename,
            url,
            sha256,
        });
    }
    Ok(SimpleIndex { files })
}

/// Parse a PEP 503 HTML simple page.
///
/// Every anchor with an `href` becomes a [`SimpleFile`]: the anchor's
/// text is the filename, and the URL may carry a `#sha256=…` fragment,
/// which is checked and dropped. Attribute values may be single- or
/// double-quoted, in any case; anchors without an `href` and every other
/// attribute (`data-requires-python`, …) are ignored, as is any other
/// part of the document. HTML entities in the anchor's text are not
/// decoded.
///
/// # Errors
/// Returns [`Error::Html`] for a `<a` that no `>` closes and for an
/// anchor that no `</a>` closes, [`Error::MissingField`] for an anchor
/// with no text, and [`Error::Field`] for an empty `href` or a `sha256`
/// that is not 64 lowercase hex characters.
pub fn parse_simple_html(text: &str) -> Result<SimpleIndex, Error> {
    let mut files = Vec::new();
    let mut cursor = 0;
    while let Some(offset) = find_anchor_start(&text[cursor..]) {
        let start = cursor + offset;
        // Every offset below comes from matched ASCII bytes, so each is a
        // character boundary.
        let tag = &text[start..];
        let Some(end) = find_tag_end(tag) else {
            return Err(Error::Html {
                at: start,
                what: "unterminated <a> tag",
            });
        };
        let href = parse_href(&tag[2..end]);
        let after = &tag[end + 1..];
        let Some(close) = find_close_anchor(after) else {
            return Err(Error::Html {
                at: start,
                what: "no </a> closes the anchor",
            });
        };
        // `<a` is two bytes and `</a` three.
        cursor = start + end + 1 + close + 3;
        if let Some(href) = href {
            files.push(simple_file(after[..close].trim(), &href)?);
        }
    }
    Ok(SimpleIndex { files })
}

/// One [`SimpleFile`] from an anchor: its text and its `href`.
fn simple_file(label: &str, href: &str) -> Result<SimpleFile, Error> {
    let (url, fragment) = match href.split_once('#') {
        Some((url, fragment)) => (url, fragment),
        None => (href, ""),
    };
    if label.is_empty() {
        return Err(Error::missing("filename"));
    }
    let url = non_empty(url, "url")?;
    let sha256 = fragment
        .split('&')
        .find_map(|part| part.strip_prefix("sha256="))
        .map(|value| checked_sha256(value, "sha256"))
        .transpose()?;
    Ok(SimpleFile {
        filename: label.to_string(),
        url,
        sha256,
    })
}

/// The byte offset of the next `<a` that starts an anchor in `text`.
///
/// A tag name is case-insensitive, and `<a` must be followed by
/// whitespace or `>`: `<abbr` is no anchor.
fn find_anchor_start(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    (0..bytes.len()).position(|index| {
        bytes[index] == b'<'
            && bytes
                .get(index + 1)
                .is_some_and(|next| next.eq_ignore_ascii_case(&b'a'))
            && bytes
                .get(index + 2)
                .is_some_and(|next| next.is_ascii_whitespace() || *next == b'>')
    })
}

/// The byte offset of the `>` that ends the tag starting at `text[0]`.
///
/// A `>` inside a quoted attribute value does not end the tag.
fn find_tag_end(text: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (index, byte) in text.bytes().enumerate() {
        if quote.is_some_and(|open| byte == open) {
            quote = None;
        } else if quote.is_none() && (byte == b'"' || byte == b'\'') {
            quote = Some(byte);
        } else if quote.is_none() && byte == b'>' {
            return Some(index);
        }
    }
    None
}

/// The byte offset of the next `</a` in `text`, in any case.
fn find_close_anchor(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    (0..bytes.len()).position(|index| {
        bytes[index] == b'<'
            && bytes.get(index + 1) == Some(&b'/')
            && bytes
                .get(index + 2)
                .is_some_and(|next| next.eq_ignore_ascii_case(&b'a'))
    })
}

/// The `href` of the tag whose attribute list is `attributes`, if it has
/// one.
///
/// Attribute names are case-insensitive, their values may be quoted with
/// `"` or `'` or not quoted at all, and an attribute without `=` has no
/// value to read. The tag-end scan balances the quotes of `attributes`,
/// so a quoted value always reaches its closing quote.
fn parse_href(attributes: &str) -> Option<String> {
    let bytes = attributes.as_bytes();
    let mut index = 0;
    let mut href: Option<String> = None;
    while index < bytes.len() {
        if bytes[index].is_ascii_whitespace() || bytes[index] == b'/' {
            index += 1;
            continue;
        }
        let name_start = index;
        while index < bytes.len() && !bytes[index].is_ascii_whitespace() && bytes[index] != b'=' {
            index += 1;
        }
        let name = attributes[name_start..index].to_ascii_lowercase();
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        // An attribute without a value has nothing to read.
        if bytes.get(index) != Some(&b'=') {
            continue;
        }
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let href_value = if let Some(&quote @ (b'"' | b'\'')) = bytes.get(index) {
            index += 1;
            let start = index;
            while index < bytes.len() && bytes[index] != quote {
                index += 1;
            }
            // The closing quote is not part of the value.
            let value = &attributes[start..index];
            index += 1;
            value
        } else {
            {
                let start = index;
                while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
                    index += 1;
                }
                &attributes[start..index]
            }
        };
        if name == "href" {
            href = Some(href_value.to_string());
        }
    }
    href
}

// ---------------------------------------------------------------------------
// JSON API page
// ---------------------------------------------------------------------------

/// The releases a project's JSON API page lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonProject {
    /// The project name, as the page spells it.
    pub name: String,
    /// The distribution files of every version, by version.
    pub versions: BTreeMap<String, Vec<String>>,
}

/// Parse a `PyPI` JSON API page, `/pypi/<project>/json`.
///
/// [`JsonProject::name`] is `info.name` and
/// [`JsonProject::versions`] maps every key of `releases` to the
/// `filename` values of its entries. The many other fields the page
/// carries (`info.version`, `last_serial`, `urls`, `digests`, …) are
/// ignored.
///
/// # Errors
/// Returns [`Error::Json`] when the text is not JSON, [`Error::NotAnObject`]
/// when it is not an object, [`Error::MissingField`] for an absent
/// `info`, `info.name`, `releases` or `filename`, and [`Error::Field`]
/// for one of those with a wrong type, an empty `info.name` or
/// `filename`, or a release that is not an array of objects.
pub fn parse_project_json(text: &str) -> Result<JsonProject, Error> {
    let value = cjson::from_cjson(text).map_err(Error::Json)?;
    let object = value.as_object().ok_or(Error::NotAnObject)?;
    let Some(value) = object.get("info") else {
        return Err(Error::missing("info"));
    };
    let Some(info) = value.as_object() else {
        return Err(Error::wrong("info", "expected an object"));
    };
    let Some(value) = info.get("name") else {
        return Err(Error::missing("info.name"));
    };
    let Some(name) = value.as_str() else {
        return Err(Error::wrong("info.name", "expected a string"));
    };
    let project = non_empty(name, "info.name")?;
    let Some(value) = object.get("releases") else {
        return Err(Error::missing("releases"));
    };
    let Some(table) = value.as_object() else {
        return Err(Error::wrong("releases", "expected an object"));
    };
    let mut versions = BTreeMap::new();
    for (release, value) in table {
        let parent = format!("releases.{release}");
        let Some(entries) = value.as_array() else {
            return Err(Error::wrong(parent, "expected an array"));
        };
        let mut files = Vec::with_capacity(entries.len());
        for (position, value) in entries.iter().enumerate() {
            let path = format!("{parent}[{position}]");
            let Some(record) = value.as_object() else {
                return Err(Error::wrong(path, "expected an object"));
            };
            let path = format!("{path}.filename");
            let Some(value) = record.get("filename") else {
                return Err(Error::missing(path));
            };
            let Some(filename) = value.as_str() else {
                return Err(Error::wrong(path, "expected a string"));
            };
            files.push(non_empty(filename, &path)?);
        }
        versions.insert(release.clone(), files);
    }
    Ok(JsonProject {
        name: project,
        versions,
    })
}

// ---------------------------------------------------------------------------
// page URLs
// ---------------------------------------------------------------------------

/// The URL of a project's JSON API page.
///
/// `base_url` is used as given, apart from a trailing `/`, which is
/// dropped: [`DEFAULT_BASE_URL`] gives `https://pypi.org/pypi/<project>/json`.
#[must_use]
pub fn package_url(base_url: &str, project: &str) -> String {
    let base_url = base_url.trim_end_matches('/');
    format!("{base_url}/pypi/{project}/json")
}

/// The URL of a project's simple page.
///
/// `base_url` is used as given, apart from a trailing `/`, which is
/// dropped: [`DEFAULT_BASE_URL`] gives `https://pypi.org/simple/<project>/`.
#[must_use]
pub fn simple_url(base_url: &str, project: &str) -> String {
    let base_url = base_url.trim_end_matches('/');
    format!("{base_url}/simple/{project}/")
}

/// The URL of the public name list, below the host of `base_url`.
fn names_url(base_url: &str) -> String {
    let base_url = base_url.trim_end_matches('/');
    format!("{base_url}/{NAMES_FILE}")
}

/// A snapshot path from a URL: the URL without its scheme (protocol §3.3).
///
/// `None` unless `url` starts with `https://` and names a host. A
/// snapshot path may not contain a colon, so a URL with another scheme,
/// or none, has no path here.
fn url_without_scheme(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    let host = rest.split_once('/').map_or(rest, |(host, _)| host);
    if host.is_empty() {
        return None;
    }
    Some(rest.to_string())
}

// ---------------------------------------------------------------------------
// snapshot plan
// ---------------------------------------------------------------------------

/// One raw file a snapshot carries (protocol §3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanFile {
    /// The path in the snapshot tree, starting with the host name.
    pub path: String,
    /// The SHA-256 the content must have, when it is known before the
    /// fetch: a distribution file's is the one its index page gives.
    pub sha256: Option<String>,
    /// The byte length, when it is known before the fetch. The simple
    /// pages give no sizes, so this is `None` here.
    pub size: Option<u64>,
}

/// The raw files of one `PyPI` snapshot and its `.agm-names` content
/// (protocol §3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PyPiPlan {
    /// The files.
    pub files: Vec<PlanFile>,
    /// Every project name in the plan, sorted and unique, one per line.
    pub names: Vec<String>,
}

/// Plan the raw files of one `PyPI` snapshot (protocol §3.3).
///
/// Below the host of `base_url`, which is `pypi.org` with
/// [`DEFAULT_BASE_URL`]: the name list `pypi.org/.agm-names`, then the
/// JSON page and the simple page of every project. Below the host of
/// their URLs: one file per distribution file. Each group is sorted by
/// path.
///
/// A path is the file's URL without its scheme. A distribution file gets
/// the `sha256` its index page gives, and [`PlanFile::size`] is `None`
/// throughout.
///
/// A URL that is not `https` with a host has no path in the tree, so a
/// page or a distribution file with such a URL is left out.
#[must_use]
pub fn plan_snapshot(projects: &[(String, SimpleIndex)], base_url: &str) -> PyPiPlan {
    let mut names: BTreeSet<String> = BTreeSet::new();
    let mut json_pages: BTreeSet<String> = BTreeSet::new();
    let mut simple_pages: BTreeSet<String> = BTreeSet::new();
    // Path to hash: a URL in the input twice keeps the first hash.
    let mut downloads: BTreeMap<String, Option<String>> = BTreeMap::new();
    for (entry, index) in projects {
        names.insert(entry.clone());
        json_pages.extend(url_without_scheme(&package_url(base_url, entry)));
        simple_pages.extend(url_without_scheme(&simple_url(base_url, entry)));
        for file in &index.files {
            let Some(path) = url_without_scheme(&file.url) else {
                continue;
            };
            downloads.entry(path).or_insert_with(|| file.sha256.clone());
        }
    }
    let mut plan_files =
        Vec::with_capacity(1 + json_pages.len() + simple_pages.len() + downloads.len());
    plan_files.extend(
        url_without_scheme(&names_url(base_url))
            .into_iter()
            .chain(json_pages)
            .chain(simple_pages)
            .map(|path| PlanFile {
                path,
                sha256: None,
                size: None,
            }),
    );
    plan_files.extend(downloads.into_iter().map(|(path, sha256)| PlanFile {
        path,
        sha256,
        size: None,
    }));
    PyPiPlan {
        files: plan_files,
        names: names.into_iter().collect(),
    }
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// A hash of the given tag, as the pages write it.
    fn hash(tag: &str) -> String {
        Hash::of(tag.as_bytes()).to_hex()
    }

    /// A JSON simple page with one file with a hash and one without.
    fn simple_json(tag: &str) -> String {
        format!(
            concat!(
                "{{\"meta\":{{\"api-version\":\"1.0\"}},\"name\":\"demo\",\"files\":[",
                "{{\"filename\":\"{tag}.tar.gz\",",
                "\"url\":\"https://files.pythonhosted.org/packages/aa/{tag}.tar.gz\",",
                "\"hashes\":{{\"sha256\":\"{sha}\",\"md5\":\"deadbeef\"}},",
                "\"requires-python\":\">=3.8\",\"yanked\":false}},",
                "{{\"filename\":\"{tag}-py3-none-any.whl\",",
                "\"url\":\"https://files.pythonhosted.org/packages/bb/{tag}-py3-none-any.whl\",",
                "\"hashes\":{{}},\"requires-python\":null,\"yanked\":false}}]}}",
            ),
            tag = tag,
            sha = hash(tag),
        )
    }

    #[test]
    fn parses_a_simple_json_page_with_and_without_hashes() {
        let index = parse_simple_json(&simple_json("demo-1.0.0")).expect("the page parses");
        assert_eq!(index.files.len(), 2);
        assert_eq!(
            index.files[0],
            SimpleFile {
                filename: "demo-1.0.0.tar.gz".to_string(),
                url: "https://files.pythonhosted.org/packages/aa/demo-1.0.0.tar.gz".to_string(),
                sha256: Some(hash("demo-1.0.0")),
            }
        );
        assert_eq!(index.files[1].filename, "demo-1.0.0-py3-none-any.whl");
        assert_eq!(index.files[1].sha256, None);
    }

    #[test]
    fn a_null_sha256_is_no_hash() {
        let text = concat!(
            "{\"files\":[{\"filename\":\"a.tar.gz\",",
            "\"url\":\"https://files.pythonhosted.org/a.tar.gz\",",
            "\"hashes\":{\"sha256\":null}}]}",
        );
        let index = parse_simple_json(text).expect("the page parses");
        assert_eq!(index.files[0].sha256, None);
    }

    #[test]
    fn rejects_a_bad_hash_in_a_simple_json_page() {
        let good = hash("a.tar.gz");
        let upper = good.to_uppercase();
        let short = &good[..63];
        let non_hex = "z".repeat(64);
        for bad in [upper.as_str(), short, non_hex.as_str()] {
            let text = format!(
                "{{\"files\":[{{\"filename\":\"a.tar.gz\",\"url\":\"https://files.pythonhosted.org/a.tar.gz\",\"hashes\":{{\"sha256\":\"{bad}\"}}}}]}}"
            );
            assert!(
                matches!(
                    parse_simple_json(&text),
                    Err(Error::Field { field, what })
                        if field == "files[0].hashes.sha256"
                            && what == "expected 64 lowercase hex characters"
                ),
                "accepted hash {bad:?}"
            );
        }
    }

    #[test]
    fn rejects_a_file_without_a_url() {
        let text = "{\"files\":[{\"filename\":\"a.tar.gz\"}]}";
        assert!(matches!(
            parse_simple_json(text),
            Err(Error::MissingField { field }) if field == "files[0].url"
        ));
        let text = "{\"files\":[{\"filename\":\"a.tar.gz\",\"url\":\"\"}]}";
        assert!(matches!(
            parse_simple_json(text),
            Err(Error::Field { field, what })
                if field == "files[0].url" && what == "expected a non-empty string"
        ));
        let text = "{\"files\":[{\"url\":\"https://files.pythonhosted.org/a.tar.gz\"}]}";
        assert!(matches!(
            parse_simple_json(text),
            Err(Error::MissingField { field }) if field == "files[0].filename"
        ));
    }

    #[test]
    fn rejects_a_simple_json_page_that_is_not_an_object_with_files() {
        assert!(matches!(parse_simple_json("[]"), Err(Error::NotAnObject)));
        assert!(matches!(
            parse_simple_json("{\"name\":\"demo\"}"),
            Err(Error::MissingField { field }) if field == "files"
        ));
        assert!(matches!(
            parse_simple_json("{\"files\":{}}"),
            Err(Error::Field { field, .. }) if field == "files"
        ));
        assert!(matches!(parse_simple_json("{"), Err(Error::Json(_))));
        assert!(matches!(
            parse_simple_json("{\"files\":[7]}"),
            Err(Error::Field { field, .. }) if field == "files[0]"
        ));
    }

    #[test]
    fn parses_a_simple_html_page_with_both_quoting_styles() {
        let text = format!(
            concat!(
                "<!DOCTYPE html>\n<html><body>\n",
                "<a href=\"https://files.pythonhosted.org/packages/aa/demo-1.0.0.tar.gz#sha256={sha}\"",
                " data-requires-python=\"&gt;=3.8\">demo-1.0.0.tar.gz</a>\n",
                "<a data-requires-python='&gt;=3.8'",
                " href='https://files.pythonhosted.org/packages/bb/demo-1.0.0-py3-none-any.whl'>",
                "demo-1.0.0-py3-none-any.whl</a>\n",
                "<a data-gone=\"yes\">no href</a>\n",
                "</body></html>\n",
            ),
            sha = hash("demo-1.0.0"),
        );
        let index = parse_simple_html(&text).expect("the page parses");
        assert_eq!(
            index.files,
            vec![
                SimpleFile {
                    filename: "demo-1.0.0.tar.gz".to_string(),
                    url: "https://files.pythonhosted.org/packages/aa/demo-1.0.0.tar.gz".to_string(),
                    sha256: Some(hash("demo-1.0.0")),
                },
                SimpleFile {
                    filename: "demo-1.0.0-py3-none-any.whl".to_string(),
                    url: "https://files.pythonhosted.org/packages/bb/demo-1.0.0-py3-none-any.whl"
                        .to_string(),
                    sha256: None,
                },
            ]
        );
    }

    #[test]
    fn a_simple_html_page_may_be_empty() {
        let index = parse_simple_html("<html><body></body></html>").expect("the page parses");
        assert_eq!(index.files, Vec::<SimpleFile>::new());
    }

    #[test]
    fn rejects_a_bad_hash_in_a_simple_html_page() {
        for bad in [hash("a").to_uppercase(), "z".repeat(64), "abc".to_string()] {
            let text = format!(
                "<a href=\"https://files.pythonhosted.org/a.tar.gz#sha256={bad}\">a.tar.gz</a>"
            );
            assert!(
                matches!(
                    parse_simple_html(&text),
                    Err(Error::Field { field, .. }) if field == "sha256"
                ),
                "accepted hash {bad:?}"
            );
        }
    }

    #[test]
    fn rejects_a_simple_html_anchor_without_a_url_or_a_name() {
        assert!(matches!(
            parse_simple_html("<a href=\"\">a.tar.gz</a>"),
            Err(Error::Field { field, .. }) if field == "url"
        ));
        assert!(matches!(
            parse_simple_html("<a href=\"https://files.pythonhosted.org/a.tar.gz\"></a>"),
            Err(Error::MissingField { field }) if field == "filename"
        ));
    }

    #[test]
    fn rejects_a_malformed_simple_html_page() {
        assert!(matches!(
            parse_simple_html("<a href=\"https://files.pythonhosted.org/a.tar.gz\""),
            Err(Error::Html { what, .. }) if what == "unterminated <a> tag"
        ));
        // A quote that a later `>` sits in runs to the end of the
        // document, so no `>` ends the tag.
        assert!(matches!(
            parse_simple_html("<a href=\"https://files.pythonhosted.org/a.tar.gz>a.tar.gz</a>"),
            Err(Error::Html { what, .. }) if what == "unterminated <a> tag"
        ));
        assert!(matches!(
            parse_simple_html("<a href=\"https://files.pythonhosted.org/a.tar.gz\">a.tar.gz"),
            Err(Error::Html { what, .. }) if what == "no </a> closes the anchor"
        ));
    }

    #[test]
    fn parses_a_project_json_page_with_two_versions() {
        let text = concat!(
            "{\"info\":{\"name\":\"demo\",\"version\":\"1.0.0\",\"yanked\":false},",
            "\"last_serial\":42,\"releases\":{",
            "\"1.0.0\":[{\"filename\":\"demo-1.0.0.tar.gz\"},",
            "{\"filename\":\"demo-1.0.0-py3-none-any.whl\"}],",
            "\"0.9.0\":[{\"filename\":\"demo-0.9.0.tar.gz\"}]},",
            "\"urls\":[]}",
        );
        let project = parse_project_json(text).expect("the page parses");
        assert_eq!(project.name, "demo");
        assert_eq!(
            project.versions.keys().collect::<Vec<&String>>(),
            vec!["0.9.0", "1.0.0"]
        );
        assert_eq!(
            project.versions["1.0.0"],
            vec![
                "demo-1.0.0.tar.gz".to_string(),
                "demo-1.0.0-py3-none-any.whl".to_string(),
            ]
        );
        assert_eq!(
            project.versions["0.9.0"],
            vec!["demo-0.9.0.tar.gz".to_string()]
        );
    }

    #[test]
    fn rejects_a_project_json_page_that_is_not_an_object_with_versions() {
        assert!(matches!(
            parse_project_json("null"),
            Err(Error::NotAnObject)
        ));
        assert!(matches!(
            parse_project_json("{\"releases\":{}}"),
            Err(Error::MissingField { field }) if field == "info"
        ));
        assert!(matches!(
            parse_project_json("{\"info\":{},\"releases\":{}}"),
            Err(Error::MissingField { field }) if field == "info.name"
        ));
        assert!(matches!(
            parse_project_json("{\"info\":{\"name\":\"demo\"}}"),
            Err(Error::MissingField { field }) if field == "releases"
        ));
        let text = "{\"info\":{\"name\":\"demo\"},\"releases\":{\"1.0.0\":[{}]}}";
        assert!(matches!(
            parse_project_json(text),
            Err(Error::MissingField { field }) if field == "releases.1.0.0[0].filename"
        ));
        let text = "{\"info\":{\"name\":\"demo\"},\"releases\":{\"1.0.0\":{}}}";
        assert!(matches!(
            parse_project_json(text),
            Err(Error::Field { field, .. }) if field == "releases.1.0.0"
        ));
    }

    #[test]
    fn package_url_and_simple_url_use_the_base_url() {
        assert_eq!(
            package_url(DEFAULT_BASE_URL, "demo"),
            "https://pypi.org/pypi/demo/json"
        );
        assert_eq!(
            simple_url(DEFAULT_BASE_URL, "demo"),
            "https://pypi.org/simple/demo/"
        );
        assert_eq!(
            package_url("https://mirror.example/pypi/", "demo"),
            "https://mirror.example/pypi/pypi/demo/json"
        );
        assert_eq!(
            simple_url("https://mirror.example/pypi/", "demo"),
            "https://mirror.example/pypi/simple/demo/"
        );
    }

    /// A simple index with one distribution file.
    fn simple_index(project: &str, version: &str) -> SimpleIndex {
        let tag = format!("{project}-{version}");
        SimpleIndex {
            files: vec![SimpleFile {
                filename: format!("{tag}.tar.gz"),
                url: format!("https://files.pythonhosted.org/packages/aa/{tag}.tar.gz"),
                sha256: Some(hash(&tag)),
            }],
        }
    }

    #[test]
    fn plan_snapshot_lists_the_pages_the_names_and_the_files() {
        let projects = vec![
            ("demo".to_string(), simple_index("demo", "1.0.0")),
            ("alpha".to_string(), simple_index("alpha", "2.0.0")),
        ];
        let plan = plan_snapshot(&projects, DEFAULT_BASE_URL);
        let paths: Vec<&str> = plan.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "pypi.org/.agm-names",
                "pypi.org/pypi/alpha/json",
                "pypi.org/pypi/demo/json",
                "pypi.org/simple/alpha/",
                "pypi.org/simple/demo/",
                "files.pythonhosted.org/packages/aa/alpha-2.0.0.tar.gz",
                "files.pythonhosted.org/packages/aa/demo-1.0.0.tar.gz",
            ]
        );
        assert_eq!(plan.names, vec!["alpha".to_string(), "demo".to_string()]);
        assert!(
            plan.files.iter().all(|file| !file.path.contains(':')),
            "a snapshot path carries no scheme"
        );
        assert_eq!(plan.files[0].sha256, None);
        assert_eq!(plan.files[0].size, None);
        assert_eq!(plan.files[5].sha256, Some(hash("alpha-2.0.0")));
        assert_eq!(plan.files[5].size, None);
    }

    #[test]
    fn plan_snapshot_leaves_out_a_file_without_a_snapshot_path() {
        let mut broken = simple_index("demo", "1.0.0");
        broken.files.push(SimpleFile {
            filename: "demo-1.0.0-local.tar.gz".to_string(),
            url: "http://files.pythonhosted.org/packages/aa/demo-1.0.0-local.tar.gz".to_string(),
            sha256: None,
        });
        let plan = plan_snapshot(&[("demo".to_string(), broken)], DEFAULT_BASE_URL);
        let paths: Vec<&str> = plan.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "pypi.org/.agm-names",
                "pypi.org/pypi/demo/json",
                "pypi.org/simple/demo/",
                "files.pythonhosted.org/packages/aa/demo-1.0.0.tar.gz",
            ]
        );
    }

    #[test]
    fn plan_snapshot_deduplicates_files_and_sorts_names() {
        let mut twice = simple_index("demo", "1.0.0");
        twice.files.push(twice.files[0].clone());
        let plan = plan_snapshot(&[("demo".to_string(), twice)], DEFAULT_BASE_URL);
        assert_eq!(plan.files.len(), 4);
        assert_eq!(plan.names, vec!["demo".to_string()]);
    }

    #[test]
    fn plan_snapshot_follows_the_host_of_a_custom_base_url() {
        let plan = plan_snapshot(
            &[("demo".to_string(), simple_index("demo", "1.0.0"))],
            "https://mirror.example/pypi",
        );
        let paths: Vec<&str> = plan.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "mirror.example/pypi/.agm-names",
                "mirror.example/pypi/pypi/demo/json",
                "mirror.example/pypi/simple/demo/",
                "files.pythonhosted.org/packages/aa/demo-1.0.0.tar.gz",
            ]
        );
    }

    #[test]
    fn url_without_scheme_keeps_the_host_and_path() {
        assert_eq!(
            url_without_scheme("https://files.pythonhosted.org/packages/aa/demo-1.0.0.tar.gz"),
            Some("files.pythonhosted.org/packages/aa/demo-1.0.0.tar.gz".to_string())
        );
        assert_eq!(
            url_without_scheme("https://pypi.org"),
            Some("pypi.org".to_string())
        );
    }

    #[test]
    fn url_without_scheme_rejects_a_url_without_https_and_a_host() {
        for url in [
            "http://pypi.org/simple/demo/",
            "pypi.org/simple/demo/",
            "https://",
            "https:///simple/demo/",
        ] {
            assert_eq!(url_without_scheme(url), None, "accepted {url:?}");
        }
    }
}
