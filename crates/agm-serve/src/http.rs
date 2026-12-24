//! The HTTP mapping layer: one request in, one response out (DESIGN §5.3,
//! protocol §10, §12).
//!
//! [`respond`] resolves a [`Request`] with [`crate::TreeView::lookup`] and applies
//! the serving defaults of protocol §12: the content type, the length, byte
//! ranges, `Last-Modified`, the redirect for a directory URL, `410 Gone`
//! for a hole, recorded on the blocked log, and `404` recorded on the wishlist. There is no socket and
//! no clock here: a leaf body is described by [`Body::Blob`] so that the
//! network layer streams it from the store, and `Last-Modified` comes from
//! the tree node's attribute.

use agm_core::store::Hash;

use crate::{Error as ServeError, Lookup, Response};

/// The content type of a leaf with neither an attribute nor a known
/// extension (protocol §12).
use crate::DEFAULT_CONTENT_TYPE;

/// The `Allow` header of a `405` response.
const ALLOW: &str = "GET, HEAD";

/// The status of a complete leaf.
const OK: u16 = 200;
/// The status of a byte range of a leaf.
const PARTIAL_CONTENT: u16 = 206;

/// The status of a conditional request whose `If-None-Match` matched.
const NOT_MODIFIED: u16 = 304;
/// The status of a directory requested without its trailing slash.
const MOVED_PERMANENTLY: u16 = 301;
/// The status of a path that cannot name anything in a tree.
const BAD_REQUEST: u16 = 400;
/// The status of a path that no repository answers.
const NOT_FOUND: u16 = 404;
/// The status of a method other than `GET` or `HEAD`.
const METHOD_NOT_ALLOWED: u16 = 405;
/// The status of a hole (protocol §6.1, §7.1.1).
const GONE: u16 = 410;

/// The body of a `410` for a hole (protocol §7.1.1).
pub const BLOCKED: &str = "blocked in transfer\n";
/// The status of a range the leaf cannot satisfy (RFC 9110 §15.5.17).
const RANGE_NOT_SATISFIABLE: u16 = 416;

/// One request, as the network layer hands it to [`respond`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// The request method.
    pub method: Method,
    /// The host of the `Host` header, without a port: a host name of the
    /// snapshot (protocol §3.3).
    pub host: String,
    /// The URL path, as it arrived, with or without its leading `/`.
    pub path: String,
    /// The first byte range of the `Range` header, if there was one.
    pub range: Option<Range>,
    /// The `If-Range` header: the range applies only while the leaf's
    /// `ETag` or `Last-Modified` is still this (RFC 9110 §13.1.5).
    pub if_range: Option<String>,
    /// The `If-None-Match` header (RFC 9110 §13.1.2).
    pub if_none_match: Option<String>,
    /// The `Accept` header: which form of a `PyPI` simple page is answered
    /// (PEP 691, [`Form::of`]).
    pub accept: Option<String>,
}

/// The form of a page that comes in more than one: a `PyPI` simple page,
/// HTML or PEP 691 JSON (H7, decision 60).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// HTML: the default, and what a static tree holds.
    Html,
    /// PEP 691 JSON.
    Json,
}

impl Form {
    /// The form an `Accept` header asks for (PEP 691): JSON when it names
    /// `application/vnd.pypi.simple.v1+json` (or `latest+json`) with a
    /// quality above 0 and at least that of every HTML form it names
    /// (`text/html`, `application/vnd.pypi.simple.v1+html`, `latest+html`),
    /// HTML otherwise, without the header or with `*/*` alone.
    #[must_use]
    pub fn of(accept: Option<&str>) -> Form {
        let Some(accept) = accept else {
            return Form::Html;
        };
        let mut json = 0u16;
        let mut html = 0u16;
        for item in accept.split(',') {
            let mut parts = item.split(';');
            let media = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
            let quality = parts
                .find_map(|parameter| {
                    let (name, value) = parameter.split_once('=')?;
                    (name.trim().eq_ignore_ascii_case("q")).then(|| quality(value.trim()))
                })
                .unwrap_or(1000);
            match media.as_str() {
                "application/vnd.pypi.simple.v1+json"
                | "application/vnd.pypi.simple.latest+json" => {
                    json = json.max(quality);
                }
                "text/html"
                | "application/vnd.pypi.simple.v1+html"
                | "application/vnd.pypi.simple.latest+html" => html = html.max(quality),
                _ => {}
            }
        }
        if json > 0 && json >= html {
            Form::Json
        } else {
            Form::Html
        }
    }

    /// The `Content-Type` of a simple page in this form.
    #[must_use]
    pub fn content_type(self) -> &'static str {
        match self {
            Form::Html => agm_core::served::PYPI_HTML_TYPE,
            Form::Json => agm_core::served::PYPI_JSON_TYPE,
        }
    }
}

/// A quality value (RFC 9110 §12.4.2) in thousandths; 0 when malformed.
fn quality(value: &str) -> u16 {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return 0;
    }
    let thousandths = format!("{fraction:0<3}").parse::<u16>().unwrap_or(0);
    match whole {
        "0" => thousandths,
        "1" if thousandths == 0 => 1000,
        _ => 0,
    }
}

