//! The record of a sync and its replay (J2; DESIGN §11.3, "The study of
//! split hosts"; protocol §9.5).
//!
//! On a fetch host, [`crate::sync::sync_recording`] runs the sync as
//! usual and notes the outcome of each request it made through the fetch
//! path, by URL: the body it used (stored), a `304` and the entry it kept,
//! a failed status or a failed transfer. A GitHub API answer keeps its
//! status, its validators and the headers the sync reads. The crates.io
//! dump is not recorded: what cargo derived from it is (decision 69).
//!
//! On a sign host, [`crate::sync::sync_replay`] runs the same sync with no
//! network: each request is answered from the record and the bodies the
//! store holds, with the checks the fetch path makes, so the same state,
//! configuration and reference time give the same selections. A request
//! the record lacks fails as a transfer would, and so fails its view.
//!
//! Never recorded: a redirect's target, a signed URL (an LFS `href`), an
//! LFS batch answer, which holds them (`docs/refs/git.md`), and the dump's
//! bytes. Git is not replayed here (J4).
//!
//! Nothing here reads a clock, and the record is sorted by URL.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use agm_core::store::Hash;
use agm_src_http::{BoxBody, FetchError, FetchSpec, Headers, IndexEntry};

use crate::dir::Online;
use crate::error::{Error, FetchFailure};
use crate::kind::Local;
use crate::sync::{Fetching, UrlJob, UrlResult};

/// The response headers a sync reads besides the validators: GitHub's
/// pagination and rate limits. Only these are recorded.
pub(crate) const RECORDED_HEADERS: [&str; 4] = [
    "link",
    "retry-after",
    "x-ratelimit-remaining",
    "x-ratelimit-reset",
];

/// What one sync asked and got, by URL.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Record {
    requests: BTreeMap<String, Outcome>,
}

/// The outcome of one request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A body the sync used, stored under its hash.
    Body {
        sha256: Hash,
        size: u64,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    /// A `304`: the sync kept the body its fetch index names.
    Unchanged { sha256: Hash, size: u64 },
    /// A response with a failed status, such as a `404`.
    Status { status: u16 },
    /// A transfer or a body that failed, with its message.
    Failed { message: String },
    /// A GitHub API answer, read whole by the sync: its status, validators
    /// and [`RECORDED_HEADERS`], and its body when it had one.
    Response {
        status: u16,
        etag: Option<String>,
        last_modified: Option<String>,
        headers: BTreeMap<String, String>,
        body: Option<(Hash, u64)>,
    },
    /// What cargo derived from the crates.io dump (decision 69).
    CratesDump(CratesDump),
}

/// The name list and the popularity list cargo read from the dump, each a
/// blob of the store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CratesDump {
    /// The name list's blob and size.
    pub names: (Hash, u64),
    /// How many names it holds.
    pub crates: u64,
    /// The popularity list's blob and size, and the versions it leaves out.
    pub popularity: Option<((Hash, u64), u64)>,
}

impl Record {
    /// Each request, by URL.
    #[must_use]
    pub fn requests(&self) -> &BTreeMap<String, Outcome> {
        &self.requests
    }

    /// A record of `requests`, as a candidate gives them back.
    #[must_use]
    pub fn from_requests(requests: BTreeMap<String, Outcome>) -> Self {
        Self { requests }
    }

    /// This record without `url`, for tests of a record that lacks one.
    #[cfg(test)]
    pub(crate) fn without(&self, url: &str) -> Self {
        let mut requests = self.requests.clone();
        requests.remove(url);
        Self { requests }
    }

    /// Every blob the replay reads: bodies and derived lists, sorted.
    #[must_use]
    pub fn blobs(&self) -> Vec<Hash> {
        let mut blobs: Vec<Hash> = self
            .requests
            .values()
            .flat_map(|outcome| match outcome {
                Outcome::Body { sha256, .. } | Outcome::Unchanged { sha256, .. } => vec![*sha256],
                Outcome::Response { body, .. } => body.iter().map(|(hash, _)| *hash).collect(),
                Outcome::CratesDump(dump) => std::iter::once(dump.names.0)
                    .chain(dump.popularity.iter().map(|((hash, _), _)| *hash))
                    .collect(),
                Outcome::Status { .. } | Outcome::Failed { .. } => Vec::new(),
            })
            .collect();
        blobs.sort();
        blobs.dedup();
        blobs
    }
}

/// The outcome of a job, as the fetch path gave it; `None` for what is
/// not recorded (a local failure, a `304` with no entry).
fn outcome_of(job: &UrlJob, result: &UrlResult) -> Option<Outcome> {
    match result {
        Ok(Some(entry)) => Some(Outcome::Body {
            sha256: entry.sha256,
            size: entry.size,
            etag: entry.etag.clone(),
            last_modified: entry.last_modified.clone(),
        }),
        Ok(None) => job.previous.as_ref().map(|entry| Outcome::Unchanged {
            sha256: entry.sha256,
            size: entry.size,
        }),
        Err(Error::Fetch(failure)) => Some(match failure.status {
            Some(status) => Outcome::Status { status },
            None => Outcome::Failed {
                message: failure.message.clone(),
            },
        }),
        Err(_) => None,
    }
}

