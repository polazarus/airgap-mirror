//! `agm sync`, `agm plan` and `agm export` for the `http` kind (DESIGN
//! §11.3, "The phase 1a commands").

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use agm_core::build::{SnapshotFile, SnapshotSpec, build_snapshot};
use agm_core::history::{History, RecordRef, Snapshot};
use agm_core::root::{Kind, Root};
use agm_core::store::Hash;
use agm_core::volume::{Base, Transition, bundle_id};
use agm_export::media::Media;
use agm_export::{
    BuiltVolume, WriteOptions, carried_files, declared_structural, plan_volumes, read_back,
    write_volume,
};
use agm_src_http::{FetchError, FetchSpec, Fetcher, Headers, IndexEntry, fetch_resumable};

use crate::online::{Online, Release, ReleaseSnapshot, Repository};

/// What `agm sync` did.
#[derive(Debug, Default)]
pub(crate) struct SyncReport {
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
/// Returns the message for stderr when a fetch index or the store cannot
/// be read or written, or the data does not fit. A failed URL or view is
/// in the report instead.
pub(crate) fn sync(
    online: &Online,
    now: jiff::Timestamp,
    fetcher: &mut impl Fetcher,
) -> Result<SyncReport, String> {
    sync_within(online, now, fetcher, free_space)
}

/// [`sync`], with `free` reading the free space of the store's directory
/// for the space check.
///
/// # Errors
/// As [`sync`].
pub(crate) fn sync_within(
    online: &Online,
    now: jiff::Timestamp,
    fetcher: &mut impl Fetcher,
    free: impl FnOnce(&Path) -> Result<u64, String>,
) -> Result<SyncReport, String> {
    let mut report = SyncReport::default();
    let config = &online.config;
    let in_order = || config.order.iter().map(|id| &config.repositories[id]);
    // The metadata phase, upstream by upstream, when its first view comes.
    let mut apt: BTreeMap<&str, crate::apt_sync::Pending> = BTreeMap::new();
    let mut cargo: BTreeMap<&str, crate::cargo_sync::Pending> = BTreeMap::new();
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
            match crate::apt_sync::metadata(online, upstream, &views, fetcher) {
                Ok(pending) => {
                    apt.insert(upstream, pending);
                }
                Err(error) => report.failed.push(error),
            }
        } else if repository.cargo().is_some() {
            let views: Vec<_> = in_order()
                .filter_map(Repository::cargo)
                .filter(|other| other.upstream == upstream)
                .collect();
            match crate::cargo_sync::metadata(online, &views, now, fetcher) {
                Ok(pending) => {
                    cargo.insert(upstream, pending);
                }
                Err(error) => report.failed.push(error),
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
                pending.data(online, &apt_view.id, fetcher)?;
            }
            continue;
        }
        if let Some(cargo_view) = repository.cargo() {
            if let Some(pending) = cargo.get_mut(cargo_view.upstream.as_str()) {
                pending.data(online, &cargo_view.id, fetcher)?;
            }
            continue;
        }
        let Some(http) = repository.http() else {
            continue;
        };
        let mut index = online.fetch_index(&http.id)?;
        for url in &http.urls {
            match sync_url(online, fetcher, index.get(url), url) {
                Ok(Some(entry)) => {
                    index.insert(entry);
                    report.fetched += 1;
                }
                Ok(None) => report.unchanged += 1,
                Err(error) => report.failed.push(format!("{url}: {error}")),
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
    apt: Option<crate::apt_sync::Pending>,
    cargo: Option<crate::cargo_sync::Pending>,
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
    free: impl FnOnce() -> Result<u64, String>,
    report: &mut SyncReport,
) -> Result<(), String> {
    if unknown > 0 {
        report.notes.push(format!(
            "data phase: {unknown} files whose size the metadata does not give"
        ));
    }
    if needed == 0 {
        return Ok(());
    }
    space_refusal(needed, free()?).map_or(Ok(()), Err)
}

/// The refusal when `needed` bytes do not fit in `free`.
fn space_refusal(needed: u64, free: u64) -> Option<String> {
    (needed > free).then(|| {
        format!(
            "the data phase needs {needed} bytes and the store has {free} free; nothing was \
             downloaded past the metadata: free space or narrow the views"
        )
    })
}

/// Fetch one URL into the store: `None` when it is unchanged.
///
/// An interrupted download leaves its bytes in `tmp/partial/`, and the next
/// sync continues it with `Range` and `If-Range` (DESIGN §3.5). When the
/// server will not continue it, because the object changed or the server
/// ignores ranges, the download starts over at once.
pub(crate) fn sync_url(
    online: &Online,
    fetcher: &mut impl Fetcher,
    previous: Option<&IndexEntry>,
    url: &str,
) -> Result<Option<IndexEntry>, String> {
    sync_url_status(online, fetcher, previous, url).map_err(|(_, message)| message)
}

/// [`sync_url`], with the HTTP status of a failure that had one, so a
/// caller can tell a `404` from other failures (the apt sync tries the
/// next listed compression on a `404`, `docs/refs/apt.md` §4.3).
pub(crate) fn sync_url_status(
    online: &Online,
    fetcher: &mut impl Fetcher,
    previous: Option<&IndexEntry>,
    url: &str,
) -> Result<Option<IndexEntry>, (Option<u16>, String)> {
    sync_url_expecting(online, fetcher, previous, url, None)
}

/// [`sync_url_status`] for a file whose SHA-256 is published in advance
/// (an apt `pool/` file, B6): a body that does not hash to `expected` is
/// refused and never stored (DESIGN §3.5, "Check on arrival").
pub(crate) fn sync_url_expecting(
    online: &Online,
    fetcher: &mut impl Fetcher,
    previous: Option<&IndexEntry>,
    url: &str,
    expected: Option<Hash>,
) -> UrlResult {
    // The validators are only worth sending when the blob they stand for
    // is still in the store.
    let known = match previous {
        Some(entry) => online
            .store
            .contains(&entry.sha256)
            .map_err(|error| (None, error.to_string()))?
            .then_some(entry),
        None => None,
    };
    let partial = Partial::of(online, url).map_err(|error| (None, error))?;
    let resume = partial.held();
    let result = match attempt(online, fetcher, known, (url, expected), &partial, resume) {
        Err(Failure::Fetch(FetchError::RangeIgnored)) => {
            attempt(online, fetcher, known, (url, expected), &partial, None)
        }
        other => other,
    };
    match result {
        Ok(entry) => {
            partial.discard();
            Ok(entry)
        }
        // A transfer that broke off is continued by the next sync.
        Err(Failure::Fetch(error @ FetchError::Io(_))) => Err((None, error.to_string())),
        Err(failure) => {
            partial.discard();
            Err(match failure {
                Failure::Fetch(FetchError::Status { status }) => {
                    (Some(status), FetchError::Status { status }.to_string())
                }
                Failure::Fetch(error) => (None, error.to_string()),
                Failure::Local(message) => (None, message),
            })
        }
    }
}

/// What [`sync_url_status`] gives for one URL.
pub(crate) type UrlResult = Result<Option<IndexEntry>, (Option<u16>, String)>;

/// One URL for [`sync_urls`].
pub(crate) struct UrlJob {
    /// The URL.
    pub url: String,
    /// Its fetch index entry, for the validators.
    pub previous: Option<IndexEntry>,
    /// The SHA-256 its body must have, when published in advance.
    pub expected: Option<Hash>,
}

/// [`sync_url_status`] for each of `jobs` (a URL and its fetch index entry,
/// if any), at most `[sync] fetch_concurrency` at once per host (B25,
/// DESIGN §3.5): the results in the order of `jobs`.
///
/// Each host gets its own workers, each with its own fork of `fetcher` and
/// so its own connections. A fetcher that cannot fork, a limit of 1 or a
/// single job sends them one at a time, through `fetcher`. Which request
/// finishes first changes nothing: each result is for its own URL, and the
/// store is by content.
pub(crate) fn sync_urls(
    online: &Online,
    fetcher: &mut impl Fetcher,
    jobs: &[UrlJob],
) -> Vec<UrlResult> {
    let limit = online.config.fetch_concurrency;
    if limit <= 1 || jobs.len() <= 1 {
        return jobs.iter().map(|job| one(online, fetcher, job)).collect();
    }
    let mut hosts: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (at, job) in jobs.iter().enumerate() {
        hosts.entry(host_of(&job.url)).or_default().push(at);
    }
    // One fork per worker, made here, before any thread starts.
    let mut workers: Vec<(Box<dyn Fetcher + Send>, &Queue)> = Vec::new();
    let queues: Vec<Queue> = hosts
        .values()
        .map(|ats| std::sync::Mutex::new(ats.iter().rev().copied().collect()))
        .collect();
    for (queue, ats) in queues.iter().zip(hosts.values()) {
        for _ in 0..limit.min(ats.len()) {
            let Some(fork) = fetcher.fork() else {
                return jobs.iter().map(|job| one(online, fetcher, job)).collect();
            };
            workers.push((fork, queue));
        }
    }
    let results: std::sync::Mutex<Vec<Option<UrlResult>>> =
        std::sync::Mutex::new(jobs.iter().map(|_| None).collect());
    std::thread::scope(|scope| {
        for (mut fork, queue) in workers {
            let results = &results;
            scope.spawn(move || {
                loop {
                    let next = queue.lock().map_or(None, |mut queue| queue.pop());
                    let Some(at) = next else { break };
                    let result = one(online, &mut fork, &jobs[at]);
                    if let Ok(mut results) = results.lock() {
                        results[at] = Some(result);
                    }
                }
            });
        }
    });
    results
        .into_inner()
        .unwrap_or_default()
        .into_iter()
        .map(|result| result.unwrap_or_else(|| Err((None, "not fetched".to_string()))))
        .collect()
}

/// One job of [`sync_urls`].
fn one(online: &Online, fetcher: &mut impl Fetcher, job: &UrlJob) -> UrlResult {
    sync_url_expecting(
        online,
        fetcher,
        job.previous.as_ref(),
        &job.url,
        job.expected,
    )
}

/// The jobs one host has left, by their place in the list, next last.
type Queue = std::sync::Mutex<Vec<usize>>;

/// The host of `url`, with its port: what the per-host limit counts.
fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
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

/// Fetch `url` once into the partial file, from offset `resume.held` when
/// resuming, and store it when complete.
fn attempt(
    online: &Online,
    fetcher: &mut impl Fetcher,
    known: Option<&IndexEntry>,
    (url, expected): (&str, Option<Hash>),
    partial: &Partial,
    resume: Option<Resume>,
) -> Result<Option<IndexEntry>, Failure> {
    let (range_from, if_range) = match resume {
        Some(resume) => (resume.held, Some(resume.validator)),
        None => (0, None),
    };
    let spec = FetchSpec {
        url: url.to_string(),
        etag: known.and_then(|entry| entry.etag.clone()),
        last_modified: known.and_then(|entry| entry.last_modified.clone()),
        expected_sha256: expected,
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
    let response = fetch_resumable(fetcher, &spec, existing, &mut file, |headers| {
        partial.record(url, headers)
    });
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
    // A file the store keeps as a file is moved there, not copied: a large
    // `pool/` file never takes twice its size on disk (B6).
    if response.size >= agm_core::store::DEFAULT_INLINE_MAX as u64 {
        online
            .store
            .adopt_file(&response.sha256, &partial.data)
            .map_err(local)?;
    } else {
        let reader = fs::File::open(&partial.data).map_err(local)?;
        online
            .store
            .insert_reader(&response.sha256, Some(response.size), reader)
            .map_err(local)?;
    }
    Ok(Some(IndexEntry {
        url: url.to_string(),
        etag: response.headers.etag,
        last_modified: response.headers.last_modified,
        sha256: response.sha256,
        size: response.size,
    }))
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
    fn of(online: &Online, url: &str) -> Result<Self, String> {
        let dir = online.tmp().join("partial");
        fs::create_dir_all(&dir).map_err(|error| format!("creating {}: {error}", dir.display()))?;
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

/// Build the snapshot of each repository's fetch index and record it when
/// its tree changed (DESIGN §11.3). Returns one line per repository.
///
/// # Errors
/// Returns the message for stderr when a fetch index, a history or the
/// store cannot be read or written, or a snapshot cannot be built.
pub(crate) fn plan(online: &Online, reference_time: &str) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    for repository in online.config.repositories.values() {
        let built = match repository {
            Repository::Http(http) => plan_http(online, http)?,
            Repository::Cargo(cargo) => crate::cargo_sync::plan(online, cargo)?,
            Repository::Apt(apt) => Built::Skip(format!(
                "{}: apt snapshots come with task B7; `agm sync` fetches the metadata",
                apt.id
            )),
        };
        let planned = match built {
            Built::Skip(line) => {
                lines.push(line);
                continue;
            }
            Built::Go(planned) => planned,
        };
        lines.push(record(online, reference_time, repository.id(), planned)?);
    }
    Ok(lines)
}

/// What a repository's planner produced.
pub(crate) enum Built {
    /// Nothing to plan, with the line that says why.
    Skip(String),
    /// The files of the next snapshot, and what identified the upstream.
    Go(Planned),
}

/// One repository's files, ready to be a snapshot.
pub(crate) struct Planned {
    /// The files the snapshot serves.
    pub files: Vec<agm_core::build::SnapshotFile>,
    /// Free text identifying the upstream state (DESIGN §3.2).
    pub upstream_point: String,
    /// What the plan line adds, such as the URLs not fetched yet.
    pub note: String,
    /// The source kind of the snapshot.
    pub kind: Kind,
    /// The upstream, when the repository is a view of another (decision
    /// 38, protocol §3.1); apt always names it, with its suites (B7).
    pub view: Option<agm_core::root::View>,
}

/// Plan an `http` repository from its fetch index.
fn plan_http(online: &Online, http: &crate::online::HttpRepository) -> Result<Built, String> {
    let index = online.fetch_index(&http.id)?;
    let mut files = Vec::new();
    let mut absent = 0;
    for url in &http.urls {
        match index.get(url) {
            Some(entry) => files.push(SnapshotFile {
                path: agm_core::url::served_path(url)
                    .map_err(|error| format!("{}: {error}", http.id))?
                    .to_string(),
                hash: entry.sha256,
                size: entry.size,
            }),
            None => absent += 1,
        }
    }
    if files.is_empty() {
        return Ok(Built::Skip(format!(
            "{}: nothing fetched yet; run `agm sync`",
            http.id
        )));
    }
    Ok(Built::Go(Planned {
        files,
        upstream_point: Hash::of(index.to_cjson().as_bytes()).to_hex(),
        note: if absent > 0 {
            format!(" ({absent} URLs not fetched yet)")
        } else {
            String::new()
        },
        kind: Kind::Http,
        view: None,
    }))
}

/// Record the planned snapshot of `id`, or say that nothing changed.
fn record(
    online: &Online,
    reference_time: &str,
    id: &str,
    planned: Planned,
) -> Result<String, String> {
    let mut history = online
        .store
        .snapshots(id)
        .map_err(|error| error.to_string())?
        .unwrap_or_else(|| History::new(id));
    let latest = history.latest().cloned();
    let seq = latest.as_ref().map_or(1, |snapshot| snapshot.seq + 1);
    let root = build_snapshot(
        &online.store,
        &SnapshotSpec {
            repository: id.to_string(),
            kind: planned.kind,
            seq,
            created: reference_time.to_string(),
            upstream_point: planned.upstream_point,
            parent: latest.as_ref().map(|snapshot| snapshot.root),
            files: planned.files,
            view: planned.view.clone(),
        },
    )
    .map_err(|error| format!("{id}: {error}"))?;
    let unchanged = match &latest {
        // A new upstream is a new snapshot, even over the same tree: the
        // site checks it (B20).
        Some(snapshot) => {
            let (before, now) = (root_of(online, snapshot.root)?, root_of(online, root)?);
            before.tree == now.tree && before.view == now.view
        }
        None => false,
    };
    if unchanged {
        let seq = latest.map_or(0, |snapshot| snapshot.seq);
        return Ok(format!("{id}: unchanged at #{seq}{}", planned.note));
    }
    history
        .push_snapshot(Snapshot {
            seq,
            root,
            created: reference_time.to_string(),
        })
        .map_err(|error| format!("{id}: {error}"))?;
    let mut txn = online
        .store
        .begin_write()
        .map_err(|error| error.to_string())?;
    txn.put_snapshots(&history)
        .map_err(|error| error.to_string())?;
    txn.commit().map_err(|error| error.to_string())?;
    Ok(format!("{id}: #{seq} {root}{}", planned.note))
}

/// The root document `root`.
fn root_of(online: &Online, root: Hash) -> Result<Root, String> {
    let bytes = online
        .store
        .get(&root)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("the root {root} is not in the store"))?;
    let text = std::str::from_utf8(&bytes).map_err(|_| format!("the root {root} is not text"))?;
    Root::from_cjson(text).map_err(|error| format!("the root {root}: {error}"))
}

/// What `agm export` writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExportKind {
    /// The next release of this channel (protocol §5.6).
    Channel(String),
    /// A seed: every repository from nothing.
    Seed,
}

/// Write the volumes of a channel release or a seed to `to` (DESIGN
/// §11.3), read them back, and record what they carried.
///
/// With a nonzero `volume_size`, no volume holds more than that many
/// bytes: transitions are spread over volumes, and one too big for a
/// volume is split into carry transitions (protocol §5.3). Otherwise
/// there is one volume.
///
/// # Errors
/// Returns the message for stderr when the channel is unknown, nothing
/// changed, or a volume cannot be planned, written or read back.
#[cfg(test)]
pub(crate) fn export(
    online: &Online,
    kind: &ExportKind,
    to: &Path,
    reference_time: &str,
    volume_size: u64,
) -> Result<Vec<BuiltVolume>, String> {
    export_to(online, kind, to, reference_time, volume_size, None)
}

/// [`export`] for a transfer medium (protocol §5.8): the volumes are
/// checked against its rules before they are written, and no bigger than
/// it holds. On exFAT and NTFS that is the free space at `to`, so the
/// export must fit in one volume there.
///
/// # Errors
/// As [`export`], and when a volume would not fit its medium.
pub(crate) fn export_to(
    online: &Online,
    kind: &ExportKind,
    to: &Path,
    reference_time: &str,
    volume_size: u64,
    media: Option<Media>,
) -> Result<Vec<BuiltVolume>, String> {
    let volume_size = media_volume_size(to, volume_size, media)?;
    let current = latest_snapshots(online)?;
    let mut releases = None;
    let mut transitions = Vec::new();
    // The leaves the kept roots' sources declare structural (protocol §3.3).
    let mut declared = BTreeSet::new();
    match kind {
        ExportKind::Seed => {
            for (id, snapshot) in &current {
                transitions.push(transition(
                    online,
                    id,
                    vec![None],
                    *snapshot,
                    &mut declared,
                )?);
            }
        }
        ExportKind::Channel(name) => {
            let channel = online
                .config
                .channels
                .get(name)
                .ok_or_else(|| format!("no channel {name:?} in the configuration"))?;
            let list = online.releases(name)?;
            let window = usize::try_from(channel.overlap).unwrap_or(usize::MAX);
            let previous: Vec<&Release> = list.releases.iter().rev().take(window).collect();
            for (id, snapshot) in &current {
                if previous
                    .first()
                    .and_then(|release| release.snapshots.get(id))
                    .is_some_and(|last| last.seq == snapshot.seq)
                {
                    continue;
                }
                let bases: BTreeMap<u64, Hash> = previous
                    .iter()
                    .filter_map(|release| release.snapshots.get(id))
                    .filter(|base| base.seq < snapshot.seq)
                    .map(|base| (base.seq, base.root))
                    .collect();
                let bases: Vec<Option<Base>> = if bases.is_empty() {
                    vec![None]
                } else {
                    bases
                        .into_iter()
                        .map(|(seq, root)| Some(Base { seq, root }))
                        .collect()
                };
                transitions.push(transition(online, id, bases, *snapshot, &mut declared)?);
            }
            releases = Some(list);
        }
    }
    if transitions.is_empty() {
        return Err(match kind {
            ExportKind::Seed => "no repository has a snapshot yet; run `agm plan`".to_string(),
            ExportKind::Channel(name) => {
                format!("nothing changed since the last release of {name}; no volume written")
            }
        });
    }
    let bundle = bundle_id(reference_time, &transitions).map_err(|error| error.to_string())?;
    // The plan and the volumes read in one transaction (check C5).
    let blobs = online.store.reader().map_err(|error| error.to_string())?;
    let mut plans = plan_volumes(
        &blobs,
        &bundle,
        reference_time,
        transitions,
        &declared,
        volume_size,
    )
    .map_err(|error| format!("planning the volumes: {error}"))?;
    // Every volume carries every signed trust statement (protocol §9.3).
    let trust = crate::trust_chain::carried(&online.dir)?;
    for plan in &mut plans {
        plan.trust.clone_from(&trust);
    }
    let built = write_volumes(online, plans, to, volume_size, media)?;
    // The history records each transition whole: carries are only how it
    // travels (protocol §5.3). The records are written from the volumes
    // that were just built, so the file list is never held twice.
    record_transitions(online, &built)?;
    if let Some(mut list) = releases {
        list.releases.push(Release {
            n: list.releases.len() as u64 + 1,
            created: reference_time.to_string(),
            bundle,
            snapshots: current,
        });
        online.save_releases(&list)?;
    }
    Ok(built)
}

/// The latest snapshot of each configured repository that has one.
fn latest_snapshots(online: &Online) -> Result<BTreeMap<String, ReleaseSnapshot>, String> {
    let mut current = BTreeMap::new();
    for id in online.config.repositories.keys() {
        let history = online
            .store
            .snapshots(id)
            .map_err(|error| error.to_string())?;
        if let Some(latest) = history.as_ref().and_then(History::latest) {
            current.insert(
                id.clone(),
                ReleaseSnapshot {
                    seq: latest.seq,
                    root: latest.root,
                },
            );
        }
    }
    Ok(current)
}

/// The most bytes per volume: `volume_size` (0: no limit), and no more
/// than the medium holds (protocol §5.8).
fn media_volume_size(to: &Path, volume_size: u64, media: Option<Media>) -> Result<u64, String> {
    Ok(match media {
        None => volume_size,
        Some(media) => {
            let free = if media.sized_by_free_space() {
                fs::create_dir_all(to)
                    .map_err(|error| format!("creating {}: {error}", to.display()))?;
                free_space(to)?
            } else {
                0
            };
            let fits = media.volume_bytes(free);
            if fits == 0 {
                return Err(format!("{} has no room for a volume", to.display()));
            }
            if volume_size == 0 {
                fits
            } else {
                volume_size.min(fits)
            }
        }
    })
}

/// The bytes free for an unprivileged user at `path`.
#[cfg(unix)]
fn free_space(path: &Path) -> Result<u64, String> {
    let stat = nix::sys::statvfs::statvfs(path)
        .map_err(|error| format!("reading the free space of {}: {error}", path.display()))?;
    #[allow(
        clippy::useless_conversion,
        reason = "the field types are u32 on some Unix systems"
    )]
    let free = u64::from(stat.blocks_available()).saturating_mul(u64::from(stat.fragment_size()));
    Ok(free)
}