/// The request methods the server tells apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    /// `GET`: the body is the leaf, or the requested range of it.
    Get,
    /// `HEAD`: the headers of the `GET` response, with no body.
    Head,
    /// Anything else, which answers `405` with the methods that are served.
    Other,
}

/// One requested byte range (RFC 9110 §14.1).
///
/// The server serves a single range; [`parse_range`] builds these from a
/// `Range` header value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    /// For an absolute range, the first byte wanted; for a suffix range,
    /// the number of bytes counted back from the end of the leaf.
    pub first: u64,
    /// The last byte, inclusive. `None` runs to the end of the leaf, and is
    /// the only value a suffix range has.
    pub last: Option<u64>,
    /// Whether [`Range::first`] counts bytes back from the end, the
    /// `bytes=-suffix` form, which is resolved against the leaf's size.
    /// [`Range::last`] must then be `None`: a range with both set cannot be
    /// satisfied.
    pub suffix: bool,
}

/// Why [`respond`] or [`parse_range`] could not answer a request.
#[derive(Debug)]
pub enum Error {
    /// The `Range` header is not one byte range of the `bytes` unit (see
    /// [`parse_range`]).
    BadRange,
    /// The tree walk failed: the store or a tree node is unusable, so the
    /// caller logs it and answers `500` (there is no status for it here).
    Lookup(ServeError),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::BadRange => write!(f, "the range header is not one byte range"),
            Error::Lookup(e) => write!(f, "lookup failed: {e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::BadRange => None,
            Error::Lookup(e) => Some(e),
        }
    }
}

impl From<ServeError> for Error {
    fn from(e: ServeError) -> Self {
        Error::Lookup(e)
    }
}

/// Parse a `Range` header value (RFC 9110 §14.1).
///
/// One byte range is served: `bytes=start-end`, `bytes=start-` (to the end
/// of the leaf), and `bytes=-suffix` (the last `suffix` bytes). A range
/// that is only syntactically out of reach, such as `bytes=-0` or a start
/// past the end, parses; [`respond`] answers it `416`.
///
/// # Errors
/// Returns [`Error::BadRange`] for a range unit other than `bytes`, for
/// several ranges, and for anything else that is not one byte range: no
/// `-`, an empty, overflowing or non-numeric number, or an end before its
/// start.
pub fn parse_range(header: &str) -> Result<Option<Range>, Error> {
    let value = header.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let Some((unit, set)) = value.split_once('=') else {
        return Err(Error::BadRange);
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return Err(Error::BadRange);
    }
    let set = set.trim();
    if set.contains(',') {
        return Err(Error::BadRange);
    }
    let Some((first, last)) = set.split_once('-') else {
        return Err(Error::BadRange);
    };
    let (first, last) = (first.trim(), last.trim());
    match (first.is_empty(), last.is_empty()) {
        (true, true) => Err(Error::BadRange),
        (true, false) => Ok(Some(Range {
            first: parse_bytes(last)?,
            last: None,
            suffix: true,
        })),
        (false, true) => Ok(Some(Range {
            first: parse_bytes(first)?,
            last: None,
            suffix: false,
        })),
        (false, false) => {
            let first = parse_bytes(first)?;
            let last = parse_bytes(last)?;
            if last < first {
                return Err(Error::BadRange);
            }
            Ok(Some(Range {
                first,
                last: Some(last),
                suffix: false,
            }))
        }
    }
}

/// A byte offset or byte count of a range header.
fn parse_bytes(value: &str) -> Result<u64, Error> {
    value.parse::<u64>().map_err(|_| Error::BadRange)
}

/// Where the body of a response comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    /// No body: `HEAD`, `404`, `405` and `416` answers.
    Empty,
    /// A short fixed text, such as the `410` message (protocol §7.1.1).
    Text(&'static str),
    /// Generated bytes held in memory, such as the setup page (decision 34).
    Bytes(std::sync::Arc<[u8]>),
    /// Stream `len` bytes of the blob `hash`, starting at byte `offset`.
    Blob {
        /// The blob to stream, which is also the leaf's `ETag`.
        hash: Hash,
        /// The first byte of the body within the blob.
        offset: u64,
        /// The number of bytes to stream.
        len: u64,
    },
    /// The `location` of a redirect, which the [`HttpResponse`] repeats in
    /// its `location` header. Nothing is streamed for it.
    Redirect(String),
}

/// One response, ready for the network layer to send.
#[allow(
    clippy::module_name_repetitions,
    reason = "`http::HttpResponse` is the name the caller sees, next to `http::Request`"
)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    /// The HTTP status code.
    pub status: u16,
    /// The response headers, sorted by name.
    pub headers: Vec<(String, String)>,
    /// Where the body comes from.
    pub body: Body,
}

/// The two logs of requests the site could not answer: the wishlist
/// (protocol §10), for paths no repository has, and the blocked log
/// (protocol §7.1.1), for files removed in transit.
///
/// [`respond`] calls [`RequestLog::wish`] for every `404` and
/// [`RequestLog::blocked`] for every `410` it produces. The caller owns
/// the logs and applies the filters of protocol §10 and §11.2, so that
/// nothing outside the air gap is recorded here. They are kept apart
/// because a blocked file is known and was refused, not missing: it must
/// not be asked for again as if it were new.
pub trait RequestLog {
    /// Record one request for `host` and `path` that nothing answers.
    fn wish(&self, host: &str, path: &str);

