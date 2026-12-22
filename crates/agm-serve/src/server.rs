//! The network layer: TLS with one leaf per SNI name, and HTTP/1.1 on top of
//! [`crate::http::respond`] (DESIGN §5.1, §5.3, §11.3).
//!
//! [`CertResolver`] is the certificate resolver of DESIGN §5.1: the CA signs
//! a leaf for the host name a client asks for in the TLS `SNI` field, on the
//! first request for that name, and the leaf is cached. [`serve`] accepts TLS
//! connections on a listener, speaks HTTP/1.1 with `hyper`, and turns each
//! request into the [`crate::http::Request`] that [`crate::http::respond`]
//! answers: the method, the host of the `Host` header or else the connection's
//! SNI name, the path with its query stripped, and the `Range` header. The
//! body of a leaf is read from the store through the view.
//!
//! Each dependency here has one job, and they are the ones of DESIGN §11.1:
//! `tokio` accepts the sockets, `tokio-rustls` handshakes over them, `rustls`
//! with the `ring` provider runs the handshake and asks [`CertResolver`] for
//! the leaf (reading the PEM `agm-pki` returns through its re-export of
//! `rustls-pki-types`), `hyper` speaks HTTP/1.1 and HTTP/2, `hyper-util`
//! adapts a tokio stream to hyper, and `bytes` carries the chunks of a
//! leaf's body (through hyper's re-export of `http-body`).
//! ALPN offers `h2` first and `http/1.1`: a client that negotiates `h2`
//! is served HTTP/2, which helps cargo's sparse protocol and its many small
//! requests (DESIGN §5.3); any other client is served HTTP/1.1. Over HTTP/2
//! the host is the `:authority` of the request.
//!
//! The server owns no runtime and reads no clock: the caller owns the runtime
//! that polls [`serve`], so one binary can serve from the same runtime as the
//! rest of its work, and every time in a response comes from the snapshot
//! (protocol §1). Requests are answered from the store alone. A leaf body is
//! read on a blocking thread, 64 KiB at a time, and handed to the
//! connection through a small channel, so a large leaf costs a few chunks
//! of memory and a slow client slows only its own reader.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt;
use std::io::{self, Read};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use hyper::body::{Frame, Incoming, SizeHint};
use hyper::header::{HeaderName, HeaderValue};
use hyper::service::service_fn;
use hyper::{
    Method as HyperMethod, Request as HyperRequest, Response as HyperResponse, StatusCode,
};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

use crate::git::{Call, Failure, GitBackend};
use crate::http::{self, Body, HttpResponse, Method, Request, RequestLog};
use crate::lfs::Servers;
use crate::raw::{Blob, Found};
use crate::{Error as ServeError, Lookup};

/// HTTP/2 in ALPN, the protocol [`serve`] prefers.
const ALPN_H2: &str = "h2";

/// HTTP/1.1 in ALPN, and the protocol of a client that offers no ALPN.
const ALPN_HTTP11: &str = "http/1.1";

/// Why [`serve`] stopped.
#[derive(Debug)]
pub enum Error {
    /// The TLS server configuration could not be built, so no connection can
    /// be served at all.
    Tls(rustls::Error),
    /// Accepting a connection failed; the listener is unusable.
    Accept(std::io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Tls(e) => write!(f, "cannot build the TLS configuration: {e}"),
            Error::Accept(e) => write!(f, "cannot accept a connection: {e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Tls(e) => Some(e),
            Error::Accept(e) => Some(e),
        }
    }
}

/// The TLS certificates of the served host names (DESIGN §5.1).
///
/// A leaf is issued by the CA for the host name a client puts in the TLS
/// `SNI` field, on the first request for that name, and cached: one name
/// always gets the same certificate. A client hello without a name, and a
/// name the CA cannot issue for, get no certificate, so the handshake fails
/// instead of serving a leaf that belongs to another host.
pub struct CertResolver {
    /// The issuer; its private key never leaves this process.
    ca: agm_pki::Ca,
    /// The validity of each issued leaf, in days.
    validity_days: u32,
    /// The issued leaves, by the SNI name they were issued for.
    leaves: Mutex<BTreeMap<String, Arc<CertifiedKey>>>,
}

impl CertResolver {
    /// A resolver that issues leaves from `ca`, each valid for
    /// `validity_days` days.
    #[must_use]
    pub fn new(ca: agm_pki::Ca, validity_days: u32) -> Self {
        Self {
            ca,
            validity_days,
            leaves: Mutex::new(BTreeMap::new()),
        }
    }

    /// The leaf for the SNI name `name`, issuing one if this is the first
    /// request for that name.
    ///
    /// The cache is keyed by the name exactly as it arrived, and
    /// [`agm_pki::Ca::issue`] signs a leaf for exactly that name, so two
    /// names never share a leaf. `None` when the client named no host, and
    /// when the CA cannot issue a leaf for the name it did name.
    fn leaf(&self, name: Option<&str>) -> Option<Arc<CertifiedKey>> {
        let name = name?;
        let mut leaves = self.lock_leaves();
        if let Some(leaf) = leaves.get(name) {
            return Some(Arc::clone(leaf));
        }
        let leaf = match self.ca.issue(name, self.validity_days) {
            Ok(leaf) => leaf,
            Err(e) => {
                eprintln!("agm-serve: cannot issue a certificate for {name}: {e}");
                return None;
            }
        };
        let certified = match certified_key(&leaf) {
            Ok(certified) => certified,
            Err(e) => {
                eprintln!("agm-serve: the certificate for {name} is unusable: {e}");
                return None;
            }
        };
        leaves.insert(name.to_string(), Arc::clone(&certified));
        Some(certified)
    }