#[cfg(not(unix))]
fn free_space(path: &Path) -> Result<u64, String> {
    Err(format!(
        "cannot read the free space of {} here; give --volume-size",
        path.display()
    ))
}

/// Write each planned volume below `to`, at most `volume_size` bytes
/// each (0: no limit), and read each back (protocol §5.8).
fn write_volumes(
    online: &Online,
    plans: Vec<agm_export::VolumePlan>,
    to: &Path,
    volume_size: u64,
    media: Option<Media>,
) -> Result<Vec<BuiltVolume>, String> {
    if let Some(media) = media
        && media.sized_by_free_space()
        && plans.len() > 1
    {
        return Err(format!(
            "the export needs {} volumes of the free space at {}; export to a directory with \
             --volume-size and copy each volume to its own medium",
            plans.len(),
            to.display()
        ));
    }
    fs::create_dir_all(to).map_err(|error| format!("creating {}: {error}", to.display()))?;
    let mut options = WriteOptions {
        max_volume_bytes: volume_size,
        ..WriteOptions::default()
    };
    if let Some(media) = media {
        media.apply(&mut options);
    }
    // Every blob is read in one transaction (check C5).
    let blobs = online.store.reader().map_err(|error| error.to_string())?;
    let mut built = Vec::with_capacity(plans.len());
    for plan in plans {
        let number = plan.volume;
        let volume = write_volume(plan, &blobs, to, &options)
            .map_err(|error| format!("writing volume {number}: {error}"))?;
        let read =
            read_back(&volume).map_err(|error| format!("reading volume {number} back: {error}"))?;
        if !read.missing.is_empty() || !read.bad.is_empty() {
            return Err(format!(
                "volume {number} reads back with {} files missing and {} bad",
                read.missing.len(),
                read.bad.len()
            ));
        }
        built.push(volume);
    }
    Ok(built)
}

