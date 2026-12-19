//! Conditional and resumable downloads over a [`Fetcher`].
//!
//! A [`FetchSpec`] names one URL, optional conditional validators, an
//! optional expected SHA-256 and the offset a partial body starts at.
//! [`Fetcher`] is the only I/O surface of this crate: the HTTP transport
//! goes behind it. [`fetch`] streams the body into a sink while hashing
//! it; [`fetch_resumable`] first hashes the prefix the caller already has,
//! then appends the rest. No body is ever held whole in memory, so the
//! caller picks the sink: a temporary file, then the store.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::pin::Pin;
use std::task::{Context, Poll};

use agm_core::store::Hash;

/// GitHub-only request headers. The HTTPS client sends these only on the
/// initial request to `api.github.com`, never on an asset request or redirect.
#[derive(Clone, PartialEq, Eq)]
pub struct GithubRequest {
    /// The token read for this sync, when the operator supplied one.
    pub token: Option<String>,
    /// The explicit GitHub REST API version.
    pub api_version: String,
}

impl fmt::Debug for GithubRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GithubRequest")
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("api_version", &self.api_version)
            .finish()
    }
}

/// What an LFS server wants of a request (G8): a body, and headers it gave
/// for this URL alone.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct LfsRequest {
    /// The JSON to `POST`, a redirect included; `None` for a `GET`.
    pub body: Option<Vec<u8>>,
    /// Headers for the first request only, never a redirect's target: they
    /// may be credentials.
    pub headers: Vec<(String, String)>,
}

impl fmt::Debug for LfsRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LfsRequest")
            .field("body", &self.body.as_deref().map(String::from_utf8_lossy))
            .field("headers", &format!("<{} redacted>", self.headers.len()))
            .finish()
    }
}

/// One request: a URL, conditional validators, an expected SHA-256 and the
/// offset at which a partial body starts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchSpec {
    /// The URL to fetch.
    pub url: String,
    /// The validator to send as `If-None-Match`, when the caller has one.
    pub etag: Option<String>,
    /// The validator to send as `If-Modified-Since`, when the caller has
    /// one.
    pub last_modified: Option<String>,
    /// The SHA-256 the complete body must hash to.
    pub expected_sha256: Option<Hash>,
    /// The byte offset the body starts at; `0` means the whole object.
    pub range_from: u64,
    /// With a nonzero `range_from`, the validator of the response that
    /// started the partial object, sent as `If-Range`: a server whose
    /// object changed since then sends it whole, so a resumed download is
    /// never spliced from two versions (RFC 9110 §13.1.5).
    pub if_range: Option<String>,
    /// GitHub API headers, absent for every non-API request.
    pub github: Option<GithubRequest>,
    /// What an LFS server asks for, absent for every other request.
    pub lfs: Option<LfsRequest>,
}

/// The status and headers of one response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Headers {
    /// The response `ETag`, when the server sent one.
    pub etag: Option<String>,
    /// The response `Last-Modified`, when the server sent one.
    pub last_modified: Option<String>,
    /// The response `Content-Length`, when the server sent one.
    pub content_length: Option<u64>,
    /// The first byte of a `206` body, from its `Content-Range`.
    pub range_start: Option<u64>,
    /// The HTTP status.
    pub status: u16,
    /// Other response headers, with lower-case names. API pagination and
    /// rate-limit headers are read here; this map is never persisted as such.
    pub extra: BTreeMap<String, String>,
}

/// The result of a fetch: the hash and size of the complete object, the
/// response headers and whether the server said it was unchanged. The
/// bytes went to the caller's sink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fetched {
    /// The SHA-256 of the complete object, prefix included; that of no
    /// bytes when [`Fetched::not_modified`] is true.
    pub sha256: Hash,
    /// The size of the complete object, prefix included.
    pub size: u64,
    /// The response status and headers.
    pub headers: Headers,
    /// Whether the server answered `304 Not Modified`.
    pub not_modified: bool,
}