    /// The leaf cache. A panic in another thread leaves it usable: it holds a
    /// cache only, so it has no invariant to break.
    fn lock_leaves(&self) -> MutexGuard<'_, BTreeMap<String, Arc<CertifiedKey>>> {
        self.leaves.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl fmt::Debug for CertResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let leaves = self.lock_leaves();
        f.debug_struct("CertResolver")
            .field("ca", &self.ca)
            .field("validity_days", &self.validity_days)
            .field("leaves", &leaves.keys())
            .finish()
    }
}

impl ResolvesServerCert for CertResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.leaf(client_hello.server_name())
    }
}

/// The `rustls` key of a leaf [`agm_pki`] issued.
///
/// The chain is the leaf alone: a client that trusts the CA already has the
/// root, so sending it again would only lengthen the handshake.
fn certified_key(leaf: &agm_pki::Leaf) -> Result<Arc<CertifiedKey>, rustls::Error> {
    let certificates: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(leaf.certificate_pem.as_bytes())
            .collect::<Result<_, _>>()
            .map_err(|e| rustls::Error::General(format!("the leaf certificate is not PEM: {e}")))?;
    if certificates.is_empty() {
        return Err(rustls::Error::General(
            "the leaf has no certificate".to_string(),
        ));
    }
    let key = PrivateKeyDer::from_pem_slice(leaf.key_pem.as_bytes())
        .map_err(|e| rustls::Error::General(format!("the leaf has no PEM private key: {e}")))?;
    let signing = rustls::crypto::ring::sign::any_supported_type(&key)?;
    Ok(Arc::new(CertifiedKey::new(certificates, signing)))
}

/// The crypto provider of DESIGN §11.1: `ring`, the one C exception
/// (decision 21).
///
/// It is passed to every builder explicitly, so that nothing here depends on,
/// or installs, the process-wide default provider.
//
// `ring` is the provider DESIGN §11.1 chooses, and this function is its only
// constructor. rustls deprecates it for offering no post-quantum key exchange,
// which the deprecated aws-lc-rs alternative would bring at the cost of the C
// build the design rules out.
#[allow(deprecated)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// The TLS configuration [`serve`] accepts connections with.
///
/// # Errors
/// Returns [`Error::Tls`] when this `rustls` build has no usable protocol
/// versions, which every connection would then fail on.
fn tls_config(resolver: Arc<CertResolver>) -> Result<rustls::ServerConfig, Error> {
    let mut config = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(Error::Tls)?
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    config.alpn_protocols = vec![ALPN_H2.as_bytes().to_vec(), ALPN_HTTP11.as_bytes().to_vec()];
    Ok(config)
}

/// Serve TLS and HTTP/1.1 on `listener` until the listener fails.
///
/// Each accepted connection is handshaken with `rustls`, which asks
/// `resolver` for the leaf of the client's SNI name (DESIGN §5.1), and then
/// speaks HTTP/1.1 through `hyper`. Every request goes to
/// [`crate::http::respond`] and is answered from the store: the body of a
/// leaf is read through [`crate::TreeView::open_range`] and streamed.
/// A request the view cannot answer at all is reported on stderr and answered
/// `500`.
///
/// One connection is one task, so a slow or long-lived client never delays
/// another. A failure in a connection is reported on stderr and closes that
/// connection only; the accept loop runs until the listener itself fails.
/// Dropping the returned future drops the listener and leaves the connections
/// that are already open to finish.
///
/// The server owns no runtime: the caller builds the runtime that polls this
/// future, and with it the tasks of the connections.
///
/// # Errors
/// Returns [`Error::Tls`] when the TLS configuration cannot be built, before
/// the first connection, and [`Error::Accept`] when the listener fails, after
/// which there is nothing left to serve.
pub async fn serve(
    listener: TcpListener,
    resolver: Arc<CertResolver>,
    view: Arc<dyn Lookup>,
    log: Arc<dyn RequestLog + Send + Sync>,
) -> Result<(), Error> {
    let acceptor = TlsAcceptor::from(Arc::new(tls_config(resolver)?));
    loop {
        let (stream, peer) = listener.accept().await.map_err(Error::Accept)?;
        // A response is written in more than one segment (headers, then
        // body frames); with Nagle's algorithm the last one waits for the
        // client's delayed ACK, about 40 ms on Linux, on every request of a
        // keep-alive connection (found by the benchmark, R22).
        if let Err(e) = stream.set_nodelay(true) {
            eprintln!("agm-serve: TCP_NODELAY on the connection with {peer}: {e}");
        }
        let acceptor = acceptor.clone();
        let view = Arc::clone(&view);
        let log = Arc::clone(&log);
        tokio::spawn(async move {
            match acceptor.accept(stream).await {
                Ok(tls) => {
                    // The name of the handshake is the host of a request that
                    // carries no `Host` header, and it is only readable while
                    // the connection is open.
                    let sni = tls.get_ref().1.server_name().map(str::to_string);
                    let h2 = tls.get_ref().1.alpn_protocol() == Some(ALPN_H2.as_bytes());
                    if let Err(e) = connection(tls, h2, sni, view, log).await {
                        eprintln!("agm-serve: the connection with {peer} failed: {e}");
                    }
                }
                Err(e) => eprintln!("agm-serve: the TLS handshake with {peer} failed: {e}"),
            }
        });
    }
}