/// A fetch path that notes each request's outcome (the fetch host).
pub(crate) struct Recording<'a> {
    pub(crate) inner: &'a (dyn Fetching + 'a),
    pub(crate) online: &'a Online,
    pub(crate) record: Mutex<Record>,
}

impl Recording<'_> {
    fn note(&self, url: &str, outcome: Outcome) {
        self.record
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .requests
            .insert(url.to_string(), outcome);
    }

    /// The record, once the sync is over.
    pub(crate) fn into_record(self) -> Record {
        self.record
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Fetching for Recording<'_> {
    fn urls<'s>(&'s self, jobs: &'s [UrlJob], max_size: Option<u64>) -> Local<'s, Vec<UrlResult>> {
        Box::pin(async move {
            let results = self.inner.urls(jobs, max_size).await;
            for (job, result) in jobs.iter().zip(&results) {
                // A signed URL is never written down.
                if job.signed.is_none()
                    && let Some(outcome) = outcome_of(job, result)
                {
                    self.note(&job.url, outcome);
                }
            }
            results
        })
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
            let result = self
                .inner
                .url_bounded(previous, url, expected, expected_size, max_size)
                .await;
            let job = UrlJob {
                previous: previous.cloned(),
                ..UrlJob::plain(url, None)
            };
            if let Some(outcome) = outcome_of(&job, &result) {
                self.note(url, outcome);
            }
            result
        })
    }

    fn get<'s>(
        &'s self,
        spec: &'s FetchSpec,
    ) -> Local<'s, Result<(Headers, BoxBody<'s>), FetchError>> {
        // The dump and LFS: not recorded (the module's notes).
        self.inner.get(spec)
    }

    fn get_recorded<'s>(
        &'s self,
        spec: &'s FetchSpec,
        max_size: usize,
    ) -> Local<'s, Result<(Headers, Vec<u8>), FetchError>> {
        Box::pin(async move {
            let result = self.inner.get_recorded(spec, max_size).await;
            match &result {
                Ok((headers, bytes)) => {
                    let body = if bytes.is_empty() {
                        None
                    } else {
                        let hash = Hash::of(bytes);
                        // A store that cannot keep it leaves it unrecorded,
                        // so the replay fails rather than differs.
                        self.online
                            .store
                            .insert(&hash, bytes)
                            .ok()
                            .map(|_| (hash, bytes.len() as u64))
                    };
                    if body.is_some() || bytes.is_empty() {
                        let outcome = Outcome::Response {
                            status: headers.status,
                            etag: headers.etag.clone(),
                            last_modified: headers.last_modified.clone(),
                            headers: RECORDED_HEADERS
                                .iter()
                                .filter_map(|name| {
                                    headers
                                        .extra
                                        .get(*name)
                                        .map(|value| ((*name).to_string(), value.clone()))
                                })
                                .collect(),
                            body,
                        };
                        self.note(&spec.url, outcome);
                    }
                }
                Err(error) => self.note(
                    &spec.url,
                    Outcome::Failed {
                        message: error.to_string(),
                    },
                ),
            }
            result
        })
    }

    fn crates_dump(&self) -> Option<CratesDump> {
        None
    }

    fn note_crates_dump(&self, url: &str, dump: &CratesDump) {
        self.note(url, Outcome::CratesDump(dump.clone()));
    }
}

/// A fetch path answered from a record (the sign host).
pub(crate) struct Replay<'a> {
    pub(crate) online: &'a Online,
    pub(crate) record: &'a Record,
}

