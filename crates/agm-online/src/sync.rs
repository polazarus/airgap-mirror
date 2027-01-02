//! `agm sync`: the two phases over every upstream, whatever its kind
//! (B23, R59), and the fetch path every kind uses (DESIGN §3.5).

use std::cell::RefCell;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use agm_core::store::Hash;
use agm_fetch::Engine;
use agm_src_http::{
    BoxBody, FetchError, FetchSpec, Fetcher, Headers, IndexEntry, LfsRequest, fetch_resumable,
    read_body,
};

use crate::dir::Online;
use crate::error::{Error, FetchFailure};
use crate::kind::{Local, Missing, Upstreams};
use crate::record::{CratesDump, NoNetwork, Record, Recording, Replay};

/// What `agm sync` did.
#[derive(Debug, Default)]
pub struct SyncReport {
    /// URLs whose body was fetched and stored.
    pub fetched: u64,
    /// URLs the server said were unchanged.
    pub unchanged: u64,
    /// One message per URL that failed, or per repository that could not
    /// be synced at all (a cargo source, in phase 2a).
    pub failed: Vec<String>,
    /// One line per `cargo` repository, which counts its own steps.
    pub notes: Vec<String>,
}

/// Sync every repository, in two phases (B23, DESIGN §3.5).
///
/// 1. **Metadata**, per upstream, each once for all its views (B19): apt's
///    signatures and indexes, cargo's index files and every view's closure.
/// 2. **Space**: the bytes the data phase still needs, de-duplicated, are
///    checked against the store's free space before any data file.
/// 3. **Data**, view by view, the subset views first, then the full ones,
///    each in the order `agm.toml` declares them: each view's selection is
///    saved as soon as its own files are in, and a file that fails fails
///    that view only. An `http` repository's URLs are its data.
///
/// # Errors
/// Returns an error when a fetch index or the store cannot
/// be read or written, or the data does not fit. A failed URL or view is
/// in the report instead.
pub fn sync(
    online: &Online,
    now: jiff::Timestamp,
    engine: &Engine<impl Fetcher>,
) -> Result<SyncReport, Error> {
    sync_with_github_token(online, now, engine, github_token_from_environment())
}

/// [`sync`], with the fetch-host GitHub token supplied by the caller. The
/// token lives only in this sync's memory; tests use this to avoid changing
/// the process environment. `None` selects decision 44's unauthenticated cap.
///
/// # Errors
/// As [`sync`].
pub fn sync_with_github_token(
    online: &Online,
    now: jiff::Timestamp,
    engine: &Engine<impl Fetcher>,
    github_token: Option<String>,
) -> Result<SyncReport, Error> {
    sync_within_github_token(
        online,
        now,
        engine,
        crate::release::free_space,
        github_token,
    )
}

/// Read `GITHUB_TOKEN` once at sync time. It is never printed or persisted.
pub(crate) fn github_token_from_environment() -> Option<String> {
    std::env::var("GITHUB_TOKEN")
        .ok()
        .filter(|token| !token.is_empty())
}

/// [`sync`], with `free` reading the free space of the store's directory
/// for the space check; the tests give a small one.
///
/// # Errors
/// As [`sync`].
pub fn sync_within(
    online: &Online,
    now: jiff::Timestamp,
    engine: &Engine<impl Fetcher>,
    free: impl FnOnce(&Path) -> Result<u64, Error>,
) -> Result<SyncReport, Error> {
    sync_within_github_token(online, now, engine, free, github_token_from_environment())
}

/// [`sync_within`], with an explicit GitHub token for offline tests.
pub(crate) fn sync_within_github_token(
    online: &Online,
    now: jiff::Timestamp,
    engine: &Engine<impl Fetcher>,
    free: impl FnOnce(&Path) -> Result<u64, Error>,
    github_token: Option<String>,
) -> Result<SyncReport, Error> {
    let upstreams = Upstreams::of(&online.config);
    session(online, engine, github_token, async |fetch| {
        run(online, fetch, now, upstreams, free).await
    })
}

/// The two phases over `upstreams`, each through its kind's
/// [`crate::kind::UpstreamSync`]: nothing here names a kind (R59).
///
/// # Errors
/// As [`sync`].
pub(crate) async fn run(
    online: &Online,
    fetch: &Fetch<'_>,
    now: jiff::Timestamp,
    upstreams: Upstreams<'_>,
    free: impl FnOnce(&Path) -> Result<u64, Error>,
) -> Result<SyncReport, Error> {
    let mut report = SyncReport::default();
    let Upstreams {
        upstreams,
        mut views,
    } = upstreams;
    // The metadata phase, upstream by upstream, in the order their first
    // view comes. An upstream whose metadata failed has no data phase.
    let mut live: Vec<_> = upstreams.into_iter().map(Some).collect();
    for slot in &mut live {
        if let Some(upstream) = slot
            && let Err(error) = upstream.metadata(online, fetch, now).await
        {
            if !error.is_view() {
                return Err(error);
            }
            report.failed.push(error.to_string());
            *slot = None;
        }
    }
    // The space check, before any data file. Two upstreams never list the
    // same data file, so their bytes add up.
    let mut missing = Missing::default();
    for upstream in live.iter().flatten() {
        let more = upstream.missing(online)?;
        missing.bytes += more.bytes;
        missing.unknown += more.unknown;
    }
    check_space(missing, || free(&online.dir), &mut report)?;
    // The data phase: subset views first, then full ones, in file order.
    views.sort_by_key(|view| !view.subset);
    for view in &views {
        if let Some(Some(upstream)) = live.get_mut(view.upstream) {
            upstream.data(online, fetch, &view.id).await?;
        }
    }
    for upstream in live.into_iter().flatten() {
        upstream.finish(&mut report);
    }
    Ok(report)
}

/// The space check between the phases (B23): `missing.bytes` of data files
/// whose size the metadata gives, and `missing.unknown` more whose size it
/// does not (a cargo index gives none), against the free space of the
/// store, which `free` reads only when the bytes are not zero.
///
/// # Errors
/// Returns the refusal, naming both, when the bytes do not fit, or the
/// error of `free`.
fn check_space(
    missing: Missing,
    free: impl FnOnce() -> Result<u64, Error>,
    report: &mut SyncReport,
) -> Result<(), Error> {
    let Missing { bytes, unknown } = missing;
    if unknown > 0 {
        report.notes.push(format!(
            "data phase: {unknown} files whose size the metadata does not give"
        ));
    }
    if bytes == 0 {
        return Ok(());
    }
    let free = free()?;
    if bytes > free {
        return Err(Error::NoSpace {
            needed: bytes,
            free,
        });
    }
    Ok(())
}

/// Run `work` with a [`Fetch`] over `engine` for `online`: on the engine's
/// runtime, one `block_on` for all of it, with the store writer thread the
/// downloads hand their finished files to (decision 39).
pub(crate) fn session<F: Fetcher, T>(
    online: &Online,
    engine: &Engine<F>,
    github_token: Option<String>,
    work: impl AsyncFnOnce(&Fetch<'_>) -> T,
) -> T {
    session_recorded(online, engine, github_token, false, work).0
}

/// [`session`], recording each request when `record` is set (J2).
fn session_recorded<F: Fetcher, T>(
    online: &Online,
    engine: &Engine<F>,
    github_token: Option<String>,
    record: bool,
    work: impl AsyncFnOnce(&Fetch<'_>) -> T,
) -> (T, Option<Record>) {
    std::thread::scope(|scope| {
        let (sender, receiver) = std::sync::mpsc::channel::<Write<'_>>();
        scope.spawn(move || {
            for write in receiver {
                write();
            }
        });
        let session = Session {
            online,
            engine,
            writer: Writer(sender),
        };
        // The writer thread ends with the session, which holds its channel.
        if !record {
            let done = engine.block_on(work(&Fetch {
                via: &session,
                github_token,
            }));
            return (done, None);
        }
        let recording = Recording {
            inner: &session,
            online,
            record: std::sync::Mutex::default(),
        };
        let done = engine.block_on(work(&Fetch {
            via: &recording,
            github_token,
        }));
        (done, Some(recording.into_record()))
    })
}

/// [`sync_with_github_token`], recording every request the sync makes
/// (J2): the fetch host's run. The record names the bodies it used, which
/// the store holds.
///
/// # Errors
/// As [`sync`].
pub fn sync_recording(
    online: &Online,
    now: jiff::Timestamp,
    engine: &Engine<impl Fetcher>,
    github_token: Option<String>,
) -> Result<(SyncReport, Record), Error> {
    let upstreams = Upstreams::of(&online.config);
    let (report, record) = session_recorded(online, engine, github_token, true, async |fetch| {
        run(online, fetch, now, upstreams, crate::release::free_space).await
    });
    Ok((report?, record.unwrap_or_default()))
}

/// [`sync`] with no network, each request answered from `record` and the
/// bodies `online`'s store holds (J2): the sign host's run. The same
/// state, configuration and `now` as the recorded run give the same
/// selections; a request the record lacks fails its view.
///
/// # Errors
/// As [`sync`], and an error when the runtime cannot start.
pub fn sync_replay(
    online: &Online,
    now: jiff::Timestamp,
    record: &Record,
) -> Result<SyncReport, Error> {
    let engine = Engine::new(NoNetwork)
        .map_err(|error| Error::io("starting the replay's runtime", error))?;
    let replay = Replay { online, record };
    let upstreams = Upstreams::of(&online.config);
    engine.block_on(run(
        online,
        &Fetch {
            via: &replay,
            github_token: None,
        },
        now,
        upstreams,
        crate::release::free_space,
    ))
}

/// Fetch one URL into the store outside a sync, as [`Fetch::url`]: `agm
/// verify --online` re-fetching a damaged blob.
///
/// # Errors
/// As [`Fetch::url`].
pub(crate) fn sync_url(
    online: &Online,
    engine: &Engine<impl Fetcher>,
    previous: Option<&IndexEntry>,
    url: &str,
) -> Result<Option<IndexEntry>, Error> {
    session(online, engine, None, async |fetch| {
        fetch.url(previous, url).await
    })
}

/// Fetch one exact generation for online verification, without consulting or
/// changing a newer fetch-index generation. Both identity and length are
/// checked on arrival and the response is bounded while it streams.
///
/// # Errors
/// Returns an error when the fetch, store, hash, or size check fails.
pub(crate) fn sync_url_expected(
    online: &Online,
    engine: &Engine<impl Fetcher>,
    url: &str,
    expected: Hash,
    expected_size: u64,
) -> Result<IndexEntry, Error> {
    session(online, engine, None, async |fetch| {
        let entry = fetch
            .url_bounded(
                None,
                url,
                Some(expected),
                Some(expected_size),
                expected_size,
            )
            .await?
            .ok_or_else(|| Error::upstream(url, "304 without a validator"))?;
        if entry.sha256 != expected || entry.size != expected_size {
            return Err(Error::upstream(
                url,
                format!(
                    "expected {expected}/{expected_size} bytes, got {}/{}",
                    entry.sha256, entry.size
                ),
            ));
        }
        Ok(entry)
    })
}

/// What the kinds fetch through (R59): one sync's engine and store writer,
/// behind an object, so that no kind names a fetcher type.
pub(crate) struct Fetch<'a> {
    via: &'a (dyn Fetching + 'a),
    /// The optional GitHub token for API requests in this sync only.
    github_token: Option<String>,
}

