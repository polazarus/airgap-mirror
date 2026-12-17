//! `agm sync`, `agm plan` and `agm export` for the `http` kind (DESIGN
//! §11.3, "The phase 1a commands").

use std::collections::BTreeMap;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use agm_core::store::Hash;
use agm_fetch::Engine;
use agm_src_http::{FetchError, FetchSpec, Fetcher, Headers, IndexEntry, fetch_resumable};

use crate::config::Repository;
use crate::dir::Online;
use crate::error::{Error, FetchFailure};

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
    sync_within(online, now, engine, crate::release::free_space)
}

/// [`sync`], with `free` reading the free space of the store's directory
/// for the space check.
///
/// # Errors
/// As [`sync`].
pub(crate) fn sync_within(
    online: &Online,
    now: jiff::Timestamp,
    engine: &Engine<impl Fetcher>,
    free: impl FnOnce(&Path) -> Result<u64, Error>,
) -> Result<SyncReport, Error> {
    let mut report = SyncReport::default();
    let config = &online.config;
    let in_order = || config.order.iter().map(|id| &config.repositories[id]);
    // The metadata phase, upstream by upstream, when its first view comes.
    let mut apt: BTreeMap<&str, crate::apt::Pending> = BTreeMap::new();
    let mut cargo: BTreeMap<&str, crate::cargo::Pending> = BTreeMap::new();
    let mut upstreams: Vec<&str> = Vec::new();
    for repository in in_order() {
        let Some(upstream) = repository.upstream() else {
            continue;
        };
        if upstreams.contains(&upstream) {
            continue;
        }
        upstreams.push(upstream);
        if repository.apt().is_some() {
            let views: Vec<_> = in_order()
                .filter_map(Repository::apt)
                .filter(|other| other.upstream == upstream)
                .collect();
            match crate::apt::metadata(online, upstream, &views, engine) {
                Ok(pending) => {
                    apt.insert(upstream, pending);
                }
                Err(error) => report.failed.push(error.to_string()),
            }
        } else if repository.cargo().is_some() {
            let views: Vec<_> = in_order()
                .filter_map(Repository::cargo)
                .filter(|other| other.upstream == upstream)
                .collect();
            match crate::cargo::metadata(online, &views, now, engine) {
                Ok(pending) => {
                    cargo.insert(upstream, pending);
                }
                Err(error) => report.failed.push(error.to_string()),
            }
        }
    }
    // The space check, before any data file. Two upstreams never list the
    // same `pool/` file, so their bytes add up.
    let (mut needed, mut unknown) = (0, 0);
    for pending in apt.values() {
        needed += pending.missing(online)?.0;
    }
    for pending in cargo.values() {
        unknown += pending.missing(online)?;
    }
    check_space(needed, unknown, || free(&online.dir), &mut report)?;
    // The data phase: subset views first, then full ones, in file order.
    let mut data: Vec<&Repository> = in_order().collect();
    data.sort_by_key(|repository| !repository.is_subset());
    for repository in data {
        if let Some(apt_view) = repository.apt() {
            if let Some(pending) = apt.get_mut(apt_view.upstream.as_str()) {
                pending.data(online, &apt_view.id, engine)?;
            }
            continue;
        }
        if let Some(cargo_view) = repository.cargo() {
            if let Some(pending) = cargo.get_mut(cargo_view.upstream.as_str()) {
                pending.data(online, &cargo_view.id, engine)?;
            }
            continue;
        }
        let Some(http) = repository.http() else {
            continue;
        };
        let mut index = online.fetch_index(&http.id)?;
        // One batch, each URL once.
        let mut seen = std::collections::BTreeSet::new();
        let jobs: Vec<UrlJob> = http
            .urls
            .iter()
            .filter(|url| seen.insert(url.as_str()))
            .map(|url| UrlJob {
                url: url.clone(),
                previous: index.get(url).cloned(),
                expected: None,
            })
            .collect();
        for (job, result) in jobs.iter().zip(sync_urls(online, engine, &jobs)) {
            match result {
                Ok(Some(entry)) => {
                    index.insert(entry);
                    report.fetched += 1;
                }
                Ok(None) => report.unchanged += 1,
                Err(error) => report
                    .failed
                    .push(format!("{}: {}", job.url, Error::from(error))),
            }
        }
        online.save_fetch_index(&http.id, &index)?;
    }
    for upstream in upstreams {
        add_upstream(
            &mut report,
            upstream,
            apt.remove(upstream),
            cargo.remove(upstream),
        );
    }
    Ok(report)
}