/// The transition of `id` to `snapshot` from `bases`: `keep` is the
/// result and the newest base (protocol §5.6), and its files are what
/// some base lacks (protocol §5.1). The leaves its source declares
/// structural are left out of its files and added to `declared`.
fn transition(
    online: &Online,
    id: &str,
    bases: Vec<Option<Base>>,
    snapshot: ReleaseSnapshot,
    declared: &mut BTreeSet<Hash>,
) -> Result<Transition, String> {
    let mut keep = vec![snapshot.root];
    if let Some(Some(newest)) = bases.last() {
        keep.push(newest.root);
    }
    // This transition's own declared leaves decide its payload; the union
    // over the export is what the volumes carry as structural.
    let mut own = BTreeSet::new();
    for root in &keep {
        own.extend(
            declared_structural(&online.store, *root).map_err(|error| format!("{id}: {error}"))?,
        );
    }
    let files = carried_files(&online.store, &keep, &bases, &own)
        .map_err(|error| format!("{id}: {error}"))?;
    declared.extend(own);
    Ok(Transition {
        repository: id.to_string(),
        bases,
        result: Base {
            seq: snapshot.seq,
            root: snapshot.root,
        },
        keep,
        needs: Vec::new(),
        files,
    })
}

/// Record the export's transitions in their histories (protocol §4.0).
fn record_transitions(online: &Online, volumes: &[BuiltVolume]) -> Result<(), String> {
    // The transitions of one repository and one result snapshot travel
    // together: an export writes one transition per repository, and one too
    // big for a volume is split into carries, which are only how its files
    // travel (protocol §5.3). The pieces of each are collected in the order
    // they were written, carries first.
    let mut groups: BTreeMap<(String, u64), Vec<&Transition>> = BTreeMap::new();
    for volume in volumes {
        for transition in &volume.manifest.transitions {
            groups
                .entry((transition.repository.clone(), transition.result.seq))
                .or_default()
                .push(transition);
        }
    }
    let mut txn = online
        .store
        .begin_write()
        .map_err(|error| error.to_string())?;
    for ((repository, _), pieces) in groups {
        if pieces.len() == 1 {
            let transition = pieces[0];
            let tid = transition.tid().map_err(|error| error.to_string())?;
            if online
                .store
                .has_transition(&repository, &tid)
                .map_err(|error| error.to_string())?
            {
                continue;
            }
            txn.put_transition(
                &repository,
                RecordRef {
                    bases: &transition.bases,
                    result: transition.result,
                    keep: &transition.keep,
                    tid: &tid,
                    files: &transition.files,
                },
            )
            .map_err(|error| format!("{repository}: {error}"))?;
            continue;
        }
        // A split transition: its files are the carries' in volume order,
        // then its own, which a main transition has none of.
        let main = pieces
            .iter()
            .find(|transition| !transition.needs.is_empty())
            .ok_or_else(|| format!("{repository}: a split transition lost its main piece"))?;
        let mut files = Vec::new();
        for piece in pieces.iter().filter(|piece| piece.needs.is_empty()) {
            files.extend(piece.files.iter().cloned());
        }
        files.extend(main.files.iter().cloned());
        let whole = Transition {
            repository: main.repository.clone(),
            bases: main.bases.clone(),
            result: main.result,
            keep: main.keep.clone(),
            needs: Vec::new(),
            files,
        };
        let tid = whole.tid().map_err(|error| error.to_string())?;
        if online
            .store
            .has_transition(&repository, &tid)
            .map_err(|error| error.to_string())?
        {
            continue;
        }
        txn.put_transition(
            &repository,
            RecordRef {
                bases: &whole.bases,
                result: whole.result,
                keep: &whole.keep,
                tid: &tid,
                files: &whole.files,
            },
        )
        .map_err(|error| format!("{repository}: {error}"))?;
    }
    txn.commit().map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read};

    use super::*;

    const URL: &str = "https://example.org/tool.tar.gz";

    /// One scripted answer: headers, a body, and the byte after which
    /// the connection breaks, if it does.
    type Answer = (Headers, Vec<u8>, Option<usize>);

    /// A fetcher that plays scripted answers in order and keeps the
    /// requests.
    struct Scripted {
        answers: Vec<Answer>,
        calls: Vec<FetchSpec>,
    }

    impl Fetcher for Scripted {
        fn get<'a>(
            &'a mut self,
            spec: &FetchSpec,
        ) -> Result<(Headers, Box<dyn Read + 'a>), FetchError> {
            self.calls.push(spec.clone());
            let (headers, body, breaks) = self.answers.remove(0);
            let cut = breaks.unwrap_or(body.len());
            let rest: Box<dyn Read> = match breaks {
                Some(_) => Box::new(Broken),
                None => Box::new(io::empty()),
            };
            Ok((
                headers,
                Box::new(io::Cursor::new(body[..cut].to_vec()).chain(rest)),
            ))
        }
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
            dir.join(crate::online::CONFIG_FILE),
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
        calls: Vec<(String, Vec<String>)>,
    }

    impl Fetcher for ByUrl {
        fn get<'a>(
            &'a mut self,
            spec: &FetchSpec,
        ) -> Result<(Headers, Box<dyn Read + 'a>), FetchError> {
            let mut saved: Vec<String> = fs::read_dir(self.online.join("selection")).map_or_else(
                |_| Vec::new(),
                |entries| {
                    entries
                        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                        .collect()
                },
            );
            saved.sort();
            self.calls.push((spec.url.clone(), saved));
            let (headers, body, _) = match self.files.get(&spec.url) {
                Some(body) => answer(200, None, None, body),
                None => answer(404, None, None, b""),
            };
            Ok((headers, Box::new(io::Cursor::new(body))))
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
            dir.join(crate::online::CONFIG_FILE),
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
            calls: Vec::new(),
        };
        (online, fetcher)
    }

    #[test]
    fn a_sync_reads_all_metadata_then_fetches_subset_views_first_in_file_order() {
        let _ = fs::remove_dir_all(
            std::env::temp_dir().join(format!("agm-sync-phases-{}", std::process::id())),
        );
        let (online, mut fetcher) = two_phases("phases", &["1.0.0"], false);
        assert_eq!(online.config.order, ["tools", "zz", "ab"]);
        let report = sync(&online, now(), &mut fetcher).unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        let at = |url: &str| {
            fetcher
                .calls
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
        assert_eq!(fetcher.calls[at(&bb)].1, ["zz.json"]);
        // The http repository is a full one: after both subset views,
        // though declared first.
        assert_eq!(fetcher.calls[at(URL)].1, ["ab.json", "zz.json"]);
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
        let (online, mut fetcher) = two_phases("moved", &["1.0.0"], false);
        sync(&online, now(), &mut fetcher).unwrap();
        let before = fs::read(online.selection_path("ab")).unwrap();
        drop(online);
        // Upstream publishes bb 1.0.1 in its index, then drops the file
        // before the data phase asks for it.
        let (online, mut fetcher) = two_phases("moved", &["1.0.0", "1.0.1"], true);
        let report = sync(&online, now(), &mut fetcher).unwrap();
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
            fetcher.calls.iter().any(|(url, _)| url == URL),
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
        asked: Vec<String>,
    }

    /// A fake upstream that takes a while to answer and forks, sharing what
    /// it saw (B25).
    #[derive(Clone)]
    struct Slow {
        files: std::sync::Arc<BTreeMap<String, Vec<u8>>>,
        seen: std::sync::Arc<std::sync::Mutex<Seen>>,
    }

    impl Fetcher for Slow {
        fn get<'a>(
            &'a mut self,
            spec: &FetchSpec,
        ) -> Result<(Headers, Box<dyn Read + 'a>), FetchError> {
            let host = host_of(&spec.url).to_string();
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
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
            *self.seen.lock().unwrap().in_flight.get_mut(&host).unwrap() -= 1;
            let (headers, body, _) = match self.files.get(&spec.url) {
                Some(body) => answer(200, Some("\"e\""), None, body),
                None => answer(404, None, None, b""),
            };
            Ok((headers, Box::new(io::Cursor::new(body))))
        }

        fn fork(&self) -> Option<Box<dyn Fetcher + Send>> {
            Some(Box::new(self.clone()))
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
            dir.join(crate::online::CONFIG_FILE),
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
        let mut fetcher = Slow {
            files: std::sync::Arc::new(files),
            seen: std::sync::Arc::clone(&seen),
        };
        let report = sync(&online, now(), &mut fetcher).unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        plan(&online, "2026-12-08T19:47:50Z").unwrap();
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

    #[test]
    fn data_that_does_not_fit_is_refused() {
        assert_eq!(space_refusal(10, 10), None);
        assert_eq!(
            space_refusal(11, 10).as_deref(),
            Some(
                "the data phase needs 11 bytes and the store has 10 free; nothing was downloaded \
                 past the metadata: free space or narrow the views"
            )
        );
        // The free space is read only when some bytes are needed, and an
        // error reading it stops the sync.
        let mut report = SyncReport::default();
        let unread = || -> Result<u64, String> { panic!("read with nothing needed") };
        assert_eq!(check_space(0, 3, unread, &mut report), Ok(()));
        assert_eq!(
            report.notes,
            ["data phase: 3 files whose size the metadata does not give"]
        );
        assert_eq!(check_space(5, 0, || Ok(5), &mut report), Ok(()));
        assert_eq!(
            check_space(5, 0, || Err("no statvfs".to_string()), &mut report),
            Err("no statvfs".to_string())
        );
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
            dir.join(crate::online::CONFIG_FILE),
            "[repository.crates-io]\nkind = \"cargo\"\n",
        )
        .unwrap();
        let online = Online::open(&dir).unwrap();
        let body = br#"{"dl":"https://static.crates.io/crates","api":"https://crates.io"}"#;
        let mut fetcher = Scripted {
            answers: vec![
                answer(404, None, None, b""),
                answer(200, Some("\"config\""), None, body),
            ],
            calls: Vec::new(),
        };
        let report = sync(&online, now(), &mut fetcher).unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert_eq!(fetcher.calls.len(), 2, "the dump and config.json");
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
        let mut fetcher = Scripted {
            answers: vec![
                first,
                answer(206, Some("\"v1\""), Some(1000), &whole[1000..]),
            ],
            calls: Vec::new(),
        };
        let report = sync(&online, now(), &mut fetcher).unwrap();
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        assert_eq!(
            partial_files(&online),
            2,
            "the bytes and the validator stay"
        );

        let report = sync(&online, now(), &mut fetcher).unwrap();
        assert_eq!(report.fetched, 1, "{:?}", report.failed);
        let resumed = &fetcher.calls[1];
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
        let mut fetcher = Scripted {
            answers: vec![
                first,
                // `If-Range` did not match: the whole new object.
                answer(200, Some("\"v2\""), None, &new),
                answer(200, Some("\"v2\""), None, &new),
            ],
            calls: Vec::new(),
        };
        sync(&online, now(), &mut fetcher).unwrap();
        let report = sync(&online, now(), &mut fetcher).unwrap();
        assert_eq!(report.fetched, 1, "{:?}", report.failed);
        let offsets: Vec<u64> = fetcher.calls.iter().map(|call| call.range_from).collect();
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
        let mut fetcher = Scripted {
            answers: vec![first, answer(200, None, None, &whole)],
            calls: Vec::new(),
        };
        sync(&online, now(), &mut fetcher).unwrap();
        let report = sync(&online, now(), &mut fetcher).unwrap();
        assert_eq!(report.fetched, 1, "{:?}", report.failed);
        assert_eq!(fetcher.calls[1].range_from, 0);
        assert_eq!(online.store.get(&Hash::of(&whole)).unwrap(), Some(whole));
        let _ = fs::remove_dir_all(&online.dir);
    }
}
