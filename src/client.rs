//! The online HTTP client: an [`agm_src_http::Fetcher`] over `hyper`'s
//! HTTP/1.1 client connection and `tokio-rustls` (DESIGN §11.3, "The phase
//! 1a commands").
//!
//! A connection is kept alive per host and reused for the next request to
//! it (B25): the metadata phase is many small files, where a TLS handshake
//! each would cost more than the file. A fork is another client, with its
//! own runtime and connections, for a thread of its own. The body is read
//! frame by frame as the caller reads it, so nothing is held whole.

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use agm_src_http::{FetchError, FetchSpec, Fetcher, Headers};
use bytes::Bytes;
use hyper::body::{Body as _, Incoming};
use hyper::header::{self, HeaderValue};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::net::TcpStream;
use tokio::runtime::Runtime;
use tokio_rustls::TlsConnector;

/// How long a connection, a handshake or one body read may take.
const TIMEOUT: Duration = Duration::from_secs(30);

/// How many redirects one request follows.
const MAX_REDIRECTS: usize = 10;

/// How long a kept-alive connection may take to be ready for the next
/// request before a new one is opened instead.
const READY_TIMEOUT: Duration = Duration::from_secs(1);

/// The sending half of an HTTP/1.1 connection.
type Sender = hyper::client::conn::http1::SendRequest<http_body_util_empty::Empty>;

/// The HTTP client of `agm sync`.
pub(crate) struct HttpFetcher {
    /// The runtime the connections run on, driven by the blocking calls.
    runtime: Runtime,
    /// The TLS client configuration.
    tls: TlsConnector,
    /// When set, every connection goes to this address; the TLS name and
    /// the `Host` header still come from the URL.
    connect_to: Option<SocketAddr>,
    /// The connections kept alive, by host and port.
    connections: BTreeMap<(String, u16), Sender>,
}

impl HttpFetcher {
    /// A client that trusts the system's roots and, if given, the PEM
    /// certificates in `ca_file`.
    ///
    /// # Errors
    /// Returns the message for stderr when no root can be loaded or the
    /// runtime cannot start.
    pub(crate) fn new(
        ca_file: Option<&Path>,
        connect_to: Option<SocketAddr>,
    ) -> Result<Self, String> {
        let mut roots = rustls::RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        for certificate in native.certs {
            // A system certificate rustls cannot use is skipped, as every
            // TLS client does.
            let _ = roots.add(certificate);
        }
        if let Some(path) = ca_file {
            let text = std::fs::read(path)
                .map_err(|error| format!("reading {}: {error}", path.display()))?;
            for certificate in CertificateDer::pem_slice_iter(&text) {
                let certificate =
                    certificate.map_err(|error| format!("{}: {error}", path.display()))?;
                roots
                    .add(certificate)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
            }
        }
        if roots.is_empty() {
            return Err("no root certificate: the system has none; give --ca-file".to_string());
        }
        let mut config = rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .map_err(|error| error.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            runtime: runtime()?,
            tls: TlsConnector::from(Arc::new(config)),
            connect_to,
            connections: BTreeMap::new(),
        })
    }
}

/// The runtime a client's connections run on, driven by its blocking calls.
fn runtime() -> Result<Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("starting the runtime: {error}"))
}

/// Send one `GET` for `url` with the validators and range of `spec`: on the
/// connection kept alive to its host when it is ready, else on a new one,
/// which is then kept.
async fn request(
    tls: &TlsConnector,
    connect_to: Option<SocketAddr>,
    connections: &mut BTreeMap<(String, u16), Sender>,
    url: &Url,
    spec: &FetchSpec,
) -> Result<hyper::Response<Incoming>, String> {
    let key = (url.host.clone(), url.port);
    if let Some(mut sender) = connections.remove(&key)
        && matches!(
            tokio::time::timeout(READY_TIMEOUT, sender.ready()).await,
            Ok(Ok(()))
        )
        && let Ok(Ok(response)) =
            tokio::time::timeout(TIMEOUT, sender.send_request(build(url, spec)?)).await
    {
        connections.insert(key, sender);
        return Ok(response);
    }
    // No connection, or one the server closed meanwhile: a new one.
    let mut sender = connect(tls, connect_to, url).await?;
    let response = tokio::time::timeout(TIMEOUT, sender.send_request(build(url, spec)?))
        .await
        .map_err(|_| "the response timed out".to_string())?
        .map_err(|error| format!("HTTP: {error}"))?;
    connections.insert(key, sender);
    Ok(response)
}