/// Add what the phases did for `upstream` to the sync's report: its line,
/// then one per view.
fn add_upstream(
    report: &mut SyncReport,
    upstream: &str,
    apt: Option<crate::apt::Pending>,
    cargo: Option<crate::cargo::Pending>,
) {
    if let Some(pending) = apt {
        let apt_report = pending.finish();
        report.fetched += apt_report.fetched + apt_report.pool_fetched;
        report.unchanged += apt_report.unchanged;
        report
            .notes
            .push(format!("upstream {upstream}: {}", apt_report.summary()));
        for view in &apt_report.views {
            report
                .notes
                .push(format!("{}: {}", view.id, view.summary()));
        }
        report.failed.extend(apt_report.failed);
    }
    let Some(pending) = cargo else {
        return;
    };
    let cargo_report = pending.finish();
    report.fetched += cargo_report.index_files + cargo_report.crates;
    report.unchanged += cargo_report.unchanged;
    report
        .notes
        .push(format!("upstream {upstream}: {}", cargo_report.summary()));
    report.failed.extend(cargo_report.failed);
    report.notes.extend(cargo_report.notes);
}

/// The space check between the phases (B23): `needed` bytes of data files
/// whose size the metadata gives, and `unknown` more whose size it does not
/// (a cargo index gives none), against the free space of the store, which
/// `free` reads only when `needed` is not zero.
///
/// # Errors
/// Returns the refusal, naming both, when `needed` does not fit, or the
/// error of `free`.
fn check_space(
    needed: u64,
    unknown: u64,
    free: impl FnOnce() -> Result<u64, Error>,
    report: &mut SyncReport,
) -> Result<(), Error> {
    if unknown > 0 {
        report.notes.push(format!(
            "data phase: {unknown} files whose size the metadata does not give"
        ));
    }
    if needed == 0 {
        return Ok(());
    }
    let free = free()?;
    if needed > free {
        return Err(Error::NoSpace { needed, free });
    }
    Ok(())
}

/// Fetch one URL into the store: `None` when it is unchanged.
///
/// An interrupted download leaves its bytes in `tmp/partial/`, and the next
/// sync continues it with `Range` and `If-Range` (DESIGN §3.5). When the
/// server will not continue it, because the object changed or the server
/// ignores ranges, the download starts over at once.
///
/// # Errors
/// Returns [`Error::Fetch`] when the fetch fails or the store cannot keep
/// the file.
pub(crate) fn sync_url(
    online: &Online,
    engine: &Engine<impl Fetcher>,
    previous: Option<&IndexEntry>,
    url: &str,
) -> Result<Option<IndexEntry>, Error> {
    Ok(sync_url_status(online, engine, previous, url)?)
}

/// [`sync_url`], with the HTTP status of a failure that had one, so a
/// caller can tell a `404` from other failures (the apt sync tries the
/// next listed compression on a `404`, `docs/refs/apt.md` §4.3).
///
/// # Errors
/// As [`sync_url`], with the status in the [`FetchFailure`].
pub(crate) fn sync_url_status(
    online: &Online,
    engine: &Engine<impl Fetcher>,
    previous: Option<&IndexEntry>,
    url: &str,
) -> UrlResult {
    let job = UrlJob {
        url: url.to_string(),
        previous: previous.cloned(),
        expected: None,
    };
    sync_urls(online, engine, std::slice::from_ref(&job))
        .pop()
        .unwrap_or_else(|| Err(not_fetched(url, "not fetched")))
}