    /// Record one request for `host` and `path` that the site cannot
    /// answer, and why.
    fn blocked(&self, host: &str, path: &str, why: Blocked);
}

/// Why a request went to the blocked log rather than the wishlist.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blocked {
    /// Its blob `hash` was removed in transit: a hole (protocol §7.1.1).
    Hole(Hash),
    /// An apt index the live `Release` lists, of the kind `kind`, which the
    /// repository does not carry (B28).
    NotCarried(&'static str),
}

impl std::fmt::Display for Blocked {
    /// The end of a blocked log line, after the URL (protocol §7.1.1): the
    /// hole's hash, or `not-carried <kind>`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Blocked::Hole(hash) => write!(f, "{hash}"),
            Blocked::NotCarried(kind) => write!(f, "not-carried {kind}"),
        }
    }
}

/// Answer `request` from the snapshot behind `view`.
///
/// The mapping is the one of protocol §12:
/// - a file leaf is `200` with its content type, its length, its quoted
///   hash as `ETag`, and its `Last-Modified` when the node has one; an
///   `If-None-Match` that names the `ETag` makes it `304`; a `Range`, unless
///   an `If-Range` names another version of the leaf, makes it `206` with
///   its length and its `Content-Range`, and a range the leaf cannot
///   satisfy is `416` with `Content-Range: bytes */<size>`; a `GET` streams
///   the blob, a `HEAD` sends the headers alone;
/// - a directory URL answers `301` to the location;
/// - a hole answers `410`, and is recorded on the blocked log, with the text "blocked in transfer" and the
///   blob hash in `x-agm-hole`, so an operator can match it with
///   `agm holes` (protocol §7.1.1); a `HEAD` gets the headers alone;
/// - an unknown path answers `404`, and is recorded on `wishlist`;
/// - a path that cannot name anything in a tree answers `400`;
/// - a method other than `GET` and `HEAD` answers `405`.
///
/// # Errors
/// Returns [`Error::Lookup`] when the store or a tree node is unusable, so
/// that the caller logs it and answers a server error itself; every
/// protocol outcome is an `Ok` response.
pub fn respond(
    view: &dyn Lookup,
    request: &Request,
    log: &dyn RequestLog,
) -> Result<HttpResponse, Error> {
    if request.method == Method::Other {
        return Ok(HttpResponse {
            status: METHOD_NOT_ALLOWED,
            headers: headers(vec![("allow", ALLOW.to_string())]),
            body: Body::Empty,
        });
    }
    let form = Form::of(request.accept.as_deref());
    let response = view.lookup_form(&request.host, &request.path, form)?;
    let negotiated = is_negotiated(&request.host, &request.path);
    let mut answer = answer(request, response, log);
    if negotiated {
        // Caches keep one answer per form (RFC 9110 §12.5.5).
        answer
            .headers
            .push(("vary".to_string(), "Accept".to_string()));
    }
    Ok(answer)
}

/// Whether the answer at `host`/`path` depends on `Accept`: a `PyPI`
/// simple page.
fn is_negotiated(host: &str, path: &str) -> bool {
    host == crate::PYPI_HOST
        && path
            .trim_start_matches('/')
            .split('/')
            .next()
            .is_some_and(|first| first == "simple")
}

/// The response for `response`, the lookup's answer to `request`.
fn answer(request: &Request, response: Response, log: &dyn RequestLog) -> HttpResponse {
    match response {
        Response::File {
            hash,
            size,
            content_type,
            last_modified,
        } => file(
            request,
            hash,
            size,
            content_type.as_deref(),
            last_modified.as_deref(),
        ),
        Response::Bytes {
            bytes,
            content_type,
        } => {
            let pairs = vec![
                ("content-length", bytes.len().to_string()),
                ("content-type", content_type.to_string()),
            ];
            HttpResponse {
                status: OK,
                headers: headers(pairs),
                body: if request.method == Method::Head {
                    Body::Empty
                } else {
                    Body::Bytes(bytes)
                },
            }
        }
        Response::Redirect { location } => HttpResponse {
            status: MOVED_PERMANENTLY,
            headers: headers(vec![("location", location.clone())]),
            body: Body::Redirect(location),
        },
        Response::NotFound => {
            log.wish(&request.host, &request.path);
            empty(NOT_FOUND)
        }
        Response::NotCarried { kind } => {
            log.blocked(&request.host, &request.path, Blocked::NotCarried(kind));
            empty(NOT_FOUND)
        }
        Response::Gone(hash) => {
            log.blocked(&request.host, &request.path, Blocked::Hole(hash));
            HttpResponse {
                status: GONE,
                headers: headers(vec![
                    ("content-type", "text/plain; charset=utf-8".to_string()),
                    ("x-agm-hole", hash.to_string()),
                ]),
                body: if request.method == Method::Head {
                    Body::Empty
                } else {
                    Body::Text(BLOCKED)
                },
            }
        }
        Response::BadRequest => empty(BAD_REQUEST),
    }
}