/// Serve `view` on plain HTTP/1.1 from `listener`, until the listener
/// fails (decision 33): apt's default sources are `http://`, and its
/// integrity comes from the signed `InRelease`, not from TLS. The caller
/// gives the view of what may be served so, apt alone
/// ([`crate::SiteView::only`]); a request for any other host answers
/// `404`. Only `GET` and `HEAD` are answered, as on HTTPS.
///
/// # Errors
/// Returns [`Error::Accept`] when the listener fails.
pub async fn serve_plain(
    listener: TcpListener,
    view: Arc<dyn Lookup>,
    log: Arc<dyn RequestLog + Send + Sync>,
) -> Result<(), Error> {
    loop {
        let (stream, peer) = listener.accept().await.map_err(Error::Accept)?;
        if let Err(e) = stream.set_nodelay(true) {
            eprintln!("agm-serve: TCP_NODELAY on the connection with {peer}: {e}");
        }
        let view = Arc::clone(&view);
        let log = Arc::clone(&log);
        tokio::spawn(async move {
            if let Err(e) = connection(stream, false, None, view, log).await {
                eprintln!("agm-serve: the connection with {peer} failed: {e}");
            }
        });
    }
}

/// Serve one connection until it closes, in HTTP/2 when `h2` (the client
/// negotiated it) and in HTTP/1.1 otherwise.
///
/// HTTP/2 runs each stream as a task of its own, so the view and the
/// wishlist are shared, not borrowed.
async fn connection<S>(
    stream: S,
    h2: bool,
    sni: Option<String>,
    view: Arc<dyn Lookup>,
    log: Arc<dyn RequestLog + Send + Sync>,
) -> Result<(), hyper::Error>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let service = service_fn(move |request: HyperRequest<Incoming>| {
        let view = Arc::clone(&view);
        let log = Arc::clone(&log);
        let sni = sni.clone();
        async move {
            Ok::<_, Infallible>(handle(request, sni.as_deref(), view.as_ref(), log.as_ref()).await)
        }
    });
    let io = TokioIo::new(stream);
    if h2 {
        hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .serve_connection(io, service)
            .await
    } else {
        hyper::server::conn::http1::Builder::new()
            .serve_connection(io, service)
            .await
    }
}

/// Answer one HTTP request with the response of [`crate::http::respond`], or
/// with a `500` when the view or the store cannot answer it.
///
/// The lookup is a store read and a mapping, so the call is synchronous; a
/// leaf body is only opened here and streams later (DESIGN §5.3). Only a git
/// client's request, answered by `git`, waits for anything.
async fn handle(
    request: HyperRequest<Incoming>,
    sni: Option<&str>,
    view: &dyn Lookup,
    log: &(dyn RequestLog + Send + Sync),
) -> HyperResponse<ServeBody> {
    if let Some(git) = view.git() {
        let host = request_host(&request, sni).to_string();
        let uri = request.uri();
        if let Some(call) = git.call(request.method().as_str(), &host, uri.path(), uri.query()) {
            return match call {
                Call::Batch(servers) => lfs_response(view, &servers, request, sni, log).await,
                call => git_response(git, call, &host, request, log).await,
            };
        }
    }
    let request = match http_request(&request, sni) {
        Ok(request) => request,
        Err(status) => return status_response(status),
    };
    if let Some(git) = view.git()
        && request.method != Method::Other
        && let Some(wanted) = git.file(&request.host, &request.path)
    {
        let repo = wanted.repo.clone();
        match git.open(wanted).await {
            // As any path that nothing answers.
            Ok(Found::Nothing) => {}
            Ok(Found::Blob(blob)) => return blob_response(&request, blob).await,
            Ok(Found::At(host)) => return file_redirect(host, &repo, &request.path),
            Ok(Found::Object(full)) => {
                let (host, path) = full.split_once('/').unwrap_or((&full, ""));
                let request = Request {
                    host: host.to_string(),
                    path: format!("/{path}"),
                    ..request
                };
                return leaf_response(view, &request, log);
            }
            Err(failure) => return git_failure(&repo, &failure),
        }
    }
    leaf_response(view, &request, log)
}