/// [`sync_url_status`] for each of `jobs`, at most `[sync]
/// fetch_concurrency` at once per host (B25, DESIGN §3.5), through the
/// engine (decision 39): the results in the order of `jobs`, whose URLs
/// are distinct (two downloads of one URL would share its partial file). Which
/// request finishes first changes nothing: each result is for its own
/// URL, and the store is by content.
///
/// The body of each is hashed as it streams into its partial file; putting
/// a finished file in the store blocks (redb, a rename), so a batch of more
/// than one does it on a writer thread of its own, one file at a time,
/// while the other requests go on.
pub(crate) fn sync_urls(
    online: &Online,
    engine: &Engine<impl Fetcher>,
    jobs: &[UrlJob],
) -> Vec<UrlResult> {
    if jobs.len() <= 1 {
        // One request: nothing else would wait on its store write.
        return batch(online, engine, jobs, &Writer::Inline);
    }
    std::thread::scope(|scope| {
        let (sender, receiver) = std::sync::mpsc::channel::<Write<'_>>();
        scope.spawn(move || {
            for write in receiver {
                write();
            }
        });
        let writer = Writer::Thread(sender);
        let results = batch(online, engine, jobs, &writer);
        // The writer thread ends with its channel.
        drop(writer);
        results
    })
}

/// Run `jobs` on `engine`, putting what they fetch in the store through
/// `writer`.
fn batch<'w>(
    online: &'w Online,
    engine: &Engine<impl Fetcher>,
    jobs: &[UrlJob],
    writer: &Writer<'w>,
) -> Vec<UrlResult> {
    engine.block_on(engine.batch(
        jobs,
        online.config.fetch_concurrency,
        |job| agm_fetch::host_of(&job.url),
        |job| fetch_url(online, engine.fetcher(), writer, job),
    ))
}

/// One store write, for a batch's writer thread.
type Write<'a> = Box<dyn FnOnce() + Send + 'a>;

/// Where a finished download is put in the store.
pub(crate) enum Writer<'a> {
    /// Here, at once: nothing else is in flight.
    Inline,
    /// On the batch's writer thread, while the other requests go on.
    Thread(std::sync::mpsc::Sender<Write<'a>>),
}

impl<'a> Writer<'a> {
    /// Run `work` and give its result: `None` when the writer thread has
    /// stopped.
    async fn run<T: Send + 'a>(&self, work: impl FnOnce() -> T + Send + 'a) -> Option<T> {
        match self {
            Writer::Inline => Some(work()),
            Writer::Thread(sender) => {
                let (done, result) = tokio::sync::oneshot::channel();
                sender
                    .send(Box::new(move || {
                        let _ = done.send(work());
                    }))
                    .ok()?;
                result.await.ok()
            }
        }
    }
}

/// What [`sync_url_status`] gives for one URL.
pub(crate) type UrlResult = Result<Option<IndexEntry>, FetchFailure>;

/// One URL for [`sync_urls`].
pub(crate) struct UrlJob {
    /// The URL.
    pub url: String,
    /// Its fetch index entry, for the validators.
    pub previous: Option<IndexEntry>,
    /// The SHA-256 its body must have, when published in advance (an apt
    /// `pool/` file, B6): a body that does not hash to it is refused and
    /// never stored (DESIGN §3.5, "Check on arrival").
    pub expected: Option<Hash>,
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
/// # Errors
/// The failure, with the HTTP status when a response had one; a body that
/// does not hash to the job's `expected` is a failure with no status.
async fn fetch_url<'w>(
    online: &'w Online,
    fetcher: &impl Fetcher,
    writer: &Writer<'w>,
    job: &UrlJob,
) -> UrlResult {
    let (url, expected) = (job.url.as_str(), job.expected);
    let failure = |status: Option<u16>, message: String| FetchFailure {
        url: url.to_string(),
        status,
        message,
    };
    // The validators are only worth sending when the blob they stand for
    // is still in the store.
    let known = match &job.previous {
        Some(entry) => online
            .store
            .contains(&entry.sha256)
            .map_err(|error| failure(None, error.to_string()))?
            .then_some(entry),
        None => None,
    };
    let partial = Partial::of(online, url).map_err(|error| failure(None, error.to_string()))?;
    let resume = partial.held();
    let get = Get {
        online,
        fetcher,
        writer,
        known,
        url,
        expected,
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
        Err(failed) => {
            partial.discard();
            Err(match failed {
                Failure::Fetch(FetchError::Status { status }) => {
                    failure(Some(status), FetchError::Status { status }.to_string())
                }
                Failure::Fetch(error) => failure(None, error.to_string()),
                Failure::Local(message) => failure(None, message),
            })
        }
    }
}