impl Fetch<'_> {
    /// The token for API requests, never for asset downloads.
    pub(crate) fn github_token(&self) -> Option<&str> {
        self.github_token.as_deref()
    }

    /// Each of `jobs` into the store, at most `[sync] fetch_concurrency` at
    /// once per host (B25, DESIGN §3.5) and the engine's cap over all
    /// (decision 39): the results in the order of `jobs`, whose URLs are
    /// distinct (two downloads of one URL would share its partial file).
    /// Which request finishes first changes nothing: each result is for
    /// its own URL, and the store is by content.
    ///
    /// The body of each is hashed as it streams into its partial file;
    /// putting a finished file in the store blocks (redb, a rename), so it
    /// is done on the writer thread, one file at a time, while the other
    /// requests go on.
    pub(crate) async fn urls(&self, jobs: &[UrlJob]) -> Vec<UrlResult> {
        self.via.urls(jobs, None).await
    }

    /// [`Fetch::urls`], each body refused past `max_size` bytes while it
    /// streams: for pages whose size is not published in advance.
    pub(crate) async fn urls_within(&self, jobs: &[UrlJob], max_size: u64) -> Vec<UrlResult> {
        self.via.urls(jobs, Some(max_size)).await
    }

    /// One URL into the store: `None` when it is unchanged, and on a
    /// failed fetch the HTTP status when a response had one, so a caller can
    /// tell a `404` from other failures (the apt sync tries the next listed
    /// compression on a `404`, `docs/refs/apt.md` §4.3).
    ///
    /// An interrupted download leaves its bytes in `tmp/partial/`, and the
    /// next sync continues it with `Range` and `If-Range` (DESIGN §3.5).
    /// When the server will not continue it, because the object changed or
    /// the server ignores ranges, the download starts over at once.
    pub(crate) async fn url_status(&self, previous: Option<&IndexEntry>, url: &str) -> UrlResult {
        let job = UrlJob {
            url: url.to_string(),
            previous: previous.cloned(),
            expected: None,
            expected_size: None,
            signed: None,
        };
        self.urls(std::slice::from_ref(&job))
            .await
            .pop()
            .unwrap_or_else(|| Err(not_fetched(url, "not fetched").into()))
    }

    /// [`Self::url_status`].
    ///
    /// # Errors
    /// As [`UrlResult`].
    pub(crate) async fn url(
        &self,
        previous: Option<&IndexEntry>,
        url: &str,
    ) -> Result<Option<IndexEntry>, Error> {
        self.url_status(previous, url).await
    }

    /// One URL with expected identity/length and a hard streaming byte bound.
    /// `None` means a validated 304; the caller supplies the previous entry.
    pub(crate) async fn url_bounded(
        &self,
        previous: Option<&IndexEntry>,
        url: &str,
        expected: Option<Hash>,
        expected_size: Option<u64>,
        max_size: u64,
    ) -> UrlResult {
        self.via
            .url_bounded(previous, url, expected, expected_size, max_size)
            .await
    }

    /// One request outside the fetch path, its body read by the caller:
    /// the crates.io dump, which is streamed and never stored, and the LFS
    /// batch API. Neither is recorded, and a replay refuses it
    /// (`crate::record`).
    ///
    /// # Errors
    /// Returns the error of the fetcher.
    pub(crate) async fn get<'s>(
        &'s self,
        spec: &'s FetchSpec,
    ) -> Result<(Headers, BoxBody<'s>), FetchError> {
        self.via.get(spec).await
    }

    /// One request outside the fetch path, its body read whole, up to
    /// `max_size` bytes, and recorded with its status and the headers a
    /// sync reads: a GitHub API answer.
    ///
    /// # Errors
    /// Returns the error of the fetcher, or `InvalidData` past `max_size`.
    pub(crate) async fn get_recorded(
        &self,
        spec: &FetchSpec,
        max_size: usize,
    ) -> Result<(Headers, Vec<u8>), FetchError> {
        self.via.get_recorded(spec, max_size).await
    }

    /// In a replay, what cargo derived from the crates.io dump on the
    /// fetch host (decision 69); `None` otherwise.
    pub(crate) fn crates_dump(&self) -> Option<CratesDump> {
        self.via.crates_dump()
    }

    /// Record what cargo derived from the dump at `url`.
    pub(crate) fn note_crates_dump(&self, url: &str, dump: &CratesDump) {
        self.via.note_crates_dump(url, dump);
    }
}

/// What [`Fetch`] calls, without the fetcher's type: a live session, or
/// the recording and the replay of `crate::record`.
pub(crate) trait Fetching {
    /// [`Fetch::urls`] and [`Fetch::urls_within`].
    fn urls<'s>(&'s self, jobs: &'s [UrlJob], max_size: Option<u64>) -> Local<'s, Vec<UrlResult>>;
    /// [`Fetch::url_bounded`].
    fn url_bounded<'s>(
        &'s self,
        previous: Option<&'s IndexEntry>,
        url: &'s str,
        expected: Option<Hash>,
        expected_size: Option<u64>,
        max_size: u64,
    ) -> Local<'s, UrlResult>;
    /// [`Fetch::get`].
    fn get<'s>(
        &'s self,
        spec: &'s FetchSpec,
    ) -> Local<'s, Result<(Headers, BoxBody<'s>), FetchError>>;
    /// [`Fetch::get_recorded`].
    fn get_recorded<'s>(
        &'s self,
        spec: &'s FetchSpec,
        max_size: usize,
    ) -> Local<'s, Result<(Headers, Vec<u8>), FetchError>>;
    /// [`Fetch::crates_dump`].
    fn crates_dump(&self) -> Option<CratesDump>;
    /// [`Fetch::note_crates_dump`].
    fn note_crates_dump(&self, url: &str, dump: &CratesDump);
}

/// One sync's engine and store writer.
struct Session<'w, F> {
    online: &'w Online,
    engine: &'w Engine<F>,
    writer: Writer<'w>,
}

impl<F: Fetcher> Fetching for Session<'_, F> {
    fn urls<'s>(&'s self, jobs: &'s [UrlJob], max_size: Option<u64>) -> Local<'s, Vec<UrlResult>> {
        Box::pin(self.engine.batch(
            jobs,
            self.online.config.fetch_concurrency,
            |job| agm_fetch::host_of(&job.url),
            move |job| {
                // A server that signs its URLs may be anyone's.
                let limit = max_size.or(job.signed.as_ref().and(job.expected_size));
                fetch_url_limited(self.online, self.engine.fetcher(), &self.writer, job, limit)
            },
        ))
    }

    fn url_bounded<'s>(
        &'s self,
        previous: Option<&'s IndexEntry>,
        url: &'s str,
        expected: Option<Hash>,
        expected_size: Option<u64>,
        max_size: u64,
    ) -> Local<'s, UrlResult> {
        Box::pin(async move {
            let job = UrlJob {
                url: url.to_string(),
                previous: previous.cloned(),
                expected,
                expected_size,
                signed: None,
            };
            fetch_url_limited(
                self.online,
                self.engine.fetcher(),
                &self.writer,
                &job,
                Some(max_size),
            )
            .await
        })
    }

    fn get<'s>(
        &'s self,
        spec: &'s FetchSpec,
    ) -> Local<'s, Result<(Headers, BoxBody<'s>), FetchError>> {
        Box::pin(self.engine.fetcher().get(spec))
    }

    fn get_recorded<'s>(
        &'s self,
        spec: &'s FetchSpec,
        max_size: usize,
    ) -> Local<'s, Result<(Headers, Vec<u8>), FetchError>> {
        Box::pin(async move {
            let (headers, mut body) = self.engine.fetcher().get(spec).await?;
            let mut bytes = Vec::new();
            let mut buf = [0u8; 16 * 1024];
            loop {
                let count = read_body(&mut body, &mut buf)
                    .await
                    .map_err(|error| FetchError::Io(error.kind()))?;
                if count == 0 {
                    break;
                }
                if bytes.len() + count > max_size {
                    return Err(FetchError::Io(std::io::ErrorKind::InvalidData));
                }
                bytes.extend_from_slice(&buf[..count]);
            }
            Ok((headers, bytes))
        })
    }

    fn crates_dump(&self) -> Option<CratesDump> {
        None
    }

    fn note_crates_dump(&self, _url: &str, _dump: &CratesDump) {}
}

/// One store write, for the writer thread.
type Write<'a> = Box<dyn FnOnce() + Send + 'a>;

/// The channel to the store writer thread of a [`session`].
struct Writer<'a>(std::sync::mpsc::Sender<Write<'a>>);

impl<'a> Writer<'a> {
    /// Run `work` on the writer thread and give its result: `None` when
    /// the thread has stopped.
    async fn run<T: Send + 'a>(&self, work: impl FnOnce() -> T + Send + 'a) -> Option<T> {
        let (done, result) = tokio::sync::oneshot::channel();
        self.0
            .send(Box::new(move || {
                let _ = done.send(work());
            }))
            .ok()?;
        result.await.ok()
    }
}

/// What [`Fetch::url_status`] gives for one URL. A failure of the upstream,
/// or a body refused, is an [`Error::Fetch`]; one of this machine keeps its
/// own type ([`Error::is_local`]), so that no kind reports it as a view's
/// (R82).
pub(crate) type UrlResult = Result<Option<IndexEntry>, Error>;

/// One URL for [`Fetch::urls`].
pub(crate) struct UrlJob {
    /// The URL.
    pub url: String,
    /// Its fetch index entry, for the validators.
    pub previous: Option<IndexEntry>,
    /// The SHA-256 its body must have, when published in advance (an apt
    /// `pool/` file, B6): a body that does not hash to it is refused and
    /// never stored (DESIGN §3.5, "Check on arrival").
    pub expected: Option<Hash>,
    /// The byte length its complete body must have, when published.
    pub expected_size: Option<u64>,
    /// Set when the URL may hold a credential (G8).
    pub signed: Option<SignedUrl>,
}

impl UrlJob {
    /// A job for `url` with its fetch index entry, nothing known in
    /// advance.
    pub(crate) fn plain(url: &str, previous: Option<IndexEntry>) -> Self {
        Self {
            url: url.to_string(),
            previous,
            expected: None,
            expected_size: None,
            signed: None,
        }
    }
}

