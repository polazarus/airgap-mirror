//! Conditional and resumable downloads over a [`Fetcher`].
//!
//! A [`FetchSpec`] names one URL, optional conditional validators, an
//! optional expected SHA-256 and the offset a partial body starts at.
//! [`Fetcher`] is the only I/O surface of this crate: the HTTP transport
//! goes behind it. [`fetch`] streams the body into a sink while hashing
//! it; [`fetch_resumable`] first hashes the prefix the caller already has,
//! then appends the rest. No body is ever held whole in memory, so the
//! caller picks the sink: a temporary file, then the store.

use std::fmt;
use std::io::{self, Read, Write};

use agm_core::store::Hash;

/// One request: a URL, conditional validators, an expected SHA-256 and the
/// offset at which a partial body starts.
#[derive(Clone, Debug, PartialEq, Eq)]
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
    /// The HTTP status.
    pub status: u16,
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
    /// A resumed request got a `200`: the server ignored the range and is
    /// sending the whole object, which cannot be appended to the prefix.
    /// Nothing was written; retry from offset `0`.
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
                f.write_str("the server ignored the range and sent the whole object")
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

/// The only I/O surface of this crate.
///
/// Implement it for a transport: HTTP, or a scripted source in tests.
/// [`fetch`] and [`fetch_resumable`] send the request through
/// [`Fetcher::get`], stream the body and do all the hashing.
pub trait Fetcher {
    /// Send `spec` and return the status and headers, and the body as a
    /// stream.
    ///
    /// # Errors
    /// Returns [`FetchError`] when the transport itself fails.
    fn get<'a>(&'a mut self, spec: &FetchSpec)
    -> Result<(Headers, Box<dyn Read + 'a>), FetchError>;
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
pub fn fetch(
    fetcher: &mut impl Fetcher,
    spec: &FetchSpec,
    sink: &mut impl Write,
) -> Result<Fetched, FetchError> {
    fetch_resumable(fetcher, spec, io::empty(), sink)
}

/// Fetch `spec` as the continuation of `existing`, append the body to
/// `sink`, and verify the hash of the complete object.
///
/// Use this for a resumed download: set `spec.range_from` to the length of
/// `existing`, pass the bytes already held as `existing` (read once, for
/// the hash; they are not written again), and give a `sink` that appends
/// after them. A `304` is reported as in [`fetch`].
///
/// # Errors
/// As [`fetch`], plus [`FetchError::RangeIgnored`] when a request with a
/// nonzero `range_from` is answered `200`.
pub fn fetch_resumable(
    fetcher: &mut impl Fetcher,
    spec: &FetchSpec,
    existing: impl Read,
    sink: &mut impl Write,
) -> Result<Fetched, FetchError> {
    let (headers, body) = fetcher.get(spec)?;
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
    if headers.status == 200 && spec.range_from > 0 {
        return Err(FetchError::RangeIgnored);
    }
    let tee = Tee { body, sink };
    let (sha256, size) = Hash::of_reader(existing.chain(tee))?;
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

/// A reader over the body that copies every byte it yields to the sink.
struct Tee<'a, W: Write> {
    /// The response body.
    body: Box<dyn Read + 'a>,
    /// Where the body goes.
    sink: &'a mut W,
}

impl<W: Write> Read for Tee<'_, W> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.body.read(buf)?;
        self.sink.write_all(&buf[..n])?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeFetcher {
        responses: Vec<(Headers, Vec<u8>)>,
        calls: Vec<FetchSpec>,
    }

    impl FakeFetcher {
        fn new(responses: Vec<(Headers, Vec<u8>)>) -> Self {
            Self {
                responses,
                calls: Vec::new(),
            }
        }
    }

    impl Fetcher for FakeFetcher {
        fn get<'a>(
            &'a mut self,
            spec: &FetchSpec,
        ) -> Result<(Headers, Box<dyn Read + 'a>), FetchError> {
            self.calls.push(spec.clone());
            let (headers, body) = self.responses.pop().expect("the test ran out of responses");
            Ok((headers, Box::new(io::Cursor::new(body))))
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
                status,
            },
            body.to_vec(),
        )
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
        }
    }

    #[test]
    fn fetch_accepts_a_matching_body() {
        let body = b"agm fetch index";
        let expected = Hash::of(body);
        let request = spec("https://example.test/file", None, None, Some(expected), 0);
        let mut fetcher = FakeFetcher::new(vec![ok(200, None, None, body)]);
        let mut sink = Vec::new();
        let response = fetch(&mut fetcher, &request, &mut sink).expect("the body matches");
        assert_eq!(sink, body);
        assert_eq!(response.sha256, expected);
        assert_eq!(response.size, 15);
        assert!(!response.not_modified);
        assert_eq!(response.headers.status, 200);
        assert_eq!(fetcher.calls, vec![request]);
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
        let mut fetcher = FakeFetcher::new(vec![ok(200, None, None, body)]);
        let error =
            fetch(&mut fetcher, &request, &mut Vec::new()).expect_err("the body does not match");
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
        let mut fetcher = FakeFetcher::new(vec![ok(304, Some("\"v1\""), None, b"")]);
        let mut sink = Vec::new();
        let response = fetch(&mut fetcher, &request, &mut sink).expect("304 is not an error");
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
        let mut fetcher = FakeFetcher::new(vec![ok(200, Some("\"v1\""), None, b"body")]);
        let response = fetch(&mut fetcher, &request, &mut Vec::new()).expect("the body matches");
        // The fetcher saw both conditional headers.
        assert_eq!(fetcher.calls, vec![request.clone()]);
        assert_eq!(fetcher.calls[0].etag.as_deref(), Some("\"v1\""));
        assert_eq!(
            fetcher.calls[0].last_modified.as_deref(),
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
        let mut fetcher = FakeFetcher::new(vec![ok(206, None, None, &tail)]);
        // The sink already holds the prefix, as a partial file would.
        let mut sink = prefix.clone();
        let response = fetch_resumable(&mut fetcher, &request, prefix.as_slice(), &mut sink)
            .expect("the concatenation matches");
        assert_eq!(sink, full);
        assert_eq!(response.size, 13);
        assert_eq!(response.sha256, Hash::of(&full));
        assert!(!response.not_modified);
        assert_eq!(response.headers.status, 206);
        assert_eq!(fetcher.calls.len(), 1);
        assert_eq!(fetcher.calls[0].range_from, range_from);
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
        let mut fetcher = FakeFetcher::new(vec![ok(206, None, None, &tail)]);
        let error = fetch_resumable(&mut fetcher, &request, prefix.as_slice(), &mut Vec::new())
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
        let mut fetcher = FakeFetcher::new(vec![ok(200, None, None, &full)]);
        let mut sink = prefix.clone();
        let error = fetch_resumable(&mut fetcher, &request, prefix.as_slice(), &mut sink)
            .expect_err("a 200 cannot be appended");
        assert_eq!(error, FetchError::RangeIgnored);
        assert_eq!(sink, prefix, "nothing was appended");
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
        let mut fetcher = FakeFetcher::new(vec![ok(200, None, None, b"body")]);
        let error = fetch(&mut fetcher, &request, &mut Full).expect_err("the sink is full");
        assert_eq!(error, FetchError::Io(io::ErrorKind::StorageFull));
    }
}