/// Why one download attempt failed.
enum Failure {
    /// The fetch itself.
    Fetch(FetchError),
    /// The local side: the partial file or the store.
    Local(String),
}

/// A local error as a [`Failure`].
fn local(error: impl std::fmt::Display) -> Failure {
    Failure::Local(error.to_string())
}

/// What one attempt at a URL needs.
struct Get<'a, 'w, F> {
    online: &'w Online,
    fetcher: &'a F,
    writer: &'a Writer<'w>,
    /// The fetch index entry whose validators are sent.
    known: Option<&'a IndexEntry>,
    url: &'a str,
    expected: Option<Hash>,
}

impl<F: Fetcher> Get<'_, '_, F> {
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
        let spec = FetchSpec {
            url: url.to_string(),
            etag: known.and_then(|entry| entry.etag.clone()),
            last_modified: known.and_then(|entry| entry.last_modified.clone()),
            expected_sha256: self.expected,
            range_from,
            if_range,
        };
        let mut file = if range_from > 0 {
            fs::OpenOptions::new().append(true).open(&partial.data)
        } else {
            fs::File::create(&partial.data)
        }
        .map_err(local)?;
        let existing = fs::File::open(&partial.data)
            .map_err(local)?
            .take(range_from);
        let response = fetch_resumable(self.fetcher, &spec, existing, &mut file, |headers| {
            partial.record(url, headers)
        })
        .await;
        // Whatever arrived stays on disk for the next attempt.
        file.sync_all().map_err(local)?;
        drop(file);
        let response = response.map_err(Failure::Fetch)?;
        if response.not_modified {
            return if known.is_some() {
                Ok(None)
            } else {
                Err(Failure::Local("304 without a validator".to_string()))
            };
        }
        let store = &self.online.store;
        let (sha256, size, data) = (response.sha256, response.size, partial.data.clone());
        self.writer
            .run(move || -> Result<(), String> {
                // A file the store keeps as a file is moved there, not
                // copied: a large `pool/` file never takes twice its size on
                // disk (B6).
                if size >= agm_core::store::DEFAULT_INLINE_MAX as u64 {
                    store
                        .adopt_file(&sha256, &data)
                        .map(drop)
                        .map_err(|error| error.to_string())
                } else {
                    let reader = fs::File::open(&data).map_err(|error| error.to_string())?;
                    store
                        .insert_reader(&sha256, Some(size), reader)
                        .map(drop)
                        .map_err(|error| error.to_string())
                }
            })
            .await
            .unwrap_or_else(|| Err("the store writer stopped".to_string()))
            .map_err(Failure::Local)?;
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
    use std::io::{self, Read};

