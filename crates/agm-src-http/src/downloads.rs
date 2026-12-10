//! Conditional and resumable downloads over a [`Fetcher`].
//!
//! A [`FetchSpec`] names one URL, optional conditional validators, an
//! optional expected SHA-256 and the offset a partial body starts at.
//! [`Fetcher`] is the only I/O surface of this crate: the HTTP transport
//! goes behind it later. [`fetch`] performs the request and verifies the
//! whole body; [`fetch_resumable`] prepends bytes the caller already has
//! and verifies the hash of the complete object.

use agm_core::store::Hash;
use std::fmt;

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

/// The result of a fetch: the body, its hash, the response headers and
/// whether the server said the body was unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fetched {
    /// The body: empty when [`Fetched::not_modified`] is true.
    pub bytes: Vec<u8>,
    /// The SHA-256 of [`Fetched::bytes`].
    pub sha256: Hash,
    /// The response status and headers.
    pub headers: Headers,
    /// Whether the server answered `304 Not Modified`.
    pub not_modified: bool,
}

/// The error a fetch can return.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchError {
    /// The body, or the body prepended to the existing prefix, did not
    /// hash to the expected SHA-256.
    HashMismatch,
    /// The server answered with a status other than `200`, `206` or `304`.
    Status {
        /// The HTTP status the server sent.
        status: u16,
    },
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FetchError::HashMismatch => f.write_str("the body did not match the expected SHA-256"),
            FetchError::Status { status } => write!(f, "unexpected HTTP status {status}"),
        }
    }
}

impl std::error::Error for FetchError {}

/// The only I/O surface of this crate.
///
/// Implement it for a transport: HTTP today, a scripted or cached source
/// in tests. [`fetch`] and [`fetch_resumable`] send the request through
/// [`Fetcher::get`] and do all the hashing; no HTTP code lives here yet.
pub trait Fetcher {
    /// Fetch `spec` and return its status, headers and body.
    ///
    /// # Errors
    /// Returns [`FetchError`] when the transport itself fails.
    fn get(&mut self, spec: &FetchSpec) -> Result<(Headers, Vec<u8>), FetchError>;
}

/// Fetch `spec` and verify the result.
///
/// The spec's `etag` and `last_modified` are sent as conditional
/// validators. A `304` answer is returned as [`Fetched::not_modified`]
/// with empty bytes. When `expected_sha256` is set, the hash of the body
/// is checked and a mismatch is [`FetchError::HashMismatch`].
///
/// A `range_from` above zero asks for a continuation. This function has no
/// prefix to prepend, so use [`fetch_resumable`] for a resumed download;
/// with a prefix, [`fetch_resumable`] is the way to append and verify the
/// whole object.
///
/// # Errors
/// Returns [`FetchError::Status`] for a status other than `200`, `206` or
/// `304`, [`FetchError::HashMismatch`] when the body does not hash to
/// `expected_sha256`, or the error the [`Fetcher`] returned.
pub fn fetch(fetcher: &mut impl Fetcher, spec: &FetchSpec) -> Result<Fetched, FetchError> {
    fetch_resumable(fetcher, spec, &[])
}

/// Fetch `spec`, prepend `existing` to the body and verify the full hash.
///
/// Use this for a resumed download: set `spec.range_from` to
/// `existing.len()` and pass the bytes already held as `existing`. A
/// `304` is reported with empty bytes and `not_modified` set, as in
/// [`fetch`].
///
/// # Errors
/// Returns [`FetchError::Status`] for a status other than `200`, `206` or
/// `304`, [`FetchError::HashMismatch`] when the concatenation does not
/// hash to `expected_sha256`, or the error the [`Fetcher`] returned.
pub fn fetch_resumable(
    fetcher: &mut impl Fetcher,
    spec: &FetchSpec,
    existing: &[u8],
) -> Result<Fetched, FetchError> {
    let (headers, body) = fetcher.get(spec)?;
    if headers.status == 304 {
        return Ok(Fetched {
            bytes: Vec::new(),
            sha256: Hash::of(&[]),
            headers,
            not_modified: true,
        });
    }
    if !matches!(headers.status, 200 | 206) {
        return Err(FetchError::Status {
            status: headers.status,
        });
    }
    let mut bytes = Vec::with_capacity(existing.len() + body.len());
    bytes.extend_from_slice(existing);
    bytes.extend_from_slice(&body);
    let sha256 = Hash::of(&bytes);
    if let Some(expected) = spec.expected_sha256
        && sha256 != expected
    {
        return Err(FetchError::HashMismatch);
    }
    Ok(Fetched {
        bytes,
        sha256,
        headers,
        not_modified: false,
    })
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
        fn get(&mut self, spec: &FetchSpec) -> Result<(Headers, Vec<u8>), FetchError> {
            self.calls.push(spec.clone());
            let (headers, body) = self.responses.pop().expect("the test ran out of responses");
            Ok((headers, body))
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
        let response = fetch(&mut fetcher, &request).expect("the body matches");
        assert_eq!(response.bytes, body);
        assert_eq!(response.sha256, expected);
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
        let error = fetch(&mut fetcher, &request).expect_err("the body does not match");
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
        let response = fetch(&mut fetcher, &request).expect("304 is not an error");
        assert!(response.not_modified);
        assert_eq!(response.bytes, Vec::<u8>::new());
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
        let response = fetch(&mut fetcher, &request).expect("the body matches");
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
        let response =
            fetch_resumable(&mut fetcher, &request, &prefix).expect("the concatenation matches");
        assert_eq!(response.bytes, full);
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
        let error =
            fetch_resumable(&mut fetcher, &request, &prefix).expect_err("the hash does not match");
        assert_eq!(error, FetchError::HashMismatch);
    }
}