/// What stands for a URL that is used once, and neither logged nor stored.
pub(crate) struct SignedUrl {
    /// The name of the file in messages, partial files and results: the
    /// same at each sync, so a download is resumed under another URL.
    pub name: String,
    /// The headers to send with the first request.
    pub headers: Vec<(String, String)>,
}

impl SignedUrl {
    /// What the request for it needs.
    fn request(&self) -> LfsRequest {
        LfsRequest {
            body: None,
            headers: self.headers.clone(),
        }
    }
}

/// A failure of `url` that no response caused.
pub(crate) fn not_fetched(url: &str, message: &str) -> FetchFailure {
    FetchFailure {
        url: url.to_string(),
        status: None,
        message: message.to_string(),
    }
}

/// Fetch one job into the store: `None` when it is unchanged.
///
/// An interrupted download leaves its bytes in `tmp/partial/`, and the next
/// sync continues it with `Range` and `If-Range` (DESIGN §3.5). When the
/// server will not continue it, because the object changed or the server
/// ignores ranges, the download starts over at once. The body is hashed as
/// it streams in; the store write goes through `writer`.
///
/// A body above `max_size` is refused while it streams, rather than after an
/// unbounded response has reached the disk.
///
/// # Errors
/// As [`UrlResult`]: an [`Error::Fetch`] has the HTTP status when a response
/// had one, and none for a body that does not hash to the job's `expected`.
async fn fetch_url_limited<'w>(
    online: &'w Online,
    fetcher: &impl Fetcher,
    writer: &Writer<'w>,
    job: &UrlJob,
    max_size: Option<u64>,
) -> UrlResult {
    let url = job
        .signed
        .as_ref()
        .map_or(job.url.as_str(), |signed| signed.name.as_str());
    let (expected, expected_size) = (job.expected, job.expected_size);
    let failure = |status: Option<u16>, message: String| {
        Error::Fetch(FetchFailure {
            url: url.to_string(),
            status,
            message,
        })
    };
    // The validators are only worth sending when the blob they stand for
    // is still in the store.
    let known = match &job.previous {
        Some(entry) if online.store.contains(&entry.sha256)? => {
            let actual = online
                .store
                .size(&entry.sha256)?
                .ok_or_else(|| Error::state(url, "the indexed blob disappeared"))?;
            if actual != entry.size {
                return Err(Error::state(
                    url,
                    format!(
                        "the indexed blob size {actual} did not match its cache entry {}",
                        entry.size
                    ),
                ));
            }
            if let Some(limit) = max_size
                && actual > limit
            {
                return Err(failure(None, size_limit(limit)));
            }
            Some(entry)
        }
        _ => None,
    };
    let partial = Partial::of(online, url)?;
    let resume = partial.held();
    let get = Get {
        online,
        fetcher,
        writer,
        known,
        url,
        job,
        expected,
        expected_size,
        max_size,
    };
    let result = match get.attempt(&partial, resume).await {
        Err(Failure::Fetch(FetchError::RangeIgnored)) => get.attempt(&partial, None).await,
        other => other,
    };
    match result {
        Ok(entry) => {
            partial.discard();
            Ok(entry)
        }
        // A transfer that broke off is continued by the next sync.
        Err(Failure::Fetch(error @ FetchError::Io(_))) => Err(failure(None, error.to_string())),
        // So is one this machine could not write, as when its disk is full.
        Err(Failure::Local(error)) => Err(error),
        Err(failed) => {
            partial.discard();
            Err(match failed {
                Failure::Fetch(FetchError::Status { status }) => {
                    failure(Some(status), FetchError::Status { status }.to_string())
                }
                Failure::Fetch(error) => failure(None, error.to_string()),
                Failure::Refused(message) => failure(None, message),
                Failure::Local(error) => error,
            })
        }
    }
}

/// Why one download attempt failed.
enum Failure {
    /// The fetch itself.
    Fetch(FetchError),
    /// A response that is not what was published, or is over its bound.
    Refused(String),
    /// This machine: the partial file or the store.
    Local(Error),
}

/// The message of a hard response-size bound.
fn size_limit(limit: u64) -> String {
    format!("the body exceeds the {limit} byte limit")
}

/// Why this side stopped a transfer. [`fetch_resumable`] reports a failed
/// write or read of the partial file as it reports a broken connection, by
/// the kind alone; what was noted here tells them apart.
#[derive(Default)]
struct Stopped(RefCell<Option<Failure>>);

impl Stopped {
    /// Note that `error` stopped the transfer while doing `what`, and give
    /// the error to return.
    fn local(&self, what: impl Into<String>, error: std::io::Error) -> std::io::Error {
        let kind = error.kind();
        *self.0.borrow_mut() = Some(Failure::Local(Error::io(what, error)));
        kind.into()
    }

    /// Note that the body is over its bound of `limit` bytes.
    fn too_large(&self, limit: u64) -> std::io::Error {
        *self.0.borrow_mut() = Some(Failure::Refused(size_limit(limit)));
        std::io::ErrorKind::InvalidData.into()
    }
}

/// The bytes already held of a resumed download, read for the hash.
struct Held<'a> {
    inner: std::io::Take<fs::File>,
    path: &'a Path,
    stopped: &'a Stopped,
}

impl std::io::Read for Held<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buffer).map_err(|error| {
            self.stopped
                .local(format!("reading {}", self.path.display()), error)
        })
    }
}

/// A sink that counts the complete object, including a resumed prefix, and
/// refuses the write that would cross its bound.
struct BoundedSink<'a, W> {
    inner: W,
    path: &'a Path,
    stopped: &'a Stopped,
    size: u64,
    limit: u64,
}

impl<W: std::io::Write> std::io::Write for BoundedSink<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let offered = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if self.size.saturating_add(offered) > self.limit {
            return Err(self.stopped.too_large(self.limit));
        }
        let written = match self.inner.write(bytes) {
            Ok(written) => written,
            // Not a failure: the caller writes again.
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => return Err(error),
            Err(error) => {
                let what = format!("writing {}", self.path.display());
                return Err(self.stopped.local(what, error));
            }
        };
        self.size = self
            .size
            .saturating_add(u64::try_from(written).unwrap_or(u64::MAX));
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// What one attempt at a URL needs.
struct Get<'a, 'w, F> {
    online: &'w Online,
    fetcher: &'a F,
    writer: &'a Writer<'w>,
    /// The fetch index entry whose validators are sent.
    known: Option<&'a IndexEntry>,
    /// What the file is called: its URL, unless that is a signed one.
    url: &'a str,
    /// The job, for the URL to ask.
    job: &'a UrlJob,
    expected: Option<Hash>,
    /// The published complete byte length, checked before the store write.
    expected_size: Option<u64>,
    /// A hard complete-body bound, enforced by the streaming sink.
    max_size: Option<u64>,
}

impl<F: Fetcher> Get<'_, '_, F> {
    /// A 304 is valid only for the same published identity and length.
    fn check_not_modified(&self, known: Option<&IndexEntry>) -> Result<(), Failure> {
        let Some(known) = known else {
            return Err(Failure::Refused("304 without a validator".to_string()));
        };
        // A validator proves only that the old bytes are unchanged. If
        // upstream published a different digest or size, 304 must not make
        // the new selection appear unchanged.
        if let Some(expected) = self.expected
            && expected != known.sha256
        {
            return Err(Failure::Refused(format!(
                "304 but the published SHA-256 changed from {} to {expected}",
                known.sha256
            )));
        }
        if let Some(expected) = self.expected_size
            && expected != known.size
        {
            return Err(Failure::Refused(format!(
                "304 but the published size changed from {} to {expected}",
                known.size
            )));
        }
        Ok(())
    }

    /// Check the complete body's published and hard-bounded lengths.
    fn check_size(&self, size: u64) -> Result<(), Failure> {
        if let Some(expected) = self.expected_size
            && size != expected
        {
            return Err(Failure::Refused(format!(
                "the body size {size} did not match the published size {expected}"
            )));
        }
        if let Some(limit) = self.max_size
            && size > limit
        {
            return Err(Failure::Refused(size_limit(limit)));
        }
        Ok(())
    }

    /// Fetch the URL once into the partial file, from offset `resume.held`
    /// when resuming, and store it when complete.
    async fn attempt(
        &self,
        partial: &Partial,
        resume: Option<Resume>,
    ) -> Result<Option<IndexEntry>, Failure> {
        let (url, known) = (self.url, self.known);
        let (range_from, if_range) = match resume {
            Some(resume) => (resume.held, Some(resume.validator)),
            None => (0, None),
        };
        if self.max_size.is_some_and(|limit| range_from > limit) {
            return Err(Failure::Refused(format!(
                "the partial body exceeds the {} byte limit",
                self.max_size.unwrap_or(0)
            )));
        }
        let spec = FetchSpec {
            url: self.job.url.clone(),
            etag: known.and_then(|entry| entry.etag.clone()),
            last_modified: known.and_then(|entry| entry.last_modified.clone()),
            expected_sha256: self.expected,
            range_from,
            if_range,
            github: None,
            lfs: self.job.signed.as_ref().map(SignedUrl::request),
        };
        let path = partial.data.as_path();
        let local = |what: &str, error: std::io::Error| {
            Failure::Local(Error::io(format!("{what} {}", path.display()), error))
        };
        let mut file = if range_from > 0 {
            fs::OpenOptions::new().append(true).open(&partial.data)
        } else {
            fs::File::create(&partial.data)
        }
        .map_err(|error| local("opening", error))?;
        let stopped = Stopped::default();
        let existing = Held {
            inner: fs::File::open(path)
                .map_err(|error| local("opening", error))?
                .take(range_from),
            path,
            stopped: &stopped,
        };
        let response = {
            let mut sink = BoundedSink {
                inner: &mut file,
                path,
                stopped: &stopped,
                size: range_from,
                limit: self.max_size.unwrap_or(u64::MAX),
            };
            fetch_resumable(self.fetcher, &spec, existing, &mut sink, |headers| {
                if let Some(limit) = self.max_size
                    && let Some(length) = headers.content_length
                    && range_from.saturating_add(length) > limit
                {
                    return Err(stopped.too_large(limit));
                }
                partial.record(url, headers).map_err(|error| {
                    stopped.local(format!("writing {}", partial.meta.display()), error)
                })
            })
            .await
        };
        // Whatever arrived stays on disk for the next attempt.
        file.sync_all().map_err(|error| local("syncing", error))?;
        drop(file);
        let response =
            response.map_err(|error| stopped.0.take().unwrap_or(Failure::Fetch(error)))?;
        if response.not_modified {
            self.check_not_modified(known)?;
            return Ok(None);
        }
        self.check_size(response.size)?;
        let store = &self.online.store;
        let (sha256, size, data) = (response.sha256, response.size, partial.data.clone());
        self.writer
            .run(move || -> Result<(), Error> {
                // A file the store keeps as a file is moved there, not
                // copied: a large `pool/` file never takes twice its size on
                // disk (B6).
                if size >= agm_core::store::DEFAULT_INLINE_MAX as u64 {
                    store.adopt_file(&sha256, &data)?;
                } else {
                    let reader = fs::File::open(&data)
                        .map_err(|error| Error::io(format!("opening {}", data.display()), error))?;
                    store.insert_reader(&sha256, Some(size), reader)?;
                }
                Ok(())
            })
            .await
            .unwrap_or_else(|| {
                let stopped = std::io::Error::other("the store writer stopped");
                Err(Error::io(format!("storing {url}"), stopped))
            })
            .map_err(|error| {
                // Complete, so there is nothing for a range to continue.
                partial.discard();
                Failure::Local(error)
            })?;
        Ok(Some(IndexEntry {
            url: url.to_string(),
            etag: response.headers.etag,
            last_modified: response.headers.last_modified,
            sha256: response.sha256,
            size: response.size,
        }))
    }
}