/// The response for the file leaf `hash`, of `size` bytes.
fn file(
    request: &Request,
    hash: Hash,
    size: u64,
    content_type: Option<&str>,
    last_modified: Option<&str>,
) -> HttpResponse {
    let etag = format!("\"{hash}\"");
    let described = describe(request, &etag, size, content_type, last_modified);
    HttpResponse {
        status: described.status,
        headers: described.headers,
        body: described
            .part
            .map_or(Body::Empty, |(offset, len)| Body::Blob {
                hash,
                offset,
                len,
            }),
    }
}

/// The answer for a file, wherever its bytes come from.
pub(crate) struct Described {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    /// The offset and the length of the part to send, if any.
    pub(crate) part: Option<(u64, u64)>,
}

/// The answer for a file of `size` bytes whose version `etag` names.
pub(crate) fn describe(
    request: &Request,
    etag: &str,
    size: u64,
    content_type: Option<&str>,
    last_modified: Option<&str>,
) -> Described {
    let http_date = last_modified.and_then(http_date);
    let mut pairs = vec![("etag", etag.to_string())];
    if let Some(value) = &http_date {
        pairs.push(("last-modified", value.clone()));
    }
    if request
        .if_none_match
        .as_deref()
        .is_some_and(|value| none_match_names(value, etag))
    {
        return Described {
            status: NOT_MODIFIED,
            headers: headers(pairs),
            part: None,
        };
    }
    // A range for another version of the leaf would splice two files: the
    // whole leaf is sent instead.
    let range = match request.if_range.as_deref() {
        Some(validator) if validator != etag && Some(validator) != http_date.as_deref() => None,
        _ => request.range,
    };
    let Some(selection) = select(range, size) else {
        let pairs = vec![("content-range", format!("bytes */{size}"))];
        return Described {
            status: RANGE_NOT_SATISFIABLE,
            headers: headers(pairs),
            part: None,
        };
    };
    let (status, offset, len) = match selection {
        Selection::Whole { len } => (OK, 0, len),
        Selection::Part {
            offset,
            len,
            first,
            last,
        } => {
            pairs.push(("content-range", format!("bytes {first}-{last}/{size}")));
            (PARTIAL_CONTENT, offset, len)
        }
    };
    pairs.push(("content-length", len.to_string()));
    pairs.push((
        "content-type",
        content_type.unwrap_or(DEFAULT_CONTENT_TYPE).to_string(),
    ));
    Described {
        status,
        headers: headers(pairs),
        part: (request.method != Method::Head).then_some((offset, len)),
    }
}

/// The node's RFC 3339 `last-modified` (protocol §3.2) in the HTTP date
/// form, such as `Tue, 08 Dec 2026 19:47:50 GMT` (RFC 9110 §5.6.7).
fn http_date(rfc3339: &str) -> Option<String> {
    let timestamp = agm_core::root::parse_rfc3339_utc(rfc3339)?;
    jiff::fmt::rfc2822::DateTimePrinter::new()
        .timestamp_to_rfc9110_string(&timestamp)
        .ok()
}

/// Whether an `If-None-Match` value names `etag`: `*`, or a list of tags
/// compared weakly (RFC 9110 §13.1.2).
fn none_match_names(value: &str, etag: &str) -> bool {
    value.trim() == "*"
        || value
            .split(',')
            .map(|tag| tag.trim().trim_start_matches("W/"))
            .any(|tag| tag == etag)
}

/// The part of a leaf one response covers.
enum Selection {
    /// The whole leaf, from its first byte.
    Whole {
        /// The number of bytes, which is the leaf's size.
        len: u64,
    },
    /// A satisfiable range.
    Part {
        /// The first byte of the body within the leaf.
        offset: u64,
        /// The number of bytes.
        len: u64,
        /// The first byte of the leaf the range covers, for
        /// `Content-Range`.
        first: u64,
        /// The last byte the range covers, inclusive, for `Content-Range`.
        last: u64,
    },
}

/// The part of a leaf of `size` bytes that `range` covers, or `None` when
/// the leaf cannot satisfy the range (RFC 9110 §14.1.1, §14.2).
fn select(range: Option<Range>, size: u64) -> Option<Selection> {
    let Some(range) = range else {
        return Some(Selection::Whole { len: size });
    };
    if range.suffix {
        // A suffix range has no `last`, and the last `len` bytes are nothing
        // to serve when the suffix is empty or the leaf is.
        if range.last.is_some() {
            return None;
        }
        let len = range.first.min(size);
        if len == 0 {
            return None;
        }
        let offset = size - len;
        return Some(Selection::Part {
            offset,
            len,
            first: offset,
            last: size - 1,
        });
    }
    if range.first >= size {
        return None;
    }
    let last = range.last.map_or(size - 1, |last| last.min(size - 1));
    if last < range.first {
        return None;
    }
    Some(Selection::Part {
        offset: range.first,
        len: last - range.first + 1,
        first: range.first,
        last,
    })
}

/// A response with no headers and no body.
fn empty(status: u16) -> HttpResponse {
    HttpResponse {
        status,
        headers: Vec::new(),
        body: Body::Empty,
    }
}