impl Replay<'_> {
    /// `message` as a failure of `url`, with `status`.
    fn failure(url: &str, status: Option<u16>, message: impl Into<String>) -> Error {
        Error::Fetch(FetchFailure {
            url: url.to_string(),
            status,
            message: message.into(),
        })
    }

    /// Whether the store holds `sha256` at `size`.
    fn held(&self, sha256: &Hash, size: u64) -> Result<bool, Error> {
        Ok(self.online.store.size(sha256)? == Some(size))
    }

    /// One job, as the fetch path would have answered it.
    fn job(&self, job: &UrlJob, max_size: Option<u64>) -> UrlResult {
        let url = job.url.as_str();
        if job.signed.is_some() {
            return Err(Self::failure(url, None, "a signed URL is not replayed"));
        }
        match self.record.requests.get(url) {
            None => Err(Self::failure(url, None, "not in the record")),
            Some(Outcome::Body {
                sha256,
                size,
                etag,
                last_modified,
            }) => {
                if !self.held(sha256, *size)? {
                    return Err(Self::failure(url, None, "the recorded body is not held"));
                }
                if job.expected.is_some_and(|expected| expected != *sha256) {
                    return Err(Self::failure(
                        url,
                        None,
                        FetchError::HashMismatch.to_string(),
                    ));
                }
                if job.expected_size.is_some_and(|expected| expected != *size) {
                    return Err(Self::failure(
                        url,
                        None,
                        format!(
                            "the body size {size} did not match the published size {}",
                            job.expected_size.unwrap_or(0)
                        ),
                    ));
                }
                if let Some(limit) = max_size
                    && *size > limit
                {
                    return Err(Self::failure(
                        url,
                        None,
                        format!("the body exceeds the {limit} byte limit"),
                    ));
                }
                Ok(Some(IndexEntry {
                    url: url.to_string(),
                    etag: etag.clone(),
                    last_modified: last_modified.clone(),
                    sha256: *sha256,
                    size: *size,
                }))
            }
            Some(Outcome::Unchanged { sha256, size }) => match &job.previous {
                Some(previous)
                    if previous.sha256 == *sha256
                        && previous.size == *size
                        && self.held(sha256, *size)? =>
                {
                    Ok(None)
                }
                _ => Err(Self::failure(
                    url,
                    None,
                    "state diverged: a 304 recorded for another body",
                )),
            },
            Some(Outcome::Status { status }) => Err(Self::failure(
                url,
                Some(*status),
                FetchError::Status { status: *status }.to_string(),
            )),
            Some(Outcome::Failed { message }) => Err(Self::failure(url, None, message.clone())),
            Some(Outcome::Response { .. } | Outcome::CratesDump(_)) => Err(Self::failure(
                url,
                None,
                "recorded as another kind of request",
            )),
        }
    }
}

impl Fetching for Replay<'_> {
    fn urls<'s>(&'s self, jobs: &'s [UrlJob], max_size: Option<u64>) -> Local<'s, Vec<UrlResult>> {
        Box::pin(std::future::ready(
            jobs.iter().map(|job| self.job(job, max_size)).collect(),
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
        let job = UrlJob {
            url: url.to_string(),
            previous: previous.cloned(),
            expected,
            expected_size,
            signed: None,
        };
        Box::pin(std::future::ready(self.job(&job, Some(max_size))))
    }

    fn get<'s>(
        &'s self,
        _spec: &'s FetchSpec,
    ) -> Local<'s, Result<(Headers, BoxBody<'s>), FetchError>> {
        Box::pin(std::future::ready(Err(FetchError::Io(
            std::io::ErrorKind::Unsupported,
        ))))
    }

    fn get_recorded<'s>(
        &'s self,
        spec: &'s FetchSpec,
        max_size: usize,
    ) -> Local<'s, Result<(Headers, Vec<u8>), FetchError>> {
        let answer = match self.record.requests.get(&spec.url) {
            Some(Outcome::Response {
                status,
                etag,
                last_modified,
                headers,
                body,
            }) => {
                let bytes = match body {
                    Some((hash, size)) => match self.online.store.get(hash) {
                        Ok(Some(bytes)) if bytes.len() as u64 == *size => Ok(bytes),
                        _ => Err(FetchError::Io(std::io::ErrorKind::NotFound)),
                    },
                    None => Ok(Vec::new()),
                };
                bytes.and_then(|bytes| {
                    if bytes.len() > max_size {
                        return Err(FetchError::Io(std::io::ErrorKind::InvalidData));
                    }
                    let headers = Headers {
                        etag: etag.clone(),
                        last_modified: last_modified.clone(),
                        content_length: Some(bytes.len() as u64),
                        range_start: None,
                        status: *status,
                        extra: headers.clone(),
                    };
                    Ok((headers, bytes))
                })
            }
            _ => Err(FetchError::Io(std::io::ErrorKind::NotFound)),
        };
        Box::pin(std::future::ready(answer))
    }

    fn crates_dump(&self) -> Option<CratesDump> {
        match self.record.requests.get(crate::db_dump::DUMP_URL) {
            Some(Outcome::CratesDump(dump)) => Some(dump.clone()),
            _ => None,
        }
    }

    fn note_crates_dump(&self, _url: &str, _dump: &CratesDump) {}
}

/// A fetcher for the replay's runtime, which asks nothing.
pub(crate) struct NoNetwork;

impl agm_src_http::Fetcher for NoNetwork {
    fn get(
        &self,
        _spec: &FetchSpec,
    ) -> impl Future<Output = Result<(Headers, BoxBody<'_>), FetchError>> {
        std::future::ready(Err(FetchError::Io(std::io::ErrorKind::Unsupported)))
    }
}