/// The download of one URL in progress, under `tmp/partial/`: the bytes
/// so far, and beside them the validator of the response that sent them.
struct Partial {
    /// The bytes received so far.
    data: PathBuf,
    /// The URL and validator, as [`PartialMeta`] JSON.
    meta: PathBuf,
}

/// What a resumed request needs: how much is held and the validator to
/// send as `If-Range`.
struct Resume {
    held: u64,
    validator: String,
}

/// The sidecar of a partial download.
#[derive(serde::Serialize, serde::Deserialize)]
struct PartialMeta {
    /// The URL, to tell a hash collision of names from the real thing.
    url: String,
    /// A strong `ETag` or, failing that, the `Last-Modified` of the
    /// response that started the download.
    validator: String,
}

impl Partial {
    /// The partial download of `url`, named by the URL's SHA-256.
    fn of(online: &Online, url: &str) -> Result<Self, Error> {
        let dir = online.tmp().join("partial");
        fs::create_dir_all(&dir)
            .map_err(|error| Error::io(format!("creating {}", dir.display()), error))?;
        let name = Hash::of(url.as_bytes()).to_hex();
        Ok(Self {
            data: dir.join(&name),
            meta: dir.join(format!("{name}.json")),
        })
    }

    /// What can be resumed: something held, with a validator recorded for
    /// this URL. Anything else is thrown away.
    fn held(&self) -> Option<Resume> {
        let held = fs::metadata(&self.data).map_or(0, |meta| meta.len());
        let meta = fs::read(&self.meta)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<PartialMeta>(&bytes).ok());
        match meta {
            Some(meta) if held > 0 => Some(Resume {
                held,
                validator: meta.validator,
            }),
            _ => {
                self.discard();
                None
            }
        }
    }

    /// Record the validator of a response about to be written, or forget
    /// any: without one, a server cannot promise that a later range
    /// continues the same object, so the download is not resumable.
    fn record(&self, url: &str, headers: &Headers) -> std::io::Result<()> {
        let strong_etag = headers.etag.clone().filter(|etag| !etag.starts_with("W/"));
        match strong_etag.or_else(|| headers.last_modified.clone()) {
            Some(validator) => {
                let meta = PartialMeta {
                    url: url.to_string(),
                    validator,
                };
                fs::write(&self.meta, serde_json::to_vec(&meta)?)
            }
            None => match fs::remove_file(&self.meta) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            },
        }
    }

    /// Remove the partial download.
    fn discard(&self) {
        let _ = fs::remove_file(&self.meta);
        let _ = fs::remove_file(&self.data);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::io::{self, Read};

    use agm_src_http::{BoxBody, ReadBody};
    use agm_testutil::TestDir;

    use super::*;

    const URL: &str = "https://example.org/tool.tar.gz";

    /// One scripted answer: headers, a body, and the byte after which
    /// the connection breaks, if it does.
    type Answer = (Headers, Vec<u8>, Option<usize>);

    /// A fetcher that plays scripted answers in order and keeps the
    /// requests.
    struct Scripted {
        answers: RefCell<Vec<Answer>>,
        calls: RefCell<Vec<FetchSpec>>,
    }

    impl Scripted {
        fn new(answers: Vec<Answer>) -> Self {
            Self {
                answers: RefCell::new(answers),
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl Fetcher for Scripted {
        fn get(
            &self,
            spec: &FetchSpec,
        ) -> impl Future<Output = Result<(Headers, BoxBody<'_>), FetchError>> {
            self.calls.borrow_mut().push(spec.clone());
            let (headers, body, breaks) = self.answers.borrow_mut().remove(0);
            let cut = breaks.unwrap_or(body.len());
            let rest: Box<dyn Read> = match breaks {
                Some(_) => Box::new(Broken),
                None => Box::new(io::empty()),
            };
            let body = io::Cursor::new(body[..cut].to_vec()).chain(rest);
            std::future::ready(Ok((headers, Box::pin(ReadBody(body)) as BoxBody<'_>)))
        }
    }

    /// Sync `online` at [`now`] through an engine over `fetcher`.
    fn run(online: &Online, fetcher: &impl Fetcher) -> Result<SyncReport, Error> {
        sync(online, now(), &Engine::new(fetcher).unwrap())
    }

    /// A connection that broke off.
    struct Broken;

    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::ConnectionReset, "reset"))
        }
    }

    /// The fixed time every sync in these tests runs at.
    fn now() -> jiff::Timestamp {
        "2026-12-07T00:00:00Z".parse().expect("a time")
    }

    fn answer(status: u16, etag: Option<&str>, range_start: Option<u64>, body: &[u8]) -> Answer {
        let headers = Headers {
            etag: etag.map(ToString::to_string),
            last_modified: None,
            content_length: Some(body.len() as u64),
            range_start,
            status,
            extra: BTreeMap::default(),
        };
        (headers, body.to_vec(), None)
    }

    /// An online directory with one `http` repository, and the guard that
    /// removes it.
    fn online(tag: &str) -> (TestDir, Online) {
        let dir = TestDir::new(&format!("sync-{tag}"));
        fs::write(
            dir.join(crate::config::CONFIG_FILE),
            format!("[repository.tools]\nkind = \"http\"\nurls = [\"{URL}\"]\n"),
        )
        .unwrap();
        let online = Online::open(&dir).unwrap();
        (dir, online)
    }

    fn body() -> Vec<u8> {
        (0..5000u32).map(|i| (i % 251) as u8).collect()
    }

    fn partial_files(online: &Online) -> usize {
        fs::read_dir(online.tmp().join("partial")).unwrap().count()
    }

    /// A fake upstream for B23: answers by URL, `404` for any other, and
    /// keeps each URL asked with the selections saved when it was.
    struct ByUrl {
        files: BTreeMap<String, Vec<u8>>,
        online: PathBuf,
        calls: RefCell<Vec<(String, Vec<String>)>>,
    }

    impl Fetcher for ByUrl {
        fn get(
            &self,
            spec: &FetchSpec,
        ) -> impl Future<Output = Result<(Headers, BoxBody<'_>), FetchError>> {
            let mut saved: Vec<String> = fs::read_dir(self.online.join("selection")).map_or_else(
                |_| Vec::new(),
                |entries| {
                    entries
                        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                        .collect()
                },
            );
            saved.sort();
            self.calls.borrow_mut().push((spec.url.clone(), saved));
            let (headers, body, _) = match self.files.get(&spec.url) {
                Some(body) => answer(200, None, None, body),
                None => answer(404, None, None, b""),
            };
            std::future::ready(Ok((
                headers,
                Box::pin(ReadBody(io::Cursor::new(body))) as BoxBody<'_>,
            )))
        }
    }

    /// The `.crate` file of `name` `version`, and its index line.
    fn crate_file(name: &str, version: &str) -> (String, Vec<u8>, String) {
        let body = format!("{name}-{version}").into_bytes();
        let line = format!(
            r#"{{"name":"{name}","vers":"{version}","deps":[],"cksum":"{}","features":{{}},"yanked":false}}"#,
            Hash::of(&body).to_hex()
        );
        (
            format!("https://static.crates.io/crates/{name}/{version}/download"),
            body,
            line,
        )
    }

    /// An online directory with an `http` repository declared first, then
    /// two cargo views whose ids sort the other way, and an upstream that
    /// serves `aa` 1.0.0 and the `bb` versions given, the last of which
    /// is not served when `bb_gone`.
    fn two_phases(dir: &Path, bb: &[&str], bb_gone: bool) -> (Online, ByUrl) {
        fs::write(
            dir.join(crate::config::CONFIG_FILE),
            format!(
                "[repository.tools]\nkind = \"http\"\nurls = [\"{URL}\"]\n\n\
                 [repository.zz]\nkind = \"cargo\"\npins = [\"aa@1\"]\n\n\
                 [repository.ab]\nfrom = \"zz\"\npins = [\"bb@1\"]\n"
            ),
        )
        .unwrap();
        let online = Online::open(dir).unwrap();
        let mut files = BTreeMap::new();
        files.insert(
            "https://index.crates.io/config.json".to_string(),
            br#"{"dl":"https://static.crates.io/crates","api":"https://crates.io"}"#.to_vec(),
        );
        files.insert(URL.to_string(), body());
        let (url, body, line) = crate_file("aa", "1.0.0");
        files.insert(url, body);
        files.insert(
            "https://index.crates.io/2/aa".to_string(),
            format!("{line}\n").into_bytes(),
        );
        let mut index = String::new();
        for (at, version) in bb.iter().enumerate() {
            let (url, body, line) = crate_file("bb", version);
            if !(bb_gone && at + 1 == bb.len()) {
                files.insert(url, body);
            }
            index.push_str(&line);
            index.push('\n');
        }
        files.insert(
            "https://index.crates.io/2/bb".to_string(),
            index.into_bytes(),
        );
        let fetcher = ByUrl {
            files,
            online: dir.to_path_buf(),
            calls: RefCell::new(Vec::new()),
        };
        (online, fetcher)
    }

    use crate::testing::{carry, written};

    #[test]
    fn a_recorded_sync_replays_to_the_same_selections() {
        let (fetch_dir, sign_dir) = (TestDir::new("sync-rec-a"), TestDir::new("sync-rec-b"));
        let (fetch_host, fetcher) = two_phases(&fetch_dir, &["1.0.0"], false);
        let (sign_host, _) = two_phases(&sign_dir, &["1.0.0"], false);
        let engine = Engine::new(&fetcher).unwrap();
        let record = crate::testing::assert_replays(&fetch_host, &sign_host, &engine, now());
        assert!(
            record
                .requests()
                .contains_key("https://index.crates.io/2/bb")
        );
        assert!(written(&fetch_dir).contains_key("selection/ab.json"));
    }

    /// `agm candidate` writes the recorded sync, the configuration and
    /// starting state, the seed's transitions, and each blob they need by
    /// its hash; it records no transition (protocol §9.5, J3).
    #[test]
    fn a_candidate_holds_the_run_and_its_blobs() {
        use crate::candidate::{self, Export};
        let (fetch_dir, out) = (TestDir::new("sync-cand-a"), TestDir::new("sync-cand-b"));
        let (fetch_host, fetcher) = two_phases(&fetch_dir, &["1.0.0"], false);
        let engine = Engine::new(&fetcher).unwrap();
        let state = candidate::state_digests(&fetch_host).unwrap();
        let written = candidate::write(
            &fetch_host,
            &Export::Seed,
            "2026-12-01T00:00:00Z",
            &engine,
            &out,
        )
        .unwrap();
        assert!(
            written.report.failed.is_empty(),
            "{:?}",
            written.report.failed
        );
        let bytes = fs::read(written.path.join(candidate::CANDIDATE_FILE)).unwrap();
        let id = &agm_core::store::Hash::of(&bytes).to_hex()[..16];
        assert_eq!(written.path, out.join(format!("candidate-{id}")));
        let read = candidate::read(bytes.as_slice()).unwrap();
        assert_eq!(read, written.candidate);
        assert_eq!(read.state, state, "the state before the sync");
        assert_eq!(
            read.config
                .iter()
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>(),
            ["agm.toml"]
        );
        let repositories: Vec<&str> = read
            .transitions
            .iter()
            .map(|t| t.repository.as_str())
            .collect();
        assert_eq!(repositories, ["ab", "tools", "zz"]);
        assert!(
            read.record
                .requests()
                .contains_key("https://index.crates.io/2/bb")
        );
        let mut count = 0;
        for entry in fs::read_dir(written.path.join("blobs")).unwrap() {
            for blob in fs::read_dir(entry.unwrap().path()).unwrap() {
                let blob = blob.unwrap();
                let name = blob.file_name().into_string().unwrap();
                assert_eq!(
                    agm_core::store::Hash::of(&fs::read(blob.path()).unwrap()).to_hex(),
                    name
                );
                count += 1;
            }
        }
        assert_eq!(count, written.blobs.0);
        assert!(count > 3, "{count}");
        // A candidate records no transition and no release.
        for repository in repositories {
            let history = fetch_host.store.history(repository).unwrap().unwrap();
            assert!(history.transitions.is_empty(), "{repository}");
        }
    }

    /// A copy of the candidate `from` at `to`, changed by `edit`.
    fn variant(from: &Path, to: &Path, edit: impl FnOnce(&Path)) -> PathBuf {
        fn copy(from: &Path, to: &Path) {
            fs::create_dir_all(to).unwrap();
            for entry in fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let target = to.join(entry.file_name());
                if entry.path().is_dir() {
                    copy(&entry.path(), &target);
                } else {
                    fs::copy(entry.path(), target).unwrap();
                }
            }
        }
        copy(from, to);
        edit(to);
        to.to_path_buf()
    }

    /// Rewrite the candidate.json of `dir` through `edit`.
    fn edit_candidate(dir: &Path, edit: impl FnOnce(&mut crate::candidate::Candidate)) {
        let path = dir.join(crate::candidate::CANDIDATE_FILE);
        let mut candidate = crate::candidate::read(fs::File::open(&path).unwrap()).unwrap();
        edit(&mut candidate);
        fs::write(&path, crate::candidate::to_bytes(&candidate).unwrap()).unwrap();
    }

    /// Put `bytes` in the candidate `dir`'s `blobs/`.
    fn add_blob(dir: &Path, bytes: &[u8]) -> agm_core::store::Hash {
        let hash = agm_core::store::Hash::of(bytes);
        let hex = hash.to_hex();
        fs::create_dir_all(dir.join("blobs").join(&hex[..2])).unwrap();
        fs::write(dir.join("blobs").join(&hex[..2]).join(&hex), bytes).unwrap();
        hash
    }

    /// Changed copies of the candidate `honest` in `out`: what each
    /// changes, its directory, and what its refusal says.
    fn refused_variants(honest: &Path, out: &Path) -> Vec<(&'static str, PathBuf, &'static str)> {
        vec![
            (
                "an extra blob",
                variant(honest, &out.join("extra"), |dir| {
                    add_blob(dir, b"smuggled");
                }),
                "which nothing carries",
            ),
            (
                "a changed input",
                variant(honest, &out.join("input"), |dir| {
                    let forged = b"{\"name\":\"bb\"}\n";
                    let hash = add_blob(dir, forged);
                    edit_candidate(dir, |candidate| {
                        let mut requests = candidate.record.requests().clone();
                        let old = requests.insert(
                            "https://index.crates.io/2/bb".to_string(),
                            crate::record::Outcome::Body {
                                sha256: hash,
                                size: forged.len() as u64,
                                etag: None,
                                last_modified: None,
                            },
                        );
                        let Some(crate::record::Outcome::Body { sha256, .. }) = old else {
                            panic!("{old:?}");
                        };
                        let hex = sha256.to_hex();
                        fs::remove_file(dir.join("blobs").join(&hex[..2]).join(&hex)).unwrap();
                        candidate.record = crate::record::Record::from_requests(requests);
                    });
                }),
                "ab: the rebuild gives",
            ),
            (
                "a foreign base",
                variant(honest, &out.join("base"), |dir| {
                    edit_candidate(dir, |candidate| {
                        candidate.transitions[0].bases = vec![Some(agm_core::volume::Base {
                            seq: 1,
                            root: agm_core::store::Hash::of(b"elsewhere"),
                        })];
                    });
                }),
                "is not one this host signed",
            ),
            (
                "a blob not its name",
                variant(honest, &out.join("tampered"), |dir| {
                    let prefix = fs::read_dir(dir.join("blobs"))
                        .unwrap()
                        .next()
                        .unwrap()
                        .unwrap();
                    let blob = fs::read_dir(prefix.path())
                        .unwrap()
                        .next()
                        .unwrap()
                        .unwrap();
                    fs::write(blob.path(), b"tampered").unwrap();
                }),
                "hash",
            ),
        ]
    }

    /// The sign host rebuilds a candidate (J4): an honest one is accepted
    /// and leaves it in the fetch host's state; each refusal names what
    /// differs and leaves its state as it was.
    #[test]
    fn a_sign_host_accepts_an_honest_candidate_and_refuses_a_changed_one() {
        use crate::candidate::{self, Export};
        use crate::check::check;
        let (fetch_dir, sign_dir) = (TestDir::new("check-a"), TestDir::new("check-b"));
        let out = TestDir::new("check-out");
        let (fetch_host, fetcher) = two_phases(&fetch_dir, &["1.0.0"], false);
        let (sign_host, _) = two_phases(&sign_dir, &["1.0.0"], false);
        let engine = Engine::new(&fetcher).unwrap();
        let at = "2026-12-01T00:00:00Z";
        let honest = candidate::write(&fetch_host, &Export::Seed, at, &engine, &out)
            .unwrap()
            .path;
        let before = candidate::state_digests(&sign_host).unwrap();
        let refusals = refused_variants(&honest, &out);
        for (what, dir, expected) in refusals {
            let error = check(&sign_host, &dir, at).expect_err(what).to_string();
            assert!(error.contains(expected), "{what}: {error}");
            assert_eq!(
                candidate::state_digests(&sign_host).unwrap(),
                before,
                "{what}"
            );
            assert!(!sign_dir.join("check").exists(), "{what}");
        }
        let error = check(&sign_host, &honest, "2026-12-02T00:00:00Z").unwrap_err();
        assert!(
            error.to_string().contains("not 2026-12-02T00:00:00Z"),
            "{error}"
        );
        fs::write(sign_dir.join("selection/stray.json"), b"{}").unwrap();
        let error = check(&sign_host, &honest, at).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("state diverged: selection/stray.json differ"),
            "{error}"
        );
        fs::remove_file(sign_dir.join("selection/stray.json")).unwrap();
        let config = sign_dir.join(crate::config::CONFIG_FILE);
        let text = fs::read(&config).unwrap();
        fs::write(&config, [text.as_slice(), b"# changed\n"].concat()).unwrap();
        let error = check(&sign_host, &honest, at).unwrap_err();
        assert!(
            error.to_string().contains("configuration agm.toml differ"),
            "{error}"
        );
        fs::write(&config, text).unwrap();
        // The honest candidate: the sign host ends in the fetch host's state.
        let checked = check(&sign_host, &honest, at).unwrap();
        assert!(
            checked.report.failed.is_empty(),
            "{:?}",
            checked.report.failed
        );
        assert_eq!(
            candidate::state_digests(&sign_host).unwrap(),
            candidate::state_digests(&fetch_host).unwrap()
        );
        assert!(!sign_dir.join("check").exists());
        // A candidate from before this host's last run is refused.
        let early = "2026-11-01T00:00:00Z";
        let earlier = candidate::write(
            &fetch_host,
            &Export::Seed,
            early,
            &engine,
            &out.join("early"),
        );
        let error = earlier.map_or_else(
            |error| error.to_string(),
            |written| {
                check(&sign_host, &written.path, early)
                    .unwrap_err()
                    .to_string()
            },
        );
        assert!(
            error.contains("earlier than this host's last run"),
            "{error}"
        );
    }

    #[test]
    fn a_304_replays_against_the_state_the_replay_left() {
        let (fetch_dir, fetch_host) = online("rec-304-a");
        let (sign_dir, sign_host) = online("rec-304-b");
        let fetcher = Scripted::new(vec![
            answer(200, Some("\"v1\""), None, &body()),
            answer(304, Some("\"v1\""), None, b""),
        ]);
        let engine = Engine::new(&fetcher).unwrap();
        for round in 0..2 {
            let (report, record) = sync_recording(&fetch_host, now(), &engine, None).unwrap();
            assert!(report.failed.is_empty(), "{round}: {:?}", report.failed);
            let outcome = &record.requests()[URL];
            assert_eq!(
                matches!(outcome, crate::record::Outcome::Unchanged { .. }),
                round == 1,
                "{outcome:?}"
            );
            carry(&record, &fetch_host, &sign_host);
            let report = sync_replay(&sign_host, now(), &record).unwrap();
            assert!(report.failed.is_empty(), "{round}: {:?}", report.failed);
            assert_eq!(written(&fetch_dir), written(&sign_dir), "round {round}");
        }
        // The second request sent the first answer's validator.
        assert_eq!(fetcher.calls.borrow()[1].etag.as_deref(), Some("\"v1\""));
    }

    #[test]
    fn a_request_missing_from_the_record_fails_its_view_only() {
        let (fetch_dir, sign_dir) = (TestDir::new("sync-rec-c"), TestDir::new("sync-rec-d"));
        let (fetch_host, fetcher) = two_phases(&fetch_dir, &["1.0.0"], false);
        let engine = Engine::new(&fetcher).unwrap();
        let (_, record) = sync_recording(&fetch_host, now(), &engine, None).unwrap();
        let (gone, _, _) = crate_file("bb", "1.0.0");
        let record = record.without(&gone);
        let (sign_host, _) = two_phases(&sign_dir, &["1.0.0"], false);
        carry(&record, &fetch_host, &sign_host);
        let report = sync_replay(&sign_host, now(), &record).unwrap();
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        assert!(
            report.failed[0].starts_with("ab: ") && report.failed[0].contains("not in the record"),
            "{:?}",
            report.failed
        );
        let replayed = written(&sign_dir);
        assert!(!replayed.contains_key("selection/ab.json"));
        assert_eq!(
            replayed.get("selection/zz.json"),
            written(&fetch_dir).get("selection/zz.json")
        );
    }

    #[test]
    fn a_sync_reads_all_metadata_then_fetches_subset_views_first_in_file_order() {
        let dir = TestDir::new("sync-phases");
        let (online, fetcher) = two_phases(&dir, &["1.0.0"], false);
        assert_eq!(online.config.order, ["tools", "zz", "ab"]);
        let report = run(&online, &fetcher).unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        let at = |url: &str| {
            fetcher
                .calls
                .borrow()
                .iter()
                .position(|(asked, _)| asked == url)
                .unwrap_or_else(|| panic!("{url} not asked"))
        };
        let (aa, _, _) = crate_file("aa", "1.0.0");
        let (bb, _, _) = crate_file("bb", "1.0.0");
        // Every index file, of both views, before any data file.
        assert!(at("https://index.crates.io/2/bb") < at(&aa));
        // zz is declared before ab: its crate, then its selection, first.
        assert!(at(&aa) < at(&bb));
        assert_eq!(fetcher.calls.borrow()[at(&bb)].1, ["zz.json"]);
        // The http repository is a full one: after both subset views,
        // though declared first.
        assert_eq!(fetcher.calls.borrow()[at(URL)].1, ["ab.json", "zz.json"]);
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.starts_with("data phase: 2 files whose size")),
            "{:?}",
            report.notes
        );
    }

    #[test]
    fn a_listed_file_gone_in_the_data_phase_fails_its_view_only() {
        let dir = TestDir::new("sync-moved");
        let (online, fetcher) = two_phases(&dir, &["1.0.0"], false);
        run(&online, &fetcher).unwrap();
        let before = fs::read(online.selection_path("ab")).unwrap();
        drop(online);
        // Upstream publishes bb 1.0.1 in its index, then drops the file
        // before the data phase asks for it.
        let (online, fetcher) = two_phases(&dir, &["1.0.0", "1.0.1"], true);
        let report = run(&online, &fetcher).unwrap();
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        let (gone, _, _) = crate_file("bb", "1.0.1");
        assert_eq!(
            report.failed[0],
            format!(
                "ab: {gone}: 404 Not Found: upstream moved since its index file was read; \
                 its previous selection stays"
            )
        );
        assert_eq!(fs::read(online.selection_path("ab")).unwrap(), before);
        assert!(
            report
                .notes
                .iter()
                .any(|note| note == "zz: 1 versions selected"),
            "{:?}",
            report.notes
        );
        assert!(
            fetcher.calls.borrow().iter().any(|(url, _)| url == URL),
            "tools synced"
        );
    }

    /// What a [`Slow`] upstream saw: requests in flight per host, the most
    /// at once, and every URL asked.
    #[derive(Default)]
    struct Seen {
        in_flight: BTreeMap<String, usize>,
        most: BTreeMap<String, usize>,
        all: usize,
        most_all: usize,
        asked: Vec<String>,
    }

    /// A fake upstream that takes a while to answer (B25, R61).
    struct Slow {
        files: std::sync::Arc<BTreeMap<String, Vec<u8>>>,
        seen: std::sync::Arc<std::sync::Mutex<Seen>>,
    }

    impl Fetcher for Slow {
        async fn get(&self, spec: &FetchSpec) -> Result<(Headers, BoxBody<'_>), FetchError> {
            let host = agm_fetch::host_of(&spec.url).to_string();
            {
                let mut seen = self.seen.lock().unwrap();
                seen.asked.push(spec.url.clone());
                let now = {
                    let in_flight = seen.in_flight.entry(host.clone()).or_default();
                    *in_flight += 1;
                    *in_flight
                };
                let most = seen.most.entry(host.clone()).or_default();
                *most = (*most).max(now);
                seen.all += 1;
                seen.most_all = seen.most_all.max(seen.all);
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            {
                let mut seen = self.seen.lock().unwrap();
                *seen.in_flight.get_mut(&host).unwrap() -= 1;
                seen.all -= 1;
            }
            let (headers, body, _) = match self.files.get(&spec.url) {
                Some(body) => answer(200, Some("\"e\""), None, body),
                None => answer(404, None, None, b""),
            };
            Ok((
                headers,
                Box::pin(ReadBody(io::Cursor::new(body))) as BoxBody<'_>,
            ))
        }
    }

    /// Sync, then plan, a cargo view whose pin depends on ten crates, with
    /// `limit` requests at once per host: what the slow upstream saw, and
    /// the fetch index, the selection and the snapshot root written.
    fn sync_with_limit(limit: usize) -> (Seen, Vec<u8>, Vec<u8>, Hash) {
        let dir = TestDir::new(&format!("sync-limit-{limit}"));
        fs::write(
            dir.join(crate::config::CONFIG_FILE),
            format!(
                "[sync]\nfetch_concurrency = {limit}\n\n\
                 [repository.zz]\nkind = \"cargo\"\npins = [\"aa@1\"]\n"
            ),
        )
        .unwrap();
        let online = Online::open(&dir).unwrap();
        let mut files = BTreeMap::new();
        files.insert(
            "https://index.crates.io/config.json".to_string(),
            br#"{"dl":"https://static.crates.io/crates","api":"https://crates.io"}"#.to_vec(),
        );
        let mut deps = Vec::new();
        for n in 0..10 {
            let name = format!("b{n}");
            let (url, body, line) = crate_file(&name, "1.0.0");
            files.insert(url, body);
            files.insert(
                format!("https://index.crates.io/2/{name}"),
                format!("{line}\n").into_bytes(),
            );
            deps.push(format!(
                r#"{{"name":"{name}","req":"^1","features":[],"optional":false,"default_features":true,"target":null,"kind":"normal"}}"#
            ));
        }
        let (url, body, line) = crate_file("aa", "1.0.0");
        files.insert(url, body);
        let line = line.replace(r#""deps":[]"#, &format!(r#""deps":[{}]"#, deps.join(",")));
        files.insert(
            "https://index.crates.io/2/aa".to_string(),
            format!("{line}\n").into_bytes(),
        );
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Seen::default()));
        let fetcher = Slow {
            files: std::sync::Arc::new(files),
            seen: std::sync::Arc::clone(&seen),
        };
        let report = run(&online, &fetcher).unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        crate::release::plan(&online, "2026-12-08T19:47:50Z").unwrap();
        let root = online
            .store
            .snapshots("zz")
            .unwrap()
            .and_then(|history| history.latest().map(|snapshot| snapshot.root))
            .expect("a snapshot");
        let mut index = Vec::new();
        online.fetch_index("zz").write_lines(&mut index).unwrap();
        let selection = fs::read(online.selection_path("zz")).unwrap();
        drop(online);
        let seen = std::mem::take(&mut *seen.lock().unwrap());
        (seen, index, selection, root)
    }

    #[test]
    fn metadata_is_fetched_at_once_within_the_limit_and_writes_the_same() {
        let (seen, index, selection, root) = sync_with_limit(4);
        // The ten index files of the second level, four at a time, and the
        // eleven `.crate` files of the data phase too (R66).
        assert_eq!(seen.most["index.crates.io"], 4, "{:?}", seen.most);
        assert_eq!(seen.most["static.crates.io"], 4, "{:?}", seen.most);
        let (alone, index_alone, selection_alone, root_alone) = sync_with_limit(1);
        assert_eq!(alone.most["index.crates.io"], 1);
        assert_eq!(alone.most["static.crates.io"], 1);
        // The same URLs, and the same bytes written.
        let sorted = |mut urls: Vec<String>| {
            urls.sort();
            urls
        };
        assert_eq!(sorted(seen.asked), sorted(alone.asked));
        assert_eq!(index, index_alone);
        assert_eq!(selection, selection_alone);
        assert_eq!(root, root_alone);
    }

    #[test]
    fn a_crate_file_that_is_not_its_cksum_is_never_stored_and_fails_its_view() {
        let dir = TestDir::new("sync-cksum");
        fs::write(
            dir.join(crate::config::CONFIG_FILE),
            "[repository.zz]\nkind = \"cargo\"\npins = [\"aa@1\"]\n",
        )
        .unwrap();
        let online = Online::open(&dir).unwrap();
        let (url, _, line) = crate_file("aa", "1.0.0");
        let served = b"other bytes".to_vec();
        let mut files = BTreeMap::new();
        files.insert(
            "https://index.crates.io/config.json".to_string(),
            br#"{"dl":"https://static.crates.io/crates","api":"https://crates.io"}"#.to_vec(),
        );
        files.insert(
            "https://index.crates.io/2/aa".to_string(),
            format!("{line}\n").into_bytes(),
        );
        files.insert(url.clone(), served.clone());
        let fetcher = ByUrl {
            files,
            online: dir.to_path_buf(),
            calls: RefCell::new(Vec::new()),
        };
        let report = run(&online, &fetcher).unwrap();
        assert_eq!(online.store.size(&Hash::of(&served)).unwrap(), None);
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        let failed = &report.failed[0];
        assert!(failed.starts_with("zz: "), "{failed}");
        assert!(failed.contains(&url), "{failed}");
        assert!(
            failed.contains("did not match the expected SHA-256"),
            "{failed}"
        );
        assert!(!online.selection_path("zz").exists());
    }

    /// R61: an `http` repository of many `pool/` files over many hosts,
    /// through an engine whose cap is below the hosts' limits added up:
    /// never more in flight than either limit, and every file stored.
    #[test]
    fn many_hosts_stay_within_both_limits() {
        let dir = agm_testutil::TestDir::new("online-sync-hosts");
        let mut files = BTreeMap::new();
        for n in 0..96u32 {
            let url = format!("https://mirror{}.example.org/pool/p{n}.deb", n % 8);
            files.insert(url, format!("package {n}").into_bytes());
        }
        let urls: Vec<String> = files.keys().map(|url| format!("{url:?}")).collect();
        fs::write(
            dir.join(crate::config::CONFIG_FILE),
            format!(
                "[sync]\nfetch_concurrency = 3\n\n\
                 [repository.pool]\nkind = \"http\"\nurls = [{}]\n",
                urls.join(", ")
            ),
        )
        .unwrap();
        let online = Online::open(&dir).unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Seen::default()));
        let fetcher = Slow {
            files: std::sync::Arc::new(files.clone()),
            seen: std::sync::Arc::clone(&seen),
        };
        let engine = Engine::with_cap(fetcher, 10).unwrap();
        let report = sync(&online, now(), &engine).unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert_eq!(report.fetched, 96);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.most_all, 10, "the cap over all hosts");
        assert_eq!(seen.most.len(), 8);
        assert!(seen.most.values().all(|&most| most <= 3), "{:?}", seen.most);
        let index = online.fetch_index("pool");
        for (url, body) in &files {
            assert_eq!(index.get(url).unwrap().unwrap().sha256, Hash::of(body));
            assert_eq!(
                online.store.get(&Hash::of(body)).unwrap().as_ref(),
                Some(body)
            );
        }
    }

    #[test]
    fn data_that_does_not_fit_is_refused() {
        let mut report = SyncReport::default();
        assert!(
            check_space(
                Missing {
                    bytes: 10,
                    unknown: 0
                },
                || Ok(10),
                &mut report
            )
            .is_ok()
        );
        let refused = check_space(
            Missing {
                bytes: 11,
                unknown: 0,
            },
            || Ok(10),
            &mut report,
        )
        .unwrap_err();
        assert!(matches!(
            refused,
            Error::NoSpace {
                needed: 11,
                free: 10
            }
        ));
        assert_eq!(
            refused.to_string(),
            "the data phase needs 11 bytes and the store has 10 free; nothing was downloaded \
             past the metadata: free space or narrow the views"
        );
        // The free space is read only when some bytes are needed, and an
        // error reading it stops the sync.
        let mut report = SyncReport::default();
        let unread = || -> Result<u64, Error> { panic!("read with nothing needed") };
        assert!(
            check_space(
                Missing {
                    bytes: 0,
                    unknown: 3
                },
                unread,
                &mut report
            )
            .is_ok()
        );
        assert_eq!(
            report.notes,
            ["data phase: 3 files whose size the metadata does not give"]
        );
        assert!(
            check_space(
                Missing {
                    bytes: 5,
                    unknown: 0
                },
                || Ok(5),
                &mut report
            )
            .is_ok()
        );
        let unreadable = check_space(
            Missing {
                bytes: 5,
                unknown: 0,
            },
            || Err(Error::Export("no statvfs".to_string())),
            &mut report,
        );
        assert_eq!(unreadable.unwrap_err().to_string(), "no statvfs");
        assert!(
            check_space(
                Missing {
                    bytes: 6,
                    unknown: 0
                },
                || Ok(5),
                &mut report
            )
            .is_err()
        );
    }

    #[test]
    fn a_cargo_repository_with_nothing_selected_syncs_nothing() {
        // A5 routes a cargo repository through its own sync; with no pins
        // and no lockfiles there is nothing to fetch, and the selection is
        // saved empty rather than the repository being skipped. The db
        // dump is asked for first; its absence is only a note (A7).
        let dir = TestDir::new("sync-cargo");
        fs::write(
            dir.join(crate::config::CONFIG_FILE),
            "[repository.crates-io]\nkind = \"cargo\"\n",
        )
        .unwrap();
        let online = Online::open(&dir).unwrap();
        let body = br#"{"dl":"https://static.crates.io/crates","api":"https://crates.io"}"#;
        let fetcher = Scripted::new(vec![
            answer(404, None, None, b""),
            answer(200, Some("\"config\""), None, body),
        ]);
        let report = run(&online, &fetcher).unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert_eq!(fetcher.calls.borrow().len(), 2, "the dump and config.json");
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.starts_with("crates-io: ")),
            "{:?}",
            report.notes
        );
        assert!(
            report.notes.iter().any(|note| note.contains("index files")),
            "{:?}",
            report.notes
        );
        let selection = fs::read_to_string(online.selection_path("crates-io")).unwrap();
        assert!(selection.contains("\"crates\":[]"), "{selection}");
    }

    #[test]
    fn an_interrupted_download_resumes_where_it_stopped() {
        let (_dir, online) = online("resume");
        let whole = body();
        let mut first = answer(200, Some("\"v1\""), None, &whole);
        first.2 = Some(1000);
        let fetcher = Scripted::new(vec![
            first,
            answer(206, Some("\"v1\""), Some(1000), &whole[1000..]),
        ]);
        let report = run(&online, &fetcher).unwrap();
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        assert_eq!(
            partial_files(&online),
            2,
            "the bytes and the validator stay"
        );

        let report = run(&online, &fetcher).unwrap();
        assert_eq!(report.fetched, 1, "{:?}", report.failed);
        let resumed = &fetcher.calls.borrow()[1];
        assert_eq!(resumed.range_from, 1000);
        assert_eq!(resumed.if_range.as_deref(), Some("\"v1\""));
        assert_eq!(online.store.get(&Hash::of(&whole)).unwrap(), Some(whole));
        assert_eq!(partial_files(&online), 0);
    }

    #[test]
    fn a_changed_object_starts_over() {
        let (_dir, online) = online("changed");
        let old = body();
        let new: Vec<u8> = old.iter().map(|byte| byte ^ 0x5a).collect();
        let mut first = answer(200, Some("\"v1\""), None, &old);
        first.2 = Some(1000);
        let fetcher = Scripted::new(vec![
            first,
            // `If-Range` did not match: the whole new object.
            answer(200, Some("\"v2\""), None, &new),
            answer(200, Some("\"v2\""), None, &new),
        ]);
        run(&online, &fetcher).unwrap();
        let report = run(&online, &fetcher).unwrap();
        assert_eq!(report.fetched, 1, "{:?}", report.failed);
        let offsets: Vec<u64> = fetcher
            .calls
            .borrow()
            .iter()
            .map(|call| call.range_from)
            .collect();
        assert_eq!(offsets, [0, 1000, 0]);
        assert_eq!(online.store.get(&Hash::of(&new)).unwrap(), Some(new));
        assert!(!online.store.contains(&Hash::of(&old)).unwrap());
    }

    #[test]
    fn a_download_without_a_validator_is_not_resumed() {
        let (_dir, online) = online("no-validator");
        let whole = body();
        // A weak `ETag` promises nothing about bytes.
        let mut first = answer(200, Some("W/\"v1\""), None, &whole);
        first.2 = Some(1000);
        let fetcher = Scripted::new(vec![first, answer(200, None, None, &whole)]);
        run(&online, &fetcher).unwrap();
        let report = run(&online, &fetcher).unwrap();
        assert_eq!(report.fetched, 1, "{:?}", report.failed);
        assert_eq!(fetcher.calls.borrow()[1].range_from, 0);
        assert_eq!(online.store.get(&Hash::of(&whole)).unwrap(), Some(whole));
    }

    /// A kind no configuration has (R59), with its fake upstream: the
    /// upstream publishes `list`, one `<name> <sha256>` per line, and the
    /// files it names; a view wants some of the names. Its metadata reads
    /// the list, and its data phase fetches a view's files the store lacks.
    /// It is this adapter and the arm that makes it, [`listed`], and nothing
    /// else: the sync loop and the plan take it as they take the others.
    struct Listed<'a> {
        base: &'a str,
        /// Each view: its id and the names it wants.
        views: Vec<(&'a str, Vec<&'a str>)>,
        /// The list, once the metadata phase read it.
        list: BTreeMap<String, Hash>,
        fetched: u64,
        log: &'a RefCell<Vec<String>>,
    }

    impl Listed<'_> {
        /// The hash and size of `name`, from the list and the store.
        fn file(&self, online: &Online, name: &str) -> Result<(Hash, Option<u64>), Error> {
            let hash = *self
                .list
                .get(name)
                .ok_or_else(|| Error::upstream(name, "not listed"))?;
            Ok((hash, online.store.size(&hash)?))
        }
    }

    impl crate::kind::UpstreamSync for Listed<'_> {
        fn metadata<'a>(
            &'a mut self,
            online: &'a Online,
            fetch: &'a Fetch<'a>,
            _: jiff::Timestamp,
        ) -> Local<'a, Result<(), Error>> {
            Box::pin(async move {
                self.log.borrow_mut().push("metadata".to_string());
                let entry = fetch
                    .url(None, &format!("{}/list", self.base))
                    .await?
                    .ok_or_else(|| Error::upstream("list", "unchanged"))?;
                self.fetched += 1;
                let text = online.store.get(&entry.sha256)?.unwrap_or_default();
                for line in String::from_utf8_lossy(&text).lines() {
                    let (name, hash) = line
                        .split_once(' ')
                        .ok_or_else(|| Error::upstream("list", line))?;
                    let hash =
                        Hash::from_hex(hash).map_err(|error| Error::upstream("list", error))?;
                    self.list.insert(name.to_string(), hash);
                }
                Ok(())
            })
        }

        fn missing(&self, online: &Online) -> Result<Missing, Error> {
            let mut names: Vec<&str> = self
                .views
                .iter()
                .flat_map(|(_, names)| names.clone())
                .collect();
            names.sort_unstable();
            names.dedup();
            let mut unknown = 0;
            for name in names {
                if self.file(online, name)?.1.is_none() {
                    unknown += 1;
                }
            }
            Ok(Missing { bytes: 0, unknown })
        }

        fn data<'a>(
            &'a mut self,
            online: &'a Online,
            fetch: &'a Fetch<'a>,
            view: &'a str,
        ) -> Local<'a, Result<(), Error>> {
            Box::pin(async move {
                self.log.borrow_mut().push(format!("data {view}"));
                let names = self
                    .views
                    .iter()
                    .find(|(id, _)| *id == view)
                    .map_or_else(Vec::new, |(_, names)| names.clone());
                let mut jobs = Vec::new();
                for name in names {
                    let (hash, size) = self.file(online, name)?;
                    if size.is_none() {
                        jobs.push(UrlJob {
                            url: format!("{}/{name}", self.base),
                            previous: None,
                            expected: Some(hash),
                            expected_size: None,
                            signed: None,
                        });
                    }
                }
                for result in fetch.urls(&jobs).await {
                    result?;
                    self.fetched += 1;
                }
                Ok(())
            })
        }

        fn finish(self: Box<Self>, report: &mut SyncReport) {
            report.fetched += self.fetched;
            report
                .notes
                .push(format!("listed: {} names", self.list.len()));
        }

        fn plan(&self, online: &Online, view: &str) -> Result<crate::release::Built, Error> {
            let (_, names) = self
                .views
                .iter()
                .find(|(id, _)| *id == view)
                .ok_or_else(|| Error::Config(view.to_string()))?;
            let mut files = Vec::new();
            for name in names {
                let hash = Hash::of(name.as_bytes());
                let size = online
                    .store
                    .size(&hash)?
                    .ok_or_else(|| Error::upstream(*name, "not synced"))?;
                files.push(agm_core::build::SnapshotFile {
                    path: (*name).to_string(),
                    hash,
                    size,
                });
            }
            Ok(crate::release::Built::Go(crate::release::Planned {
                files,
                upstream_point: "listed".to_string(),
                note: String::new(),
                kind: agm_core::root::Kind::Http,
                view: None,
                instead: None,
                recorded: None,
            }))
        }
    }

    /// The configuration arm of the fake kind: `online`'s upstreams, and
    /// the fake one after them, a full view `all` and a subset `few`.
    fn listed<'a>(online: &'a Online, log: &'a RefCell<Vec<String>>) -> Upstreams<'a> {
        let mut upstreams = Upstreams::of(&online.config);
        let at = upstreams.upstreams.len();
        upstreams.upstreams.push(Box::new(Listed {
            base: "https://listed.example",
            views: vec![("all", vec!["a", "b"]), ("few", vec!["a"])],
            list: BTreeMap::new(),
            fetched: 0,
            log,
        }));
        for (id, subset) in [("all", false), ("few", true)] {
            upstreams.views.push(crate::kind::ViewOf {
                upstream: at,
                id: id.to_string(),
                subset,
            });
        }
        upstreams
    }

    #[test]
    fn a_new_kind_is_one_adapter_and_one_arm() {
        let (_dir, online) = online("listed");
        // The file names are their own content, so the plan knows them.
        let mut files: BTreeMap<String, Vec<u8>> = ["a", "b"]
            .into_iter()
            .map(|name| {
                (
                    format!("https://listed.example/{name}"),
                    name.as_bytes().to_vec(),
                )
            })
            .collect();
        let list = format!(
            "a {}\nb {}\n",
            Hash::of(b"a").to_hex(),
            Hash::of(b"b").to_hex()
        );
        files.insert("https://listed.example/list".to_string(), list.into_bytes());
        files.insert(URL.to_string(), body());
        let fetcher = ByUrl {
            files,
            online: online.dir.clone(),
            calls: RefCell::new(Vec::new()),
        };
        let log = RefCell::new(Vec::new());
        let engine = Engine::new(&fetcher).unwrap();
        let report = session(&online, &engine, None, async |fetch| {
            super::run(&online, fetch, now(), listed(&online, &log), |_| {
                Ok(u64::MAX)
            })
            .await
        })
        .unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        // The list, `a`, `b`, and the http repository's URL.
        assert_eq!(report.fetched, 4);
        assert_eq!(
            report.notes,
            [
                "data phase: 2 files whose size the metadata does not give",
                "listed: 2 names"
            ]
        );
        // The metadata first, then the subset view's data, then the full
        // one's, which finds `a` in the store.
        assert_eq!(*log.borrow(), ["metadata", "data few", "data all"]);
        let asked: Vec<String> = fetcher
            .calls
            .borrow()
            .iter()
            .map(|(url, _)| url.clone())
            .collect();
        assert_eq!(
            asked,
            [
                "https://listed.example/list",
                "https://listed.example/a",
                URL,
                "https://listed.example/b"
            ]
        );
        // The plan takes it as it takes the http repository.
        let lines =
            crate::release::plan_upstreams(&online, "2026-12-07T00:00:00Z", &listed(&online, &log))
                .unwrap();
        assert_eq!(lines.len(), 3, "{lines:?}");
        for id in ["all", "few", "tools"] {
            let history = online.store.snapshots(id).unwrap().expect(id);
            assert_eq!(history.latest().unwrap().seq, 1, "{id}");
        }
    }

    /// R82: a project's lockfile is its view's input: a broken one fails
    /// that view, and the other views sync.
    #[test]
    fn a_broken_lockfile_fails_its_view_only() {
        let dir = TestDir::new("sync-lockfile");
        let (online, fetcher) = two_phases(&dir, &["1.0.0"], false);
        let config = fs::read_to_string(dir.join(crate::config::CONFIG_FILE)).unwrap();
        drop(online);
        fs::write(
            dir.join(crate::config::CONFIG_FILE),
            config.replace(
                "from = \"zz\"\n",
                "from = \"zz\"\nlockfiles = [\"inputs/Cargo.lock\"]\n",
            ),
        )
        .unwrap();
        fs::create_dir_all(dir.join("inputs")).unwrap();
        fs::write(dir.join("inputs/Cargo.lock"), b"not a lockfile").unwrap();
        let online = Online::open(&dir).unwrap();
        let report = run(&online, &fetcher).unwrap();
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        assert!(
            report.failed[0].contains("Cargo.lock"),
            "{:?}",
            report.failed
        );
        assert!(online.selection_path("zz").exists());
        assert!(!online.selection_path("ab").exists());
    }

    /// The config of one repository `r` of each kind whose first request
    /// goes through the partial files; a release's goes through the API.
    const KINDS: [(&str, &str); 4] = [
        ("http", "urls = [\"https://example.org/x\"]"),
        ("cargo", "pins = [\"aa@1\"]"),
        (
            "apt",
            "mode = \"full\"\ncomponents = [\"main\"]\narch = [\"amd64\"]\n\
             keyring = \"keyring.asc\"\n\
             archives = [{ url = \"https://deb.example.org/debian/\", suites = [\"stable\"] }]",
        ),
        (
            "rustup",
            "toolchains = [\"stable\"]\nhosts = [\"x86_64-unknown-linux-gnu\"]",
        ),
    ];

    /// Every path, with the same answer: `200` with `body`, or the status.
    struct Always(u16, Vec<u8>);

    impl Fetcher for Always {
        fn get(
            &self,
            _: &FetchSpec,
        ) -> impl Future<Output = Result<(Headers, BoxBody<'_>), FetchError>> {
            let (headers, body, _) = answer(self.0, None, None, &self.1);
            std::future::ready(Ok((
                headers,
                Box::pin(ReadBody(io::Cursor::new(body))) as BoxBody<'_>,
            )))
        }
    }

    /// R82: in every kind, a partial file that cannot be made stops the
    /// sync with the I/O error, and is not a failure of the view; an
    /// upstream that answers `500` is one, and does not stop the sync.
    #[test]
    fn a_local_failure_stops_the_sync_of_any_kind_and_an_upstream_one_does_not() {
        for (kind, config) in KINDS {
            let dir = TestDir::new(&format!("sync-local-{kind}"));
            fs::write(
                dir.join(crate::config::CONFIG_FILE),
                format!("[repository.r]\nkind = \"{kind}\"\n{config}\n"),
            )
            .unwrap();
            fs::write(dir.join("keyring.asc"), b"keyring").unwrap();
            let online = Online::open(&dir).unwrap();
            let report = run(&online, &Always(500, Vec::new())).unwrap();
            assert!(!report.failed.is_empty(), "{kind}");

            let partial = online.tmp().join("partial");
            fs::remove_dir_all(&partial).unwrap();
            fs::write(&partial, b"not a directory").unwrap();
            // The answer is never reached, but for the names dump, not served.
            let error = run(&online, &Always(404, Vec::new())).unwrap_err();
            assert!(
                matches!(&error, Error::Io { what, .. } if what.contains("partial")),
                "{kind}: {error:?}"
            );
        }
    }

    /// R82: the store's refusal of a finished download, small or large, is
    /// an [`Error::Store`], and nothing of the download is left.
    #[test]
    fn a_store_that_cannot_keep_a_file_stops_the_sync() {
        let (_dir, online) = online("local-store");
        let body = vec![7; 2 * agm_core::store::DEFAULT_INLINE_MAX];
        // A file where the blob's directory goes.
        let hex = Hash::of(&body).to_hex();
        let objects = online.dir.join("store").join(agm_core::store::OBJECTS_DIR);
        assert!(objects.is_dir(), "the store's layout");
        let shard = objects.join(&hex[..2]);
        fs::write(&shard, b"not a directory").unwrap();
        let error = run(&online, &Always(200, body.clone())).unwrap_err();
        assert!(matches!(error, Error::Store(_)), "{error:?}");
        assert_eq!(partial_files(&online), 0);
        // With the fault gone, the same sync works.
        fs::remove_file(&shard).unwrap();
        assert_eq!(run(&online, &Always(200, body)).unwrap().fetched, 1);
    }

    /// A fetcher that puts a directory where the validator of the download
    /// goes, once the request is made.
    struct BlocksMeta(PathBuf);

    impl Fetcher for BlocksMeta {
        fn get(
            &self,
            _: &FetchSpec,
        ) -> impl Future<Output = Result<(Headers, BoxBody<'_>), FetchError>> {
            fs::create_dir(&self.0).unwrap();
            let (headers, body, _) = answer(200, Some("\"v1\""), None, &body());
            std::future::ready(Ok((
                headers,
                Box::pin(ReadBody(io::Cursor::new(body))) as BoxBody<'_>,
            )))
        }
    }

    /// R82: a write that fails during the transfer is told from a broken
    /// connection, though [`fetch_resumable`] gives both by their kind.
    #[test]
    fn a_write_that_fails_in_a_transfer_is_not_a_broken_connection() {
        let (_dir, online) = online("local-meta");
        let partial = Partial::of(&online, URL).unwrap();
        let error = run(&online, &BlocksMeta(partial.meta.clone())).unwrap_err();
        assert!(
            matches!(&error, Error::Io { what, .. } if what.starts_with("writing ")),
            "{error:?}"
        );
        fs::remove_dir(&partial.meta).unwrap();
        let broken = Scripted::new(vec![(
            answer(200, Some("\"v1\""), None, b"").0,
            body(),
            Some(1000),
        )]);
        let report = run(&online, &broken).unwrap();
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        assert_eq!(partial_files(&online), 2, "kept for the next sync");
    }

    /// A disk that is full, and its sink's two other outcomes.
    #[test]
    fn a_sink_notes_why_it_stopped() {
        struct Full;
        impl io::Write for Full {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::StorageFull.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let stopped = Stopped::default();
        let mut sink = BoundedSink {
            inner: Full,
            path: Path::new("the-partial-file"),
            stopped: &stopped,
            size: 0,
            limit: 4,
        };
        let error = io::Write::write(&mut sink, b"1234").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert!(matches!(
            stopped.0.take(),
            Some(Failure::Local(Error::Io { what, source }))
                if what == "writing the-partial-file"
                    && source.kind() == io::ErrorKind::StorageFull
        ));
        io::Write::write(&mut sink, b"12345").unwrap_err();
        assert!(matches!(stopped.0.take(), Some(Failure::Refused(_))));
    }

    /// R82: a store writer that is gone is this machine's failure.
    #[test]
    fn a_stopped_store_writer_is_a_local_failure() {
        let (_dir, online) = online("local-writer");
        let (sender, receiver) = std::sync::mpsc::channel::<Write<'_>>();
        drop(receiver);
        let engine = Engine::new(Always(200, body())).unwrap();
        let job = UrlJob {
            url: URL.to_string(),
            previous: None,
            expected: None,
            expected_size: None,
            signed: None,
        };
        let error = engine
            .block_on(fetch_url_limited(
                &online,
                engine.fetcher(),
                &Writer(sender),
                &job,
                None,
            ))
            .unwrap_err();
        assert!(error.is_local(), "{error:?}");
        assert!(error.to_string().contains("writer stopped"), "{error}");
    }
}