/// The answer for a path of the snapshots.
fn leaf_response(
    view: &dyn Lookup,
    request: &Request,
    log: &(dyn RequestLog + Send + Sync),
) -> HyperResponse<ServeBody> {
    let response = match http::respond(view, request, log) {
        Ok(response) => response,
        Err(e) => {
            report_failure(request, &e);
            return status_response(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    match body(view, &response.body) {
        Ok(body) => hyper_response(&response, body),
        Err(e) => {
            report_failure(request, &e);
            status_response(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// The answer with a file of a git repo, with the headers that keep a
/// browser from running what is in it, as GitHub's do.
async fn blob_response(request: &Request, blob: Blob) -> HyperResponse<ServeBody> {
    let etag = format!("\"{}\"", blob.id);
    let kind = Some(blob.content_type);
    let described = http::describe(request, &etag, blob.size, kind, None);
    let body = match described.part {
        None => ServeBody::empty(),
        Some((offset, len)) => {
            let mut bytes = blob.bytes;
            let skipped = tokio::task::spawn_blocking(move || {
                io::copy(&mut (&mut bytes).take(offset), &mut io::sink()).map(|_| bytes)
            });
            match skipped.await {
                Ok(Ok(bytes)) => ServeBody::stream_within(bytes, len, Some(crate::git::STALL)),
                _ => return status_response(StatusCode::INTERNAL_SERVER_ERROR),
            }
        }
    };
    let mut response = HyperResponse::new(body);
    *response.status_mut() =
        StatusCode::from_u16(described.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    set_headers(response.headers_mut(), &described.headers);
    for (name, value) in [
        (hyper::header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (
            hyper::header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'unsafe-inline'; sandbox",
        ),
        (hyper::header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
    ] {
        response
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    response
}

/// The redirect of `github.com/<owner>/<repo>/raw/<rest>`, the URL path
/// `path`, to the same file on `host`.
fn file_redirect(host: &str, repo: &str, path: &str) -> HyperResponse<ServeBody> {
    let name = repo.split_once('/').map_or("", |(_, name)| name);
    let rest = path.trim_start_matches('/').splitn(4, '/').nth(3);
    let media = if host.starts_with("media.") {
        "/media"
    } else {
        ""
    };
    let location = format!("https://{host}{media}/{name}/{}", rest.unwrap_or_default());
    let mut response = status_response(StatusCode::FOUND);
    if let Ok(location) = HeaderValue::try_from(location) {
        response
            .headers_mut()
            .insert(hyper::header::LOCATION, location);
    }
    response
}

/// The answer when git gave none for `repo`.
fn git_failure(repo: &str, failure: &Failure) -> HyperResponse<ServeBody> {
    eprintln!("agm-serve: cannot answer a request for {repo}: {failure}");
    status_response(match failure {
        Failure::Busy => StatusCode::SERVICE_UNAVAILABLE,
        Failure::Broken(_) => StatusCode::INTERNAL_SERVER_ERROR,
    })
}

/// The answer to a request of the LFS batch API for one of `servers`
/// (protocol §12).
async fn lfs_response(
    view: &dyn Lookup,
    servers: &Servers,
    request: HyperRequest<Incoming>,
    sni: Option<&str>,
    log: &(dyn RequestLog + Send + Sync),
) -> HyperResponse<ServeBody> {
    // The client reaches the objects where it reached this: a port stays.
    let authority = header_value(&request, &hyper::header::HOST)
        .or_else(|| {
            request
                .uri()
                .authority()
                .map(hyper::http::uri::Authority::as_str)
        })
        .or(sni)
        .unwrap_or_default()
        .to_string();
    let mut body = request.into_body();
    let mut received = Vec::new();
    loop {
        let frame =
            std::future::poll_fn(|cx| hyper::body::Body::poll_frame(Pin::new(&mut body), cx));
        match tokio::time::timeout(crate::git::STALL, frame).await {
            Ok(None) => break,
            Ok(Some(Ok(frame))) => {
                if let Ok(data) = frame.into_data() {
                    received.extend_from_slice(&data);
                }
            }
            Ok(Some(Err(_))) => return status_response(StatusCode::BAD_REQUEST),
            Err(_) => return status_response(StatusCode::REQUEST_TIMEOUT),
        }
        if received.len() > crate::lfs::MAX_REQUEST {
            return status_response(StatusCode::PAYLOAD_TOO_LARGE);
        }
    }
    match crate::lfs::batch(view, servers, &authority, &received, log) {
        Ok((status, json)) => json_response(
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            json,
        ),
        Err(error) => {
            eprintln!("agm-serve: cannot answer an LFS batch at {authority}: {error}");
            status_response(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// An answer of the LFS API.
fn json_response(status: StatusCode, json: Vec<u8>) -> HyperResponse<ServeBody> {
    let mut response = HyperResponse::new(ServeBody::full(Bytes::from(json)));
    *response.status_mut() = status;
    response.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        HeaderValue::from_static(agm_src_git::lfs::MEDIA_TYPE),
    );
    response
}

/// The answer to a git client (protocol §12).
async fn git_response(
    git: &GitBackend,
    call: Call,
    host: &str,
    request: HyperRequest<Incoming>,
    log: &(dyn RequestLog + Send + Sync),
) -> HyperResponse<ServeBody> {
    let (repo, pack) = match call {
        Call::Refs(repo) => (repo, false),
        Call::Pack(repo) => (repo, true),
        Call::Refused => return status_response(StatusCode::FORBIDDEN),
        Call::Batch(_) | Call::NoSuchApi => {
            return json_response(
                StatusCode::NOT_FOUND,
                crate::lfs::message("this mirror serves downloads only"),
            );
        }
        Call::Method(allowed) => {
            let mut response = status_response(StatusCode::METHOD_NOT_ALLOWED);
            response
                .headers_mut()
                .insert(hyper::header::ALLOW, HeaderValue::from_static(allowed));
            return response;
        }
        Call::Unknown(path) => {
            log.wish(host, &path);
            return status_response(StatusCode::NOT_FOUND);
        }
    };
    match git.run(&repo, pack, request).await {
        Ok(answer) => {
            let mut response = HyperResponse::new(ServeBody::unsized_stream(answer.body));
            *response.status_mut() = answer.status;
            set_headers(response.headers_mut(), &answer.headers);
            response
        }
        Err(failure) => git_failure(&repo, &failure),
    }
}

/// The [`Request`] one HTTP request names.
///
/// The host is the `Host` header without its port, else the authority of
/// the URI (HTTP/2's `:authority`), else the SNI name of the connection: a request that names no host
/// answers `400` from the lookup. The path is the URI path alone, since a
/// query is no part of a tree path (protocol §3.2).
///
/// # Errors
/// Returns the status to answer when the request cannot be mapped: `400` for
/// a `Range` header that is not one byte range.
fn http_request(
    request: &HyperRequest<Incoming>,
    sni: Option<&str>,
) -> Result<Request, StatusCode> {
    let method = match *request.method() {
        HyperMethod::GET => Method::Get,
        HyperMethod::HEAD => Method::Head,
        _ => Method::Other,
    };
    let host = request_host(request, sni);
    let range = match header_value(request, &hyper::header::RANGE) {
        Some(value) => http::parse_range(value).map_err(|_| StatusCode::BAD_REQUEST)?,
        None => None,
    };
    Ok(Request {
        method,
        host: host.to_string(),
        path: request.uri().path().to_string(),
        range,
        if_range: header_value(request, &hyper::header::IF_RANGE).map(ToString::to_string),
        if_none_match: header_value(request, &hyper::header::IF_NONE_MATCH)
            .map(ToString::to_string),
        accept: header_value(request, &hyper::header::ACCEPT).map(ToString::to_string),
    })
}

/// The host a request names, without a port.
fn request_host<'a>(request: &'a HyperRequest<Incoming>, sni: Option<&'a str>) -> &'a str {
    // HTTP/2 names the host in `:authority`, which hyper keeps in the URI.
    match header_value(request, &hyper::header::HOST) {
        Some(host) => strip_port(host),
        None => request.uri().host().or(sni).unwrap_or_default(),
    }
}

/// The value of the header `name`, when it is a valid string.
fn header_value<'a>(request: &'a HyperRequest<Incoming>, name: &HeaderName) -> Option<&'a str> {
    request.headers().get(name)?.to_str().ok()
}

/// A `Host` header value without the port it may carry.
///
/// `example.test:8443` names the host `example.test`, since a tree entry name
/// never holds a port (protocol §3.2).
fn strip_port(host: &str) -> &str {
    let Some((name, port)) = host.rsplit_once(':') else {
        return host;
    };
    if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) {
        name
    } else {
        host
    }
}

/// The body of a response: the blob range of a leaf, streamed, a fixed
/// text, or nothing for an empty or a redirect body.
///
/// # Errors
/// Returns [`ServeError`] when the store cannot open the range: every blob
/// a lookup names must be present, so the caller answers `500`.
fn body(view: &dyn Lookup, body: &Body) -> Result<ServeBody, ServeError> {
    match body {
        Body::Empty | Body::Redirect(_) => Ok(ServeBody::empty()),
        Body::Text(text) => Ok(ServeBody::full(Bytes::from_static(text.as_bytes()))),
        Body::Bytes(bytes) => Ok(ServeBody::full(Bytes::copy_from_slice(bytes))),
        Body::Blob { hash, offset, len } => {
            let reader = view.open_range(*hash, *offset, *len)?;
            Ok(ServeBody::stream(reader, *len))
        }
    }
}

/// The size of one body chunk.
const CHUNK: usize = 64 * 1024;

/// How many chunks may wait between the reader thread and the connection.
const CHUNKS_IN_FLIGHT: usize = 4;

/// A response body: one buffer, or a stream of chunks read on a blocking
/// thread. But for git's answers, its exact size is known up front, so
/// `hyper` sends a `Content-Length` and a reader that comes up short fails
/// the connection rather than truncating silently.
pub(crate) struct ServeBody {
    /// Where the data comes from.
    source: Source,
    /// How many bytes are still to come; of [`Source::Unsized`], unknown.
    remaining: u64,
}

/// The kinds of [`ServeBody`].
enum Source {
    /// One buffer, taken on the first poll.
    Full(Option<Bytes>),
    /// Chunks from the reader thread.
    Stream(tokio::sync::mpsc::Receiver<io::Result<Bytes>>),
    /// Chunks until the sender is dropped: what git writes.
    Unsized(tokio::sync::mpsc::Receiver<io::Result<Bytes>>),
}

impl ServeBody {
    /// No body.
    fn empty() -> Self {
        Self::full(Bytes::new())
    }

    /// A body of `bytes`.
    fn full(bytes: Bytes) -> Self {
        Self {
            remaining: bytes.len() as u64,
            source: Source::Full(Some(bytes)),
        }
    }

    /// A body of what `chunks` gives.
    fn unsized_stream(chunks: tokio::sync::mpsc::Receiver<io::Result<Bytes>>) -> Self {
        Self {
            source: Source::Unsized(chunks),
            remaining: 0,
        }
    }

    /// A body of the `len` bytes `reader` yields, read on a blocking thread.
    fn stream(reader: impl Read + Send + 'static, len: u64) -> Self {
        Self::stream_within(reader, len, None)
    }

    /// [`ServeBody::stream`], for a client that takes something at least
    /// once in every `stall`: what `reader` holds is freed otherwise.
    fn stream_within(
        mut reader: impl Read + Send + 'static,
        len: u64,
        stall: Option<Duration>,
    ) -> Self {
        let runtime = tokio::runtime::Handle::current();
        let send = move |sender: &tokio::sync::mpsc::Sender<_>, chunk| match stall {
            None => sender.blocking_send(chunk).is_ok(),
            Some(stall) => runtime.block_on(sender.send_timeout(chunk, stall)).is_ok(),
        };
        let (sender, receiver) = tokio::sync::mpsc::channel(CHUNKS_IN_FLIGHT);
        tokio::task::spawn_blocking(move || {
            let mut left = len;
            while left > 0 {
                let want = usize::try_from(left).map_or(CHUNK, |left| left.min(CHUNK));
                let mut chunk = vec![0u8; want];
                let taken = match reader.read(&mut chunk) {
                    Ok(0) => send(&sender, Err(io::ErrorKind::UnexpectedEof.into())),
                    Ok(n) => {
                        chunk.truncate(n);
                        left -= n as u64;
                        send(&sender, Ok(Bytes::from(chunk)))
                    }
                    Err(error) => send(&sender, Err(error)),
                };
                // The connection is gone, or the reader failed: stop.
                if !taken || sender.is_closed() {
                    return;
                }
            }
        });
        Self {
            source: Source::Stream(receiver),
            remaining: len,
        }
    }
}

impl hyper::body::Body for ServeBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        let this = &mut *self;
        let next = match &mut this.source {
            Source::Unsized(receiver) => {
                return receiver
                    .poll_recv(cx)
                    .map(|chunk| chunk.map(|chunk| chunk.map(Frame::data)));
            }
            Source::Full(bytes) => bytes.take().filter(|bytes| !bytes.is_empty()).map(Ok),
            Source::Stream(receiver) => {
                if this.remaining == 0 {
                    None
                } else {
                    match receiver.poll_recv(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(chunk) => {
                            Some(chunk.unwrap_or_else(|| Err(io::ErrorKind::UnexpectedEof.into())))
                        }
                    }
                }
            }
        };
        if let Some(Ok(bytes)) = &next {
            this.remaining = this.remaining.saturating_sub(bytes.len() as u64);
        }
        Poll::Ready(next.map(|chunk| chunk.map(Frame::data)))
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0 && !matches!(self.source, Source::Unsized(_))
    }

    fn size_hint(&self) -> SizeHint {
        match self.source {
            Source::Unsized(_) => SizeHint::default(),
            _ => SizeHint::with_exact(self.remaining),
        }
    }
}

/// The response `hyper` sends for `response`, with `body`.
fn hyper_response(response: &HttpResponse, body: ServeBody) -> HyperResponse<ServeBody> {
    let status = StatusCode::from_u16(response.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut hyper_response = HyperResponse::new(body);
    *hyper_response.status_mut() = status;
    set_headers(hyper_response.headers_mut(), &response.headers);
    hyper_response
}

/// Put `pairs` in `headers`.
fn set_headers(headers: &mut hyper::HeaderMap, pairs: &[(String, String)]) {
    for (name, value) in pairs {
        // `respond` builds header values from validated tree attributes and
        // its own literals; a pair the HTTP types reject is dropped rather
        // than failing the whole response.
        let (Ok(name), Ok(value)) = (
            HeaderName::try_from(name.as_str()),
            HeaderValue::try_from(value.as_str()),
        ) else {
            continue;
        };
        headers.insert(name, value);
    }
}

/// A response with a status and no body.
fn status_response(status: StatusCode) -> HyperResponse<ServeBody> {
    let mut response = HyperResponse::new(ServeBody::empty());
    *response.status_mut() = status;
    response
}

/// Report a request the server cannot answer on stderr: the answer itself
/// says nothing about the failure.
fn report_failure(request: &Request, error: &dyn fmt::Display) {
    eprintln!(
        "agm-serve: cannot answer host {} path {}: {error}",
        request.host, request.path
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TreeView;

    use std::collections::BTreeSet;
    use std::net::SocketAddr;

    use agm_core::root::{Kind, Root};
    use agm_core::store::{Hash, Store};
    use agm_core::tree::{Entry, write_node};
    use agm_pki::Ca;
    use rustls::pki_types::ServerName;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio_rustls::TlsConnector;

    /// Collect every frame of `body`, or the first error.
    async fn collect(mut body: ServeBody) -> io::Result<Vec<u8>> {
        use hyper::body::Body as _;
        let mut out = Vec::new();
        while let Some(frame) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
        {
            if let Ok(data) = frame?.into_data() {
                out.extend_from_slice(&data);
            }
        }
        Ok(out)
    }

    #[tokio::test]
    async fn a_streamed_body_yields_every_byte_in_chunks() {
        use hyper::body::Body as _;
        let bytes: Vec<u8> = (0..300_000_u32).map(|index| (index % 251) as u8).collect();
        let len = bytes.len() as u64;
        let body = ServeBody::stream(io::Cursor::new(bytes.clone()), len);
        assert_eq!(body.size_hint().exact(), Some(len));
        assert!(!body.is_end_stream());
        assert_eq!(collect(body).await.expect("the body streams"), bytes);
    }

    #[tokio::test]
    async fn a_short_reader_fails_the_body() {
        // The store promised 10 bytes and holds 4: the body errors, so the
        // connection is cut instead of a truncated `200`.
        let body = ServeBody::stream(io::Cursor::new(b"four".to_vec()), 10);
        let error = collect(body).await.expect_err("the body is short");
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn a_large_leaf_range_streams_from_its_file() {
        let dir = agm_testutil::TestDir::new("serve-large");
        let store = Arc::new(Store::open(&dir).unwrap());
        let bytes: Vec<u8> = (0..1_000_000_u32)
            .map(|index| (index % 253) as u8)
            .collect();
        let (hash, size) = blob(&store, &bytes);
        let host = node(&store, vec![Entry::file("big.bin", hash, size)]);
        let tree = node(&store, vec![Entry::tree(HOST_A, host, size)]);
        let root_hash = root(&store, Kind::Http, "files", tree);
        let view = TreeView::open(Arc::clone(&store), root_hash).unwrap();
        let reader = view
            .open_range(hash, 123_456, 500_000)
            .expect("the range opens");
        let streamed = collect(ServeBody::stream(reader, 500_000)).await.unwrap();
        assert_eq!(streamed, bytes[123_456..623_456]);
        // A range past the end is a missing blob, answered `500`.
        assert!(view.open_range(hash, 900_000, 200_000).is_err());
    }

    /// The first served host: its root page, a page under `docs/`, and a leaf
    /// that is a hole.
    const HOST_A: &str = "a.example";
    /// The second served host, so that one leaf per name can be told apart.
    const HOST_B: &str = "b.example";
    const BODY_A: &[u8] = b"hello from a";
    const BODY_B: &[u8] = b"hello from b";
    const PAGE: &[u8] = b"<html>page</html>";
    const PAGE_PATH: &str = "/docs/page.html";
    const CRATE: &[u8] = b"crate bytes";
    const HOLE: &str = "gone-1.0.0.crate";
    /// The request path of the hole.
    const HOLE_PATH: &str = "/gone-1.0.0.crate";
    /// A request path under a directory no leaf serves.
    const MISSING: &str = "/docs/absent.html";
    const CREATED: &str = "2026-12-08T19:47:50Z";

    /// A store with one snapshot, reachable through an `http` root:
    ///
    /// ```text
    /// a.example/
    ///     .                   BODY_A
    ///     docs/page.html      PAGE
    ///     gone-1.0.0.crate    CRATE, and a hole
    /// b.example/
    ///     .                   BODY_B
    /// ```
    struct Fixture {
        _dir: agm_testutil::TestDir,
        store: Arc<Store>,
        root: Hash,
        hole: Hash,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let dir = agm_testutil::TestDir::new(&format!("serve-tls-{tag}"));
            let store = Arc::new(Store::open(&dir).unwrap());

            let (home, home_size) = blob(&store, BODY_A);
            let (welcome, welcome_size) = blob(&store, BODY_B);
            let (page, page_size) = blob(&store, PAGE);
            let (crate_hash, crate_size) = blob(&store, CRATE);

            let docs = node(&store, vec![Entry::file("page.html", page, page_size)]);
            let host_a = node(
                &store,
                vec![
                    Entry::file(".", home, home_size),
                    Entry::tree("docs", docs, page_size),
                    Entry::file(HOLE, crate_hash, crate_size),
                ],
            );
            let host_b = node(&store, vec![Entry::file(".", welcome, welcome_size)]);
            let top = node(
                &store,
                vec![
                    Entry::tree(HOST_A, host_a, home_size + page_size + crate_size),
                    Entry::tree(HOST_B, host_b, welcome_size),
                ],
            );
            let root = root(&store, Kind::Http, "http-test", top);
            Self {
                _dir: dir,
                store,
                root,
                hole: crate_hash,
            }
        }

        fn view(&self) -> TreeView {
            TreeView::open(Arc::clone(&self.store), self.root).unwrap()
        }

        /// The view of a site whose only hole is the `CRATE` leaf.
        fn holed(&self) -> TreeView {
            self.view().with_holes(&BTreeSet::from([self.hole]))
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
            created: CREATED.to_string(),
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

    /// The CA each test serves from: the one the operators generate offline.
    fn ca() -> Ca {
        Ca::generate("agm-serve test CA", 30, None).unwrap()
    }

    /// The trust store of a client that trusts `ca` and nothing else.
    fn root_store(ca: &Ca) -> rustls::RootCertStore {
        let pem = ca.certificate_pem();
        let mut roots = rustls::RootCertStore::empty();
        for certificate in CertificateDer::pem_slice_iter(pem.as_bytes()) {
            roots.add(certificate.unwrap()).unwrap();
        }
        roots
    }

    /// A client that trusts `roots`, with the provider of this module.
    fn client_config(roots: &rustls::RootCertStore) -> Arc<rustls::ClientConfig> {
        let config = rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots.clone())
            .with_no_client_auth();
        Arc::new(config)
    }

    /// The wishlist of one test.
    #[derive(Default)]
    struct Wishes(Mutex<Vec<(String, String)>>);

    impl RequestLog for Wishes {
        fn wish(&self, host: &str, path: &str) {
            self.0
                .lock()
                .unwrap()
                .push((host.to_string(), path.to_string()));
        }

        fn blocked(&self, _host: &str, _path: &str, _why: crate::http::Blocked) {}
    }

    impl Wishes {
        fn taken(&self) -> Vec<(String, String)> {
            self.0.lock().unwrap().clone()
        }
    }

    /// One request over a fresh TLS connection that trusts `config`'s roots
    /// alone: the status code and the body of the answer.
    async fn exchange(
        addr: SocketAddr,
        config: &Arc<rustls::ClientConfig>,
        method: &str,
        host: &str,
        path: &str,
    ) -> (u16, Vec<u8>) {
        let connector = TlsConnector::from(Arc::clone(config));
        let stream = TcpStream::connect(addr).await.unwrap();
        let name = ServerName::try_from(host).unwrap().to_owned();
        // The client verifies the leaf against `host`, so this fails unless
        // the server selected the leaf issued for that very name.
        let mut tls = connector.connect(name, stream).await.unwrap();
        let request =
            format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        tls.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        tls.read_to_end(&mut response).await.unwrap();
        split_response(&response)
    }

    /// The status code and body of one complete HTTP/1.1 response.
    fn split_response(response: &[u8]) -> (u16, Vec<u8>) {
        let blank = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap();
        let (head, body) = response.split_at(blank + 4);
        let head = std::str::from_utf8(head).unwrap();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        (status, body.to_vec())
    }

    /// Whether `haystack` holds `needle`'s bytes.
    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle)
    }

    #[test]
    fn one_leaf_per_host_is_cached() {
        let resolver = CertResolver::new(ca(), 30);
        let first = resolver.leaf(Some(HOST_A)).unwrap();
        let second = resolver.leaf(Some(HOST_A)).unwrap();
        assert!(Arc::ptr_eq(&first, &second), "a second request re-issued");
        assert_eq!(first.cert, second.cert);
        assert_eq!(resolver.lock_leaves().len(), 1);
    }

    #[test]
    fn no_sni_name_gets_no_certificate() {
        let resolver = CertResolver::new(ca(), 30);
        assert!(resolver.leaf(None).is_none());
        assert!(resolver.lock_leaves().is_empty(), "a leaf was issued");
    }

    #[test]
    fn a_leaf_names_its_own_host_only() {
        let resolver = CertResolver::new(ca(), 30);
        let leaf_a = resolver.leaf(Some(HOST_A)).unwrap();
        let leaf_b = resolver.leaf(Some(HOST_B)).unwrap();
        assert!(!Arc::ptr_eq(&leaf_a, &leaf_b));
        let der_a = leaf_a.cert.first().unwrap().as_ref();
        let der_b = leaf_b.cert.first().unwrap().as_ref();
        // The name is in the leaf's subject and its subjectAltName, so the
        // DER of one host's leaf cannot hold the other host's name.
        assert!(contains(der_a, HOST_A.as_bytes()));
        assert!(!contains(der_a, HOST_B.as_bytes()));
        assert!(contains(der_b, HOST_B.as_bytes()));
        assert!(!contains(der_b, HOST_A.as_bytes()));
        assert_eq!(resolver.lock_leaves().len(), 2);
    }

    #[tokio::test]
    async fn a_request_is_served_over_tls() {
        let fixture = Fixture::new("serve");
        let ca = ca();
        let config = client_config(&root_store(&ca));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let wishes = Arc::new(Wishes::default());
        let server = tokio::spawn(serve(
            listener,
            Arc::new(CertResolver::new(ca, 30)),
            Arc::new(fixture.holed()),
            Arc::clone(&wishes) as Arc<dyn RequestLog + Send + Sync>,
        ));
        // The directory URL of the host: its `.` entry.
        let (status, body) = exchange(addr, &config, "GET", HOST_A, "/").await;
        assert_eq!(status, 200);
        assert_eq!(body, BODY_A);
        // A path no leaf serves.
        let (status, body) = exchange(addr, &config, "GET", HOST_A, MISSING).await;
        assert_eq!(status, 404);
        assert_eq!(body, Vec::<u8>::new());
        // A path whose leaf is in the missing set (protocol §6.1).
        let (status, body) = exchange(addr, &config, "GET", HOST_A, HOLE_PATH).await;
        assert_eq!(status, 410);
        assert_eq!(body, http::BLOCKED.as_bytes());
        // A leaf the store has, at a path under a directory.
        let (status, body) = exchange(addr, &config, "GET", HOST_A, PAGE_PATH).await;
        assert_eq!(status, 200);
        assert_eq!(body, PAGE);
        // A `HEAD` has the status of the `GET` and no body.
        let (status, body) = exchange(addr, &config, "HEAD", HOST_A, PAGE_PATH).await;
        assert_eq!(status, 200);
        assert_eq!(body, Vec::<u8>::new());
        // The other host gets the leaf issued for it: the client checks the
        // name, so this fails if the resolver hands out the wrong one.
        let (status, body) = exchange(addr, &config, "GET", HOST_B, "/").await;
        assert_eq!(status, 200);
        assert_eq!(body, BODY_B);
        assert_eq!(
            wishes.taken(),
            vec![(HOST_A.to_string(), "/docs/absent.html".to_string())]
        );
        server.abort();
    }

    /// One raw request on a fresh plain TCP connection: the status code
    /// and the body of the answer.
    async fn plain_exchange(addr: SocketAddr, request: &str) -> (u16, Vec<u8>) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        split_response(&response)
    }

    /// B13: plain HTTP/1.1 answers as HTTPS does, in origin form and in
    /// the absolute form a client sends through a proxy; `GET` and `HEAD`
    /// alone.
    #[tokio::test]
    async fn a_request_is_served_on_plain_http() {
        let fixture = Fixture::new("serve-plain");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(serve_plain(
            listener,
            Arc::new(fixture.holed()),
            Arc::new(Wishes::default()) as Arc<dyn RequestLog + Send + Sync>,
        ));
        let close = "Connection: close\r\n\r\n";
        let (status, body) = plain_exchange(
            addr,
            &format!("GET {PAGE_PATH} HTTP/1.1\r\nHost: {HOST_A}\r\n{close}"),
        )
        .await;
        assert_eq!((status, body.as_slice()), (200, PAGE));
        let (status, body) = plain_exchange(
            addr,
            &format!("GET http://{HOST_A}{PAGE_PATH} HTTP/1.1\r\nHost: {HOST_A}\r\n{close}"),
        )
        .await;
        assert_eq!((status, body.as_slice()), (200, PAGE));
        let (status, _) = plain_exchange(
            addr,
            &format!("GET {HOLE_PATH} HTTP/1.1\r\nHost: {HOST_A}\r\n{close}"),
        )
        .await;
        assert_eq!(status, 410);
        let (status, _) = plain_exchange(
            addr,
            &format!("POST {PAGE_PATH} HTTP/1.1\r\nHost: {HOST_A}\r\nContent-Length: 0\r\n{close}"),
        )
        .await;
        assert_eq!(status, 405);
        server.abort();
    }

    #[tokio::test]
    async fn a_client_that_negotiates_h2_is_served_http2() {
        let fixture = Fixture::new("serve-h2");
        let ca = ca();
        let mut config = rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(root_store(&ca))
            .with_no_client_auth();
        config.alpn_protocols = vec![b"h2".to_vec()];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(serve(
            listener,
            Arc::new(CertResolver::new(ca, 30)),
            Arc::new(fixture.holed()),
            Arc::new(Wishes::default()) as Arc<dyn RequestLog + Send + Sync>,
        ));
        let stream = TcpStream::connect(addr).await.unwrap();
        let tls = TlsConnector::from(Arc::new(config))
            .connect(ServerName::try_from(HOST_A).unwrap().to_owned(), stream)
            .await
            .unwrap();
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
        let (mut sender, conn) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                .await
                .unwrap();
        tokio::spawn(conn);
        // Several requests on the one connection, as cargo makes them.
        for (path, status, body) in [
            (PAGE_PATH, 200, PAGE),
            ("/", 200, BODY_A),
            (HOLE_PATH, 410, http::BLOCKED.as_bytes()),
        ] {
            let request = HyperRequest::get(format!("https://{HOST_A}{path}"))
                .body(http_body_empty())
                .unwrap();
            let response = sender.send_request(request).await.unwrap();
            assert_eq!(response.version(), hyper::Version::HTTP_2);
            assert_eq!(response.status().as_u16(), status, "{path}");
            let mut incoming = response.into_body();
            let mut received = Vec::new();
            while let Some(frame) = std::future::poll_fn(|cx| {
                hyper::body::Body::poll_frame(Pin::new(&mut incoming), cx)
            })
            .await
            {
                if let Ok(data) = frame.unwrap().into_data() {
                    received.extend_from_slice(&data);
                }
            }
            assert_eq!(received, body, "{path}");
        }
        server.abort();
    }

    /// An empty request body.
    fn http_body_empty() -> ServeBody {
        ServeBody::empty()
    }
}