/// A new connection to the host of `url`.
async fn connect(
    tls: &TlsConnector,
    connect_to: Option<SocketAddr>,
    url: &Url,
) -> Result<Sender, String> {
    let address = match connect_to {
        Some(address) => address,
        None => tokio::time::timeout(
            TIMEOUT,
            tokio::net::lookup_host((url.host.as_str(), url.port)),
        )
        .await
        .map_err(|_| "resolving timed out".to_string())?
        .map_err(|error| format!("resolving: {error}"))?
        .next()
        .ok_or_else(|| "the host has no address".to_string())?,
    };
    let tcp = tokio::time::timeout(TIMEOUT, TcpStream::connect(address))
        .await
        .map_err(|_| "connecting timed out".to_string())?
        .map_err(|error| format!("connecting: {error}"))?;
    let name = ServerName::try_from(url.host.clone())
        .map_err(|error| format!("the host name: {error}"))?;
    let tls = tokio::time::timeout(TIMEOUT, tls.connect(name, tcp))
        .await
        .map_err(|_| "the TLS handshake timed out".to_string())?
        .map_err(|error| format!("TLS: {error}"))?;
    let (sender, connection) =
        hyper::client::conn::http1::handshake::<_, http_body_util_empty::Empty>(TokioIo::new(tls))
            .await
            .map_err(|error| format!("HTTP: {error}"))?;
    tokio::spawn(async move {
        // The connection lives while it is kept; its error, if any,
        // reaches the body reader.
        let _ = connection.await;
    });
    Ok(sender)
}

/// The `GET` request for `url`, with the validators and range of `spec`.
fn build(url: &Url, spec: &FetchSpec) -> Result<Request<http_body_util_empty::Empty>, String> {
    let mut request = Request::get(&url.path)
        .header(header::HOST, &url.host)
        .header(
            header::USER_AGENT,
            concat!("agm/", env!("CARGO_PKG_VERSION")),
        )
        .header(header::ACCEPT_ENCODING, "identity");
    if let Some(etag) = &spec.etag {
        request = request.header(header::IF_NONE_MATCH, value(etag)?);
    }
    if let Some(modified) = &spec.last_modified {
        request = request.header(header::IF_MODIFIED_SINCE, value(modified)?);
    }
    if spec.range_from > 0 {
        request = request.header(header::RANGE, format!("bytes={}-", spec.range_from));
        if let Some(validator) = &spec.if_range {
            request = request.header(header::IF_RANGE, value(validator)?);
        }
    }
    request
        .body(http_body_util_empty::Empty)
        .map_err(|error| format!("building the request: {error}"))
}

/// The crypto provider of DESIGN §11.1, as in `agm-serve`: `ring`.
//
// rustls deprecates `ring`'s provider for offering no post-quantum key
// exchange; decision 21 keeps it (DESIGN §12).
#[allow(deprecated)]
pub(crate) fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// A header value from a validator the fetch index recorded.
fn value(text: &str) -> Result<HeaderValue, String> {
    HeaderValue::from_str(text).map_err(|_| format!("the validator {text:?} is not a header value"))
}

impl Fetcher for HttpFetcher {
    fn get<'a>(
        &'a mut self,
        spec: &FetchSpec,
    ) -> Result<(Headers, Box<dyn Read + 'a>), FetchError> {
        let mut url = Url::parse(&spec.url).map_err(|error| transport(&spec.url, &error))?;
        for _ in 0..=MAX_REDIRECTS {
            let response = self
                .runtime
                .block_on(request(
                    &self.tls,
                    self.connect_to,
                    &mut self.connections,
                    &url,
                    spec,
                ))
                .map_err(|error| transport(&url.text, &error))?;
            let status = response.status();
            if status.is_redirection() && status != StatusCode::NOT_MODIFIED {
                let location = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|location| location.to_str().ok())
                    .ok_or_else(|| transport(&url.text, "a redirect without a location"))?;
                url = url
                    .join(location)
                    .map_err(|error| transport(&url.text, &error))?;
                continue;
            }
            let headers = headers(&response);
            let body = BodyReader {
                runtime: &self.runtime,
                body: response.into_body(),
                chunk: Bytes::new(),
            };
            return Ok((headers, Box::new(body)));
        }
        Err(transport(&url.text, "too many redirects"))
    }

    fn fork(&self) -> Option<Box<dyn Fetcher + Send>> {
        Some(Box::new(Self {
            runtime: runtime().ok()?,
            tls: self.tls.clone(),
            connect_to: self.connect_to,
            connections: BTreeMap::new(),
        }))
    }
}

/// Report a transport failure on stderr, where its detail is kept, and
/// turn it into a [`FetchError`].
fn transport(url: &str, error: &str) -> FetchError {
    eprintln!("agm: GET {url}: {error}");
    FetchError::Io(io::ErrorKind::Other)
}

/// The headers [`agm_src_http`] reads from a response.
fn headers(response: &hyper::Response<Incoming>) -> Headers {
    let text = |name: header::HeaderName| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(ToString::to_string)
    };
    Headers {
        etag: text(header::ETAG),
        last_modified: text(header::LAST_MODIFIED),
        content_length: text(header::CONTENT_LENGTH).and_then(|length| length.parse().ok()),
        range_start: text(header::CONTENT_RANGE).and_then(|range| range_start(&range)),
        status: response.status().as_u16(),
    }
}