/// The header list of a response, sorted by name so that the output of
/// [`respond`] is deterministic.
fn headers(pairs: Vec<(&str, String)>) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = pairs
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect();
    headers.sort();
    headers
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TreeView;

    use std::cell::RefCell;

    use std::sync::Arc;

    use agm_core::root::{Kind, Root};
    use agm_core::store::Store;
    use agm_core::tree::{Attr, Entry, write_node};

    const HOST: &str = "example.test";
    const INDEX_HOST: &str = crate::CARGO_INDEX_HOST;
    const LAST_MODIFIED: &str = "2026-12-08T19:47:50Z";
    const PAGE: &str = "docs/page.html";
    const DATA: &str = "api/data";
    const HOLE: &str = "crates/gone-1.0.0.crate";

    /// A store with one tree, reachable through an `http` root:
    ///
    /// ```text
    /// example.test/
    ///     docs/page.html              a page, typed by its extension
    ///     api/data                    a leaf with both attributes
    ///     api/.                       the directory URL of `api/`
    ///     crates/gone-1.0.0.crate     a leaf that is a hole
    /// index.crates.io/
    ///     .agm-names                  never served
    /// ```
    struct Fixture {
        _dir: agm_testutil::TestDir,
        store: Arc<Store>,
        root: Hash,
        page: Hash,
        data: Hash,
        hole: Hash,
        data_len: u64,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let dir = agm_testutil::TestDir::new(&format!("http-{tag}"));
            let store = Arc::new(Store::open(&dir).unwrap());

            let (page, page_size) = blob(&store, b"<html>page</html>");
            let (data, data_len) = blob(&store, b"0123456789");
            let (hole, hole_size) = blob(&store, b"crate bytes");
            let (api_dot, api_dot_size) = blob(&store, b"<html>api</html>");
            let (names, names_size) = blob(&store, b"serde\n");

            let mut api_dot_entry = Entry::file(".", api_dot, api_dot_size);
            api_dot_entry.attrs = vec![Attr::ContentType("text/html".to_string())];
            let mut data_entry = Entry::file("data", data, data_len);
            data_entry.attrs = vec![
                Attr::ContentType("application/json".to_string()),
                Attr::LastModified(LAST_MODIFIED.to_string()),
            ];
            let api = node(&store, vec![api_dot_entry, data_entry]);
            let crates = node(
                &store,
                vec![Entry::file("gone-1.0.0.crate", hole, hole_size)],
            );
            let docs = node(&store, vec![Entry::file("page.html", page, page_size)]);
            let host = node(
                &store,
                vec![
                    Entry::tree("api", api, api_dot_size + data_len),
                    Entry::tree("crates", crates, hole_size),
                    Entry::tree("docs", docs, page_size),
                ],
            );
            let index = node(&store, vec![Entry::file(".agm-names", names, names_size)]);
            let top = node(
                &store,
                vec![
                    Entry::tree(HOST, host, api_dot_size + data_len + hole_size + page_size),
                    Entry::tree(INDEX_HOST, index, names_size),
                ],
            );
            let root = root(&store, Kind::Http, "http-test", top);
            Self {
                _dir: dir,
                store,
                root,
                page,
                data,
                hole,
                data_len,
            }
        }

        fn view(&self) -> TreeView {
            TreeView::open(Arc::clone(&self.store), self.root).unwrap()
        }

        /// The view of a site whose single hole is the `crate` leaf.
        fn holed(&self) -> TreeView {
            TreeView::open(Arc::clone(&self.store), self.root)
                .unwrap()
                .with_holes(&std::collections::BTreeSet::from([self.hole]))
        }
    }

    /// Store a payload leaf and return its hash and size.
    fn blob(store: &Store, bytes: &[u8]) -> (Hash, u64) {
        let hash = store.insert(&Hash::of(bytes), bytes).unwrap();
        (hash, u64::try_from(bytes.len()).unwrap())
    }

    fn node(store: &Store, entries: Vec<Entry>) -> Hash {
        write_node(store, entries).unwrap()
    }

    /// Write a snapshot root document and return its id.
    fn root(store: &Store, kind: Kind, repository: &str, tree: Hash) -> Hash {
        let root = Root {
            repository: repository.to_string(),
            kind,
            seq: 1,
            created: LAST_MODIFIED.to_string(),
            upstream_point: "test".to_string(),
            parent: None,
            tree,
            files: 0,
            bytes: 0,
            view: None,
        };
        let text = root.to_cjson().unwrap();
        store
            .insert(&Hash::of(text.as_bytes()), text.as_bytes())
            .unwrap()
    }

    /// The request logs of one test.
    #[derive(Default)]
    struct Wishes(
        RefCell<Vec<(String, String)>>,
        RefCell<Vec<(String, Blocked)>>,
    );

    impl RequestLog for Wishes {
        fn wish(&self, host: &str, path: &str) {
            self.0
                .borrow_mut()
                .push((host.to_string(), path.to_string()));
        }

        fn blocked(&self, host: &str, path: &str, why: Blocked) {
            self.1.borrow_mut().push((format!("{host}{path}"), why));
        }
    }

    impl Wishes {
        fn taken(&self) -> Vec<(String, String)> {
            self.0.borrow().clone()
        }

        fn blocked_taken(&self) -> Vec<(String, Blocked)> {
            self.1.borrow().clone()
        }
    }

    fn request(method: Method, path: &str) -> Request {
        Request {
            method,
            host: HOST.to_string(),
            path: path.to_string(),
            range: None,
            if_range: None,
            if_none_match: None,
            accept: None,
        }
    }

    #[test]
    fn the_form_follows_accept_as_pep_691_says() {
        // pip 26 and uv ask JSON first; pip 22.0.2 sends no index type.
        for (accept, form) in [
            (None, Form::Html),
            (Some("*/*"), Form::Html),
            (Some("text/html"), Form::Html),
            (
                Some(
                    "application/vnd.pypi.simple.v1+json, \
                     application/vnd.pypi.simple.v1+html; q=0.1, text/html; q=0.01",
                ),
                Form::Json,
            ),
            (Some("application/vnd.pypi.simple.v1+json"), Form::Json),
            (
                Some("Application/Vnd.PyPI.Simple.Latest+JSON;q=0.5"),
                Form::Json,
            ),
            (
                Some("application/vnd.pypi.simple.v1+json;q=0.2, text/html;q=0.3"),
                Form::Html,
            ),
            (Some("application/vnd.pypi.simple.v1+json;q=0"), Form::Html),
            (Some("application/vnd.pypi.simple.v1+json;q=2"), Form::Html),
            (
                Some("application/vnd.pypi.simple.v1+json;q=0.1234"),
                Form::Html,
            ),
        ] {
            assert_eq!(Form::of(accept), form, "{accept:?}");
        }
        assert_eq!(quality("1.000"), 1000);
        assert_eq!(quality("0.05"), 50);
    }

    /// The value of the header `name`, if the response has it.
    fn header<'a>(response: &'a HttpResponse, name: &str) -> Option<&'a str> {
        response
            .headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn answer(view: &TreeView, request: &Request) -> HttpResponse {
        respond(view, request, &Wishes::default()).unwrap()
    }

    #[test]
    fn a_leaf_is_served_with_its_type_and_length() {
        let fixture = Fixture::new("leaf");
        let view = fixture.view();
        let response = answer(&view, &request(Method::Get, PAGE));
        assert_eq!(response.status, OK);
        assert_eq!(header(&response, "content-type"), Some("text/html"));
        assert_eq!(header(&response, "content-length"), Some("17"));
        assert_eq!(header(&response, "last-modified"), None);
        assert_eq!(
            response.body,
            Body::Blob {
                hash: fixture.page,
                offset: 0,
                len: 17
            }
        );
        // The node's attributes win over the extension, and carry
        // `Last-Modified` from the node (no clock is read).
        let response = answer(&view, &request(Method::Get, DATA));
        assert_eq!(response.status, OK);
        assert_eq!(header(&response, "content-type"), Some("application/json"));
        // In the HTTP date form, not the node's RFC 3339 (RFC 9110 §5.6.7).
        assert_eq!(
            header(&response, "last-modified"),
            Some("Tue, 08 Dec 2026 19:47:50 GMT")
        );
        let etag = format!("\"{}\"", fixture.data);
        assert_eq!(header(&response, "etag"), Some(etag.as_str()));
        assert_eq!(
            response.body,
            Body::Blob {
                hash: fixture.data,
                offset: 0,
                len: fixture.data_len
            }
        );
    }

    #[test]
    fn head_has_the_headers_and_no_body() {
        let fixture = Fixture::new("head");
        let view = fixture.view();
        let get = answer(&view, &request(Method::Get, DATA));
        let head = answer(&view, &request(Method::Head, DATA));
        assert_eq!(head.status, get.status);
        assert_eq!(head.headers, get.headers);
        assert_eq!(head.body, Body::Empty);
    }

    #[test]
    fn a_range_is_a_partial_response() {
        let fixture = Fixture::new("range");
        let view = fixture.view();
        let mut request = request(Method::Get, DATA);
        request.range = parse_range("bytes=2-5").unwrap();
        let response = answer(&view, &request);
        assert_eq!(response.status, PARTIAL_CONTENT);
        assert_eq!(header(&response, "content-range"), Some("bytes 2-5/10"));
        assert_eq!(header(&response, "content-length"), Some("4"));
        assert_eq!(header(&response, "content-type"), Some("application/json"));
        assert_eq!(
            response.body,
            Body::Blob {
                hash: fixture.data,
                offset: 2,
                len: 4
            }
        );
        // `bytes=start-` runs to the end of the leaf.
        request.range = parse_range("bytes=7-").unwrap();
        let response = answer(&view, &request);
        assert_eq!(header(&response, "content-range"), Some("bytes 7-9/10"));
        assert_eq!(
            response.body,
            Body::Blob {
                hash: fixture.data,
                offset: 7,
                len: 3
            }
        );
        // `bytes=-suffix` counts back from the end.
        request.range = parse_range("bytes=-4").unwrap();
        let response = answer(&view, &request);
        assert_eq!(response.status, PARTIAL_CONTENT);
        assert_eq!(header(&response, "content-range"), Some("bytes 6-9/10"));
        assert_eq!(
            response.body,
            Body::Blob {
                hash: fixture.data,
                offset: 6,
                len: 4
            }
        );
        // A range past the end of the leaf is cut at its last byte.
        request.range = parse_range("bytes=8-99").unwrap();
        let response = answer(&view, &request);
        assert_eq!(header(&response, "content-range"), Some("bytes 8-9/10"));
        assert_eq!(header(&response, "content-length"), Some("2"));
        // A `HEAD` of a range has the headers of the `GET`.
        request.method = Method::Head;
        let head = answer(&view, &request);
        assert_eq!(head.headers, response.headers);
        assert_eq!(head.body, Body::Empty);
    }

    #[test]
    fn if_range_keeps_a_range_only_for_the_same_leaf() {
        let fixture = Fixture::new("if-range");
        let view = fixture.view();
        let mut request = request(Method::Get, DATA);
        request.range = parse_range("bytes=2-").unwrap();
        for (validator, status) in [
            (format!("\"{}\"", fixture.data), PARTIAL_CONTENT),
            ("Tue, 08 Dec 2026 19:47:50 GMT".to_string(), PARTIAL_CONTENT),
            // Another version of the leaf: the whole of this one.
            (format!("\"{}\"", fixture.page), OK),
            ("Wed, 09 Dec 2026 00:00:00 GMT".to_string(), OK),
        ] {
            request.if_range = Some(validator.clone());
            let response = answer(&view, &request);
            assert_eq!(response.status, status, "{validator}");
            if status == OK {
                assert_eq!(header(&response, "content-range"), None);
                assert_eq!(
                    response.body,
                    Body::Blob {
                        hash: fixture.data,
                        offset: 0,
                        len: fixture.data_len
                    }
                );
            }
        }
    }

    #[test]
    fn if_none_match_naming_the_leaf_is_304() {
        let fixture = Fixture::new("if-none-match");
        let view = fixture.view();
        let etag = format!("\"{}\"", fixture.data);
        let mut request = request(Method::Get, DATA);
        for value in [
            etag.clone(),
            format!("\"other\", W/{etag}"),
            "*".to_string(),
        ] {
            request.if_none_match = Some(value.clone());
            let response = answer(&view, &request);
            assert_eq!(response.status, NOT_MODIFIED, "{value}");
            assert_eq!(header(&response, "etag"), Some(etag.as_str()));
            assert_eq!(response.body, Body::Empty);
        }
        request.if_none_match = Some("\"other\"".to_string());
        assert_eq!(answer(&view, &request).status, OK);
    }

    #[test]
    fn a_range_the_leaf_cannot_satisfy_is_416() {
        let fixture = Fixture::new("unsatisfiable");
        let view = fixture.view();
        let mut request = request(Method::Get, DATA);
        for header_value in ["bytes=10-", "bytes=10-20", "bytes=-0"] {
            request.range = parse_range(header_value).unwrap();
            let response = answer(&view, &request);
            assert_eq!(response.status, RANGE_NOT_SATISFIABLE, "{header_value}");
            assert_eq!(
                header(&response, "content-range"),
                Some("bytes */10"),
                "{header_value}"
            );
            assert_eq!(response.body, Body::Empty, "{header_value}");
        }
    }

    #[test]
    fn other_methods_are_not_allowed() {
        let fixture = Fixture::new("method");
        let view = fixture.view();
        let response = answer(&view, &request(Method::Other, DATA));
        assert_eq!(response.status, METHOD_NOT_ALLOWED);
        assert_eq!(header(&response, "allow"), Some("GET, HEAD"));
        assert_eq!(response.body, Body::Empty);
    }

    #[test]
    fn a_directory_without_its_slash_redirects() {
        let fixture = Fixture::new("redirect");
        let view = fixture.view();
        let response = answer(&view, &request(Method::Get, "docs"));
        assert_eq!(response.status, MOVED_PERMANENTLY);
        assert_eq!(header(&response, "location"), Some("/docs/"));
        assert_eq!(response.body, Body::Redirect("/docs/".to_string()));
        // With the slash it is the directory's `.` entry.
        let response = answer(&view, &request(Method::Get, "api/"));
        assert_eq!(response.status, OK);
        assert_eq!(header(&response, "content-type"), Some("text/html"));
    }

    /// B28: an apt index the live `Release` lists and the repository does
    /// not carry answers `404`, and goes to the blocked log with its kind,
    /// not to the wishlist.
    #[test]
    fn an_index_not_carried_is_blocked_with_its_kind() {
        let fixture = Fixture::new("not-carried");
        let store = &fixture.store;
        let contents: &[u8] = b"contents";
        let release = format!(
            "Origin: Test\nSuite: stable\nCodename: test\nArchitectures: amd64\n\
             Components: main\nSHA256:\n {} {} main/Contents-amd64.gz\n",
            Hash::of(contents).to_hex(),
            contents.len()
        );
        let (hash, size) = blob(store, release.as_bytes());
        let root = agm_core::build::build_snapshot(
            store,
            &agm_core::build::SnapshotSpec {
                repository: "debian".to_string(),
                kind: Kind::Apt,
                seq: 1,
                created: "2026-12-16T00:00:00Z".to_string(),
                upstream_point: "test".to_string(),
                parent: None,
                files: vec![agm_core::build::SnapshotFile {
                    path: format!("{HOST}/debian/dists/stable/Release"),
                    hash,
                    size,
                }],
                view: Some(agm_core::root::View {
                    upstream: "debian".to_string(),
                    suites: vec![format!("https://{HOST}/debian/dists/stable")],
                    repositories: Vec::new(),
                }),
            },
        )
        .unwrap();
        let view = TreeView::open(Arc::clone(store), root).unwrap();
        let log = Wishes::default();
        let path = "/debian/dists/stable/main/Contents-amd64.gz";
        let response = respond(&view, &request(Method::Get, path), &log).unwrap();
        assert_eq!(response.status, NOT_FOUND);
        assert_eq!(
            log.blocked_taken(),
            vec![(format!("{HOST}{path}"), Blocked::NotCarried("contents"))]
        );
        assert_eq!(log.taken(), Vec::new());
        assert_eq!(
            Blocked::NotCarried("contents").to_string(),
            "not-carried contents"
        );
    }

    #[test]
    fn a_hole_answers_gone_with_its_hash() {
        let fixture = Fixture::new("hole");
        let holed = fixture.holed();
        let log = Wishes::default();
        let response = respond(&holed, &request(Method::Get, HOLE), &log).unwrap();
        assert_eq!(response.status, GONE);
        // On the blocked log, not the wishlist (protocol §7.1.1).
        assert_eq!(
            log.blocked_taken(),
            vec![(format!("{HOST}{HOLE}"), Blocked::Hole(fixture.hole))]
        );
        assert_eq!(log.taken(), Vec::<(String, String)>::new());
        let hole_hash = fixture.hole.to_string();
        assert_eq!(header(&response, "x-agm-hole"), Some(hole_hash.as_str()));
        assert_eq!(response.body, Body::Text(BLOCKED));
        // Without the hole the same leaf is served.
        assert_eq!(
            answer(&fixture.view(), &request(Method::Get, HOLE)).status,
            OK
        );
    }

    #[test]
    fn an_unknown_path_is_recorded_once() {
        let fixture = Fixture::new("wish");
        let view = fixture.view();
        let wishes = Wishes::default();
        let unknown = request(Method::Get, "crates/nope");
        let response = respond(&view, &unknown, &wishes).unwrap();
        assert_eq!(response.status, NOT_FOUND);
        assert_eq!(response.body, Body::Empty);
        assert_eq!(
            wishes.taken(),
            vec![(HOST.to_string(), "crates/nope".to_string())]
        );
        // A hosted but unknown host is a `404` too, and is the caller's to
        // filter (protocol §10).
        let response = respond(
            &view,
            &request(Method::Get, "other.test"),
            &Wishes::default(),
        );
        assert_eq!(response.unwrap().status, NOT_FOUND);
    }

    #[test]
    fn agm_names_are_not_served() {
        let fixture = Fixture::new("hidden");
        let view = fixture.view();
        let mut request = request(Method::Get, "/.agm-names");
        request.host = INDEX_HOST.to_string();
        assert_eq!(answer(&view, &request).status, NOT_FOUND);
    }

    #[test]
    fn a_bad_path_answers_400_without_a_wish() {
        let fixture = Fixture::new("bad");
        let view = fixture.view();
        let wishes = Wishes::default();
        let response = respond(&view, &request(Method::Get, "../etc/passwd"), &wishes).unwrap();
        assert_eq!(response.status, BAD_REQUEST);
        assert_eq!(response.body, Body::Empty);
        assert_eq!(wishes.taken(), Vec::new());
    }

    #[test]
    fn an_unusable_tree_is_an_error_not_a_status() {
        // Structural blobs must be present for a snapshot to be usable
        // (protocol §2): the walk fails, and the caller hears about it.
        let fixture = Fixture::new("dangling");
        let top = node(
            &fixture.store,
            vec![Entry::tree("dangling.test", Hash::of(b"absent"), 0)],
        );
        let root = root(&fixture.store, Kind::Http, "http-test", top);
        let view = TreeView::open(Arc::clone(&fixture.store), root).unwrap();
        let mut request = request(Method::Get, "x");
        request.host = "dangling.test".to_string();
        let wishes = Wishes::default();
        assert!(matches!(
            respond(&view, &request, &wishes),
            Err(Error::Lookup(ServeError::MissingTree(_)))
        ));
        assert_eq!(wishes.taken(), Vec::new());
    }

    #[test]
    fn one_byte_range_is_parsed() {
        assert_eq!(parse_range("").unwrap(), None);
        assert_eq!(parse_range("   ").unwrap(), None);
        assert_eq!(
            parse_range("bytes=0-499").unwrap(),
            Some(Range {
                first: 0,
                last: Some(499),
                suffix: false
            })
        );
        assert_eq!(
            parse_range(" bytes=500- ").unwrap(),
            Some(Range {
                first: 500,
                last: None,
                suffix: false
            })
        );
        assert_eq!(
            parse_range("Bytes=-500").unwrap(),
            Some(Range {
                first: 500,
                last: None,
                suffix: true
            })
        );
        assert_eq!(
            parse_range("bytes=7-7").unwrap(),
            Some(Range {
                first: 7,
                last: Some(7),
                suffix: false
            })
        );
    }

    #[test]
    fn malformed_and_multiple_ranges_are_rejected() {
        for value in [
            "bytes=0-1,3-4",
            "bytes=0-1, 3-4",
            "items=0-1",
            "bytes",
            "bytes=",
            "bytes=-",
            "bytes=1",
            "bytes=5-2",
            "bytes=a-b",
            "bytes=0-1-2",
            "bytes=--1",
            "bytes=0x10-20",
            "bytes=18446744073709551616-",
        ] {
            assert!(
                matches!(parse_range(value), Err(Error::BadRange)),
                "{value:?} parsed"
            );
        }
    }
}