/// The error a fetch can return.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchError {
    /// The body, or the body appended to the existing prefix, did not
    /// hash to the expected SHA-256. The sink holds bytes to discard.
    HashMismatch,
    /// The server answered with a status other than `200`, `206` or `304`.
    Status {
        /// The HTTP status the server sent.
        status: u16,
    },
    /// A resumed request got a `200`, because the server ignored the
    /// range or the object changed since the prefix was fetched, or a
    /// `206` that does not start at the offset asked: the body cannot be
    /// appended to the prefix. Nothing was written; retry from offset `0`.
    RangeIgnored,
    /// Reading the body, the prefix, or writing the sink failed.
    Io(io::ErrorKind),
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FetchError::HashMismatch => f.write_str("the body did not match the expected SHA-256"),
            FetchError::Status { status } => write!(f, "unexpected HTTP status {status}"),
            FetchError::RangeIgnored => {
                f.write_str("the server did not continue the object from the offset asked")
            }
            FetchError::Io(kind) => write!(f, "I/O error: {kind}"),
        }
    }
}

impl std::error::Error for FetchError {}

impl From<io::Error> for FetchError {
    fn from(error: io::Error) -> Self {
        FetchError::Io(error.kind())
    }
}

/// A response body, read as it arrives.
///
/// The shape of an async reader, so a transport can hand over bytes as
/// they come off the connection, and dyn-compatible, so [`Fetcher::get`]
/// can return any transport's body.
pub trait Body {
    /// Read into `buf`, as [`Read::read`] does: `Ready(Ok(0))` at the end,
    /// `Pending` while nothing has arrived, with `cx` woken when it does.
    ///
    /// # Errors
    /// Returns the error of the connection.
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>>;
}

/// A response body as [`Fetcher::get`] returns it.
pub type BoxBody<'a> = Pin<Box<dyn Body + 'a>>;

/// A body whose bytes are all at hand: a reader that never waits, such as
/// a scripted answer in a test.
pub struct ReadBody<R>(pub R);

impl<R: Read + Unpin> Body for ReadBody<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(self.get_mut().0.read(buf))
    }
}

/// Read the next bytes of `body` into `buf`: `0` at the end.
///
/// # Errors
/// Returns the error of the connection.
pub async fn read_body(body: &mut BoxBody<'_>, buf: &mut [u8]) -> io::Result<usize> {
    std::future::poll_fn(|cx| body.as_mut().poll_read(cx, buf)).await
}