/// The first byte of a `Content-Range` value such as `bytes 6-12/13`
/// (RFC 9110 §14.4).
fn range_start(value: &str) -> Option<u64> {
    let (first, _) = value.strip_prefix("bytes ")?.split_once('-')?;
    first.parse().ok()
}

/// A response body, read frame by frame on the runtime as the caller reads.
struct BodyReader<'a> {
    /// The runtime the connection runs on.
    runtime: &'a Runtime,
    /// The body.
    body: Incoming,
    /// What is left of the last data frame.
    chunk: Bytes,
}

impl Read for BodyReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.chunk.is_empty() {
            let body = &mut self.body;
            let frame = self.runtime.block_on(async {
                tokio::time::timeout(
                    TIMEOUT,
                    std::future::poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)),
                )
                .await
            });
            match frame {
                Err(_) => return Err(io::ErrorKind::TimedOut.into()),
                Ok(None) => return Ok(0),
                Ok(Some(Err(error))) => return Err(io::Error::other(error)),
                Ok(Some(Ok(frame))) => {
                    if let Ok(data) = frame.into_data() {
                        self.chunk = data;
                    }
                }
            }
        }
        let n = buf.len().min(self.chunk.len());
        buf[..n].copy_from_slice(&self.chunk[..n]);
        let _ = self.chunk.split_to(n);
        Ok(n)
    }
}

/// An `https://` URL, split for a request.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Url {
    /// The whole URL, for messages.
    text: String,
    /// The host name.
    host: String,
    /// The port, 443 unless the URL names one.
    port: u16,
    /// The path with its query, starting with `/`.
    path: String,
}

impl Url {
    /// Parse an `https://` URL.
    fn parse(text: &str) -> Result<Self, String> {
        let rest = text
            .strip_prefix("https://")
            .ok_or_else(|| "only https:// URLs are fetched".to_string())?;
        let rest = rest.split('#').next().unwrap_or_default();
        let (authority, path) = match rest.find(['/', '?']) {
            Some(at) => (&rest[..at], &rest[at..]),
            None => (rest, "/"),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => (host, port.parse().map_err(|_| "a bad port".to_string())?),
            None => (authority, 443),
        };
        if host.is_empty() || host.contains('@') {
            return Err("the URL has no plain host".to_string());
        }
        let path = if path.starts_with('?') {
            format!("/{path}")
        } else {
            path.to_string()
        };
        Ok(Self {
            text: text.to_string(),
            host: host.to_string(),
            port,
            path,
        })
    }

    /// The target of a `Location` header: absolute, or a path on this
    /// host. A redirect to anything but `https://` is refused.
    fn join(&self, location: &str) -> Result<Self, String> {
        if location.contains("://") {
            return Self::parse(location);
        }
        if location.starts_with("//") {
            return Self::parse(&format!("https:{location}"));
        }
        let path = if location.starts_with('/') {
            location.to_string()
        } else {
            let directory = self.path.rsplit_once('/').map_or("", |(dir, _)| dir);
            format!("{directory}/{location}")
        };
        let authority = if self.port == 443 {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        };
        Self::parse(&format!("https://{authority}{path}"))
    }
}

/// An empty request body, so no body crate is needed for a `GET`.
mod http_body_util_empty {
    use std::convert::Infallible;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use bytes::Bytes;
    use hyper::body::{Frame, SizeHint};

    /// No bytes.
    pub(super) struct Empty;

    impl hyper::body::Body for Empty {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
            Poll::Ready(None)
        }

        fn is_end_stream(&self) -> bool {
            true
        }

        fn size_hint(&self) -> SizeHint {
            SizeHint::with_exact(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Url, range_start};

    #[test]
    fn a_content_range_gives_its_first_byte() {
        assert_eq!(range_start("bytes 6-12/13"), Some(6));
        assert_eq!(range_start("bytes 0-0/*"), Some(0));
        assert_eq!(range_start("bytes */13"), None);
        assert_eq!(range_start("items 1-2/3"), None);
    }

    #[test]
    fn urls_split_and_join() {
        let url = Url::parse("https://example.org/a/b.txt?x=1#frag").unwrap();
        assert_eq!(
            (url.host.as_str(), url.port, url.path.as_str()),
            ("example.org", 443, "/a/b.txt?x=1")
        );
        let url = Url::parse("https://example.org:8443").unwrap();
        assert_eq!((url.port, url.path.as_str()), (8443, "/"));
        assert!(Url::parse("http://example.org/x").is_err());
        assert!(Url::parse("https://user@example.org/x").is_err());

        let base = Url::parse("https://example.org:8443/dir/file").unwrap();
        assert_eq!(
            base.join("/other").unwrap().text,
            "https://example.org:8443/other"
        );
        assert_eq!(
            base.join("next").unwrap().text,
            "https://example.org:8443/dir/next"
        );
        assert_eq!(base.join("https://cdn.test/x").unwrap().host, "cdn.test");
        assert_eq!(base.join("//cdn.test/y").unwrap().path, "/y");
        assert!(base.join("http://cdn.test/x").is_err(), "no downgrade");
    }
}