    use agm_src_http::{BoxBody, ReadBody};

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
        };
        (headers, body.to_vec(), None)
    }

    fn online(tag: &str) -> Online {
        let dir = std::env::temp_dir().join(format!("agm-sync-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(crate::config::CONFIG_FILE),
            format!("[repository.tools]\nkind = \"http\"\nurls = [\"{URL}\"]\n"),
        )
        .unwrap();
        Online::open(&dir).unwrap()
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
    fn two_phases(tag: &str, bb: &[&str], bb_gone: bool) -> (Online, ByUrl) {
        let dir = std::env::temp_dir().join(format!("agm-sync-{tag}-{}", std::process::id()));
        if !dir.exists() {
            fs::create_dir_all(&dir).unwrap();
        }
        fs::write(
            dir.join(crate::config::CONFIG_FILE),
            format!(
                "[repository.tools]\nkind = \"http\"\nurls = [\"{URL}\"]\n\n\
                 [repository.zz]\nkind = \"cargo\"\npins = [\"aa@1\"]\n\n\
                 [repository.ab]\nfrom = \"zz\"\npins = [\"bb@1\"]\n"
            ),
        )
        .unwrap();
        let online = Online::open(&dir).unwrap();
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
            online: dir,
            calls: RefCell::new(Vec::new()),
        };
        (online, fetcher)
    }

    #[test]
    fn a_sync_reads_all_metadata_then_fetches_subset_views_first_in_file_order() {
        let _ = fs::remove_dir_all(
            std::env::temp_dir().join(format!("agm-sync-phases-{}", std::process::id())),
        );
        let (online, fetcher) = two_phases("phases", &["1.0.0"], false);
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
        let _ = fs::remove_dir_all(&online.dir);
    }

    #[test]
    fn a_listed_file_gone_in_the_data_phase_fails_its_view_only() {
        let _ = fs::remove_dir_all(
            std::env::temp_dir().join(format!("agm-sync-moved-{}", std::process::id())),
        );
        let (online, fetcher) = two_phases("moved", &["1.0.0"], false);
        run(&online, &fetcher).unwrap();
        let before = fs::read(online.selection_path("ab")).unwrap();
        drop(online);
        // Upstream publishes bb 1.0.1 in its index, then drops the file
        // before the data phase asks for it.
        let (online, fetcher) = two_phases("moved", &["1.0.0", "1.0.1"], true);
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
        let _ = fs::remove_dir_all(&online.dir);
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
        let dir =
            std::env::temp_dir().join(format!("agm-sync-limit-{limit}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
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
        let index = fs::read(dir.join("fetch-index/zz.json")).unwrap();
        let selection = fs::read(online.selection_path("zz")).unwrap();
        drop(online);
        let _ = fs::remove_dir_all(&dir);
        let seen = std::mem::take(&mut *seen.lock().unwrap());
        (seen, index, selection, root)
    }

    #[test]
    fn metadata_is_fetched_at_once_within_the_limit_and_writes_the_same() {
        let (seen, index, selection, root) = sync_with_limit(4);
        // The ten index files of the second level, four at a time.
        assert_eq!(seen.most["index.crates.io"], 4, "{:?}", seen.most);
        let (alone, index_alone, selection_alone, root_alone) = sync_with_limit(1);
        assert_eq!(alone.most["index.crates.io"], 1);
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
        let index = online.fetch_index("pool").unwrap();
        for (url, body) in &files {
            assert_eq!(index.get(url).unwrap().sha256, Hash::of(body));
            assert_eq!(
                online.store.get(&Hash::of(body)).unwrap().as_ref(),
                Some(body)
            );
        }
    }

    #[test]
    fn data_that_does_not_fit_is_refused() {
        let mut report = SyncReport::default();
        assert!(check_space(10, 0, || Ok(10), &mut report).is_ok());
        let refused = check_space(11, 0, || Ok(10), &mut report).unwrap_err();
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
        assert!(check_space(0, 3, unread, &mut report).is_ok());
        assert_eq!(
            report.notes,
            ["data phase: 3 files whose size the metadata does not give"]
        );
        assert!(check_space(5, 0, || Ok(5), &mut report).is_ok());
        let unreadable = check_space(
            5,
            0,
            || Err(Error::Export("no statvfs".to_string())),
            &mut report,
        );
        assert_eq!(unreadable.unwrap_err().to_string(), "no statvfs");
        assert!(check_space(6, 0, || Ok(5), &mut report).is_err());
    }

    #[test]
    fn a_cargo_repository_with_nothing_selected_syncs_nothing() {
        // A5 routes a cargo repository through its own sync; with no pins
        // and no lockfiles there is nothing to fetch, and the selection is
        // saved empty rather than the repository being skipped. The db
        // dump is asked for first; its absence is only a note (A7).
        let dir = std::env::temp_dir().join(format!("agm-sync-cargo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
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
        let _ = fs::remove_dir_all(&online.dir);
    }

    #[test]
    fn an_interrupted_download_resumes_where_it_stopped() {
        let online = online("resume");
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
        let _ = fs::remove_dir_all(&online.dir);
    }

    #[test]
    fn a_changed_object_starts_over() {
        let online = online("changed");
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
        let _ = fs::remove_dir_all(&online.dir);
    }

    #[test]
    fn a_download_without_a_validator_is_not_resumed() {
        let online = online("no-validator");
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
        let _ = fs::remove_dir_all(&online.dir);
    }
}