/// The only I/O surface of this crate.
///
/// Implement it for a transport: HTTP, or a scripted source in tests.
/// [`fetch`] and [`fetch_resumable`] send the request through
/// [`Fetcher::get`], stream the body and do all the hashing. It takes
/// `&self`, so one fetcher serves every request in flight (decision 39):
/// it keeps its own connections behind it.
//
// The futures are polled where they are made, never spawned, so no `Send`
// bound is promised on them.
#[allow(async_fn_in_trait, reason = "the futures are never spawned")]
pub trait Fetcher {
    /// Send `spec` and return the status and headers, and the body as it
    /// streams in.
    ///
    /// # Errors
    /// Returns [`FetchError`] when the transport itself fails.
    async fn get(&self, spec: &FetchSpec) -> Result<(Headers, BoxBody<'_>), FetchError>;
}

/// A borrowed fetcher, so a caller can lend one to an engine and look at
/// it again afterwards, as a test does with a scripted upstream.
impl<F: Fetcher> Fetcher for &F {
    fn get(
        &self,
        spec: &FetchSpec,
    ) -> impl Future<Output = Result<(Headers, BoxBody<'_>), FetchError>> {
        (**self).get(spec)
    }
}

/// Fetch `spec`, stream the body into `sink` and verify it.
///
/// The spec's `etag` and `last_modified` are sent as conditional
/// validators. A `304` answer is returned as [`Fetched::not_modified`],
/// with nothing written. When `expected_sha256` is set, the hash of the
/// body is checked and a mismatch is [`FetchError::HashMismatch`].
///
/// # Errors
/// Returns [`FetchError::Status`] for a status other than `200`, `206` or
/// `304`, [`FetchError::HashMismatch`] when the body does not hash to
/// `expected_sha256`, [`FetchError::Io`] when the body or the sink fails,
/// or the error the [`Fetcher`] returned.
pub async fn fetch(
    fetcher: &impl Fetcher,
    spec: &FetchSpec,
    sink: &mut impl Write,
) -> Result<Fetched, FetchError> {
    fetch_resumable(fetcher, spec, io::empty(), sink, |_| Ok(())).await
}

/// Fetch `spec` as the continuation of `existing`, append the body to
/// `sink`, and verify the hash of the complete object.
///
/// Use this for a resumed download: set `spec.range_from` to the length of
/// `existing`, pass the bytes already held as `existing` (read once, for
/// the hash; they are not written again), and give a `sink` that appends
/// after them. A `304` is reported as in [`fetch`].
///
/// `started` sees the headers of an accepted `200` or `206` before any of
/// the body is read, so a caller can record the validator that a later
/// resume of this object must send as `If-Range`.
///
/// # Errors
/// As [`fetch`], plus [`FetchError::RangeIgnored`] when a request with a
/// nonzero `range_from` is answered `200`, or `206` from another offset,
/// and the error `started` returns.
pub async fn fetch_resumable(
    fetcher: &impl Fetcher,
    spec: &FetchSpec,
    mut existing: impl Read,
    sink: &mut impl Write,
    started: impl FnOnce(&Headers) -> io::Result<()>,
) -> Result<Fetched, FetchError> {
    let (headers, mut body) = fetcher.get(spec).await?;
    if headers.status == 304 {
        return Ok(Fetched {
            sha256: Hash::of(&[]),
            size: 0,
            headers,
            not_modified: true,
        });
    }
    if !matches!(headers.status, 200 | 206) {
        return Err(FetchError::Status {
            status: headers.status,
        });
    }
    if headers.status == 206 && spec.range_from == 0 {
        // Nothing asked for a range.
        return Err(FetchError::Status { status: 206 });
    }
    if spec.range_from > 0
        && (headers.status == 200 || headers.range_start != Some(spec.range_from))
    {
        return Err(FetchError::RangeIgnored);
    }
    started(&headers)?;
    let mut hasher = Hash::hasher();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = existing.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    loop {
        let n = read_body(&mut body, &mut buf).await?;
        if n == 0 {
            break;
        }
        sink.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
    }
    let (sha256, size) = hasher.finish();
    if let Some(expected) = spec.expected_sha256
        && sha256 != expected
    {
        return Err(FetchError::HashMismatch);
    }
    Ok(Fetched {
        sha256,
        size,
        headers,
        not_modified: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run `future` to its end on this thread, for a future that never waits:
    /// one over a [`ReadBody`] fetcher, in tests.
    ///
    fn now_or_never<T>(future: impl std::future::Future<Output = T>) -> T {
        let mut future = std::pin::pin!(future);
        let mut cx = Context::from_waker(std::task::Waker::noop());
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("a future that waits, run by now_or_never"),
        }
    }

    struct FakeFetcher {
        responses: std::sync::Mutex<Vec<(Headers, Vec<u8>)>>,
        calls: std::sync::Mutex<Vec<FetchSpec>>,
    }

    impl FakeFetcher {
        fn new(responses: Vec<(Headers, Vec<u8>)>) -> Self {
            Self {
                responses: std::sync::Mutex::new(responses),
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<FetchSpec> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Fetcher for FakeFetcher {
        fn get(
            &self,
            spec: &FetchSpec,
        ) -> impl Future<Output = Result<(Headers, BoxBody<'_>), FetchError>> {
            self.calls.lock().unwrap().push(spec.clone());
            let (headers, body) = self
                .responses
                .lock()
                .unwrap()
                .pop()
                .expect("the test ran out of responses");
            std::future::ready(Ok((
                headers,
                Box::pin(ReadBody(io::Cursor::new(body))) as BoxBody<'_>,
            )))
        }
    }

    fn ok(
        status: u16,
        etag: Option<&str>,
        last_modified: Option<&str>,
        body: &[u8],
    ) -> (Headers, Vec<u8>) {
        (
            Headers {
                etag: etag.map(ToString::to_string),
                last_modified: last_modified.map(ToString::to_string),
                content_length: Some(
                    u64::try_from(body.len()).expect("a byte length fits in a `u64`"),
                ),
                range_start: None,
                status,
                extra: BTreeMap::new(),
            },
            body.to_vec(),
        )
    }

    /// A `206` answer whose body starts at `start`.
    fn continued(start: u64, body: &[u8]) -> (Headers, Vec<u8>) {
        let (mut headers, body) = ok(206, None, None, body);
        headers.range_start = Some(start);
        (headers, body)
    }

    fn spec(
        url: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
        expected: Option<Hash>,
        range_from: u64,
    ) -> FetchSpec {
        FetchSpec {
            url: url.to_string(),
            etag: etag.map(ToString::to_string),
            last_modified: last_modified.map(ToString::to_string),
            expected_sha256: expected,
            range_from,
            if_range: None,
            github: None,
            lfs: None,
        }
    }

    #[test]
    fn fetch_accepts_a_matching_body() {
        let body = b"agm fetch index";
        let expected = Hash::of(body);
        let request = spec("https://example.test/file", None, None, Some(expected), 0);
        let fetcher = FakeFetcher::new(vec![ok(200, None, None, body)]);
        let mut sink = Vec::new();
        let response =
            now_or_never(fetch(&fetcher, &request, &mut sink)).expect("the body matches");
        assert_eq!(sink, body);
        assert_eq!(response.sha256, expected);
        assert_eq!(response.size, 15);
        assert!(!response.not_modified);
        assert_eq!(response.headers.status, 200);
        assert_eq!(fetcher.calls(), vec![request]);
    }

    #[test]
    fn fetch_rejects_a_hash_mismatch() {
        let body = b"actual body";
        let request = spec(
            "https://example.test/file",
            None,
            None,
            Some(Hash::of(b"another body")),
            0,
        );
        let fetcher = FakeFetcher::new(vec![ok(200, None, None, body)]);
        let error = now_or_never(fetch(&fetcher, &request, &mut Vec::new()))
            .expect_err("the body does not match");
        assert_eq!(error, FetchError::HashMismatch);
    }

    #[test]
    fn fetch_reports_a_304_as_not_modified() {
        let request = spec(
            "https://example.test/file",
            Some("\"v1\""),
            Some("2026-12-08T19:47:50Z"),
            Some(Hash::of(b"old body")),
            0,
        );
        let fetcher = FakeFetcher::new(vec![ok(304, Some("\"v1\""), None, b"")]);
        let mut sink = Vec::new();
        let response =
            now_or_never(fetch(&fetcher, &request, &mut sink)).expect("304 is not an error");
        assert!(response.not_modified);
        assert_eq!(sink, Vec::<u8>::new());
        assert_eq!(response.sha256, Hash::of(&[]));
        assert_eq!(response.headers.status, 304);
    }

    #[test]
    fn fetch_sends_the_conditional_headers() {
        let request = spec(
            "https://example.test/file",
            Some("\"v1\""),
            Some("2026-12-08T19:47:50Z"),
            Some(Hash::of(b"body")),
            0,
        );
        let fetcher = FakeFetcher::new(vec![ok(200, Some("\"v1\""), None, b"body")]);
        let response =
            now_or_never(fetch(&fetcher, &request, &mut Vec::new())).expect("the body matches");
        // The fetcher saw both conditional headers.
        assert_eq!(fetcher.calls(), vec![request.clone()]);
        assert_eq!(fetcher.calls()[0].etag.as_deref(), Some("\"v1\""));
        assert_eq!(
            fetcher.calls()[0].last_modified.as_deref(),
            Some("2026-12-08T19:47:50Z")
        );
        assert_eq!(response.headers.etag.as_deref(), Some("\"v1\""));
    }

    #[test]
    fn fetch_resumable_prepends_the_existing_prefix() {
        let prefix = b"prefix".to_vec();
        let tail = b"-suffix".to_vec();
        let full: Vec<u8> = [prefix.as_slice(), tail.as_slice()].concat();
        let range_from = u64::try_from(prefix.len()).expect("a length fits in a `u64`");
        let request = spec(
            "https://example.test/file",
            None,
            None,
            Some(Hash::of(&full)),
            range_from,
        );
        let fetcher = FakeFetcher::new(vec![continued(range_from, &tail)]);
        // The sink already holds the prefix, as a partial file would.
        let mut sink = prefix.clone();
        let mut seen = None;
        let response = now_or_never(fetch_resumable(
            &fetcher,
            &request,
            prefix.as_slice(),
            &mut sink,
            |headers| {
                seen = Some(headers.status);
                Ok(())
            },
        ))
        .expect("the concatenation matches");
        assert_eq!(seen, Some(206), "the caller saw the headers");
        assert_eq!(sink, full);
        assert_eq!(response.size, 13);
        assert_eq!(response.sha256, Hash::of(&full));
        assert!(!response.not_modified);
        assert_eq!(response.headers.status, 206);
        assert_eq!(fetcher.calls().len(), 1);
        assert_eq!(fetcher.calls()[0].range_from, range_from);
    }

    #[test]
    fn fetch_resumable_rejects_a_bad_full_hash() {
        let prefix = b"prefix".to_vec();
        let tail = b"-suffix".to_vec();
        let request = spec(
            "https://example.test/file",
            None,
            None,
            Some(Hash::of(b"not this")),
            u64::try_from(prefix.len()).expect("a length fits in a `u64`"),
        );
        let fetcher = FakeFetcher::new(vec![continued(6, &tail)]);
        let error = now_or_never(fetch_resumable(
            &fetcher,
            &request,
            prefix.as_slice(),
            &mut Vec::new(),
            |_| Ok(()),
        ))
        .expect_err("the hash does not match");
        assert_eq!(error, FetchError::HashMismatch);
    }

    #[test]
    fn fetch_resumable_refuses_a_whole_object_for_a_range() {
        let prefix = b"prefix".to_vec();
        let full = b"prefix-suffix".to_vec();
        let request = spec(
            "https://example.test/file",
            None,
            None,
            Some(Hash::of(&full)),
            u64::try_from(prefix.len()).expect("a length fits in a `u64`"),
        );
        // The server ignores `Range` and sends everything with a `200`.
        let fetcher = FakeFetcher::new(vec![ok(200, None, None, &full)]);
        let mut sink = prefix.clone();
        let error = now_or_never(fetch_resumable(
            &fetcher,
            &request,
            prefix.as_slice(),
            &mut sink,
            |_| panic!("a refused answer never starts"),
        ))
        .expect_err("a 200 cannot be appended");
        assert_eq!(error, FetchError::RangeIgnored);
        assert_eq!(sink, prefix, "nothing was appended");
    }

    #[test]
    fn fetch_resumable_refuses_a_206_from_another_offset() {
        let prefix = b"prefix".to_vec();
        let request = spec("https://example.test/file", None, None, None, 6);
        let fetcher = FakeFetcher::new(vec![continued(3, b"fix-suffix")]);
        let mut sink = prefix.clone();
        let error = now_or_never(fetch_resumable(
            &fetcher,
            &request,
            prefix.as_slice(),
            &mut sink,
            |_| Ok(()),
        ))
        .expect_err("the body starts elsewhere");
        assert_eq!(error, FetchError::RangeIgnored);
        assert_eq!(sink, prefix, "nothing was appended");
    }

    #[test]
    fn an_unasked_206_is_refused() {
        let request = spec("https://example.test/file", None, None, None, 0);
        let fetcher = FakeFetcher::new(vec![continued(0, b"body")]);
        let error =
            now_or_never(fetch(&fetcher, &request, &mut Vec::new())).expect_err("no range asked");
        assert_eq!(error, FetchError::Status { status: 206 });
    }

    #[test]
    fn a_failing_sink_is_an_io_error() {
        struct Full;
        impl Write for Full {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::StorageFull, "full"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let request = spec("https://example.test/file", None, None, None, 0);
        let fetcher = FakeFetcher::new(vec![ok(200, None, None, b"body")]);
        let error =
            now_or_never(fetch(&fetcher, &request, &mut Full)).expect_err("the sink is full");
        assert_eq!(error, FetchError::Io(io::ErrorKind::StorageFull));
    }
}
