//! `agm sync` and `agm plan` for an `http` repository (DESIGN §11.3, "The
//! phase 1a commands"): its URLs, each fetched into the store with its
//! validators in the repository's fetch index, are its data phase; it has
//! no metadata.

use std::collections::BTreeSet;

use agm_core::build::SnapshotFile;
use agm_core::root::Kind;

use crate::config::HttpRepository;
use crate::dir::Online;
use crate::error::Error;
use crate::kind::{Local, Missing, UpstreamSync};
use crate::release::{Built, Planned};
use crate::sync::{Fetch, SyncReport, UrlJob};

/// The [`UpstreamSync`] of one `http` repository, its own upstream.
pub(crate) struct Adapter<'a> {
    repository: &'a HttpRepository,
    /// URLs fetched, and found unchanged.
    fetched: u64,
    unchanged: u64,
    /// One message per URL that failed.
    failed: Vec<String>,
}

impl<'a> Adapter<'a> {
    /// The adapter of `repository`.
    pub(crate) fn new(repository: &'a HttpRepository) -> Self {
        Self {
            repository,
            fetched: 0,
            unchanged: 0,
            failed: Vec::new(),
        }
    }

    /// Fetch the repository's URLs, as one batch, each URL once.
    async fn urls(&mut self, online: &Online, fetch: &Fetch<'_>) -> Result<(), Error> {
        let http = self.repository;
        let mut index = online.fetch_index(&http.id);
        let mut seen = BTreeSet::new();
        let jobs: Vec<UrlJob> = http
            .urls
            .iter()
            .filter(|url| seen.insert(url.as_str()))
            .map(|url| {
                Ok(UrlJob {
                    url: url.clone(),
                    previous: index.get(url)?,
                    expected: None,
                    expected_size: None,
                    signed: None,
                })
            })
            .collect::<Result<Vec<UrlJob>, Error>>()?;
        // What did arrive is indexed before a local failure is returned.
        let mut local = None;
        for (job, result) in jobs.iter().zip(fetch.urls(&jobs).await) {
            match result {
                Ok(Some(entry)) => {
                    index.insert(entry);
                    self.fetched += 1;
                }
                Ok(None) => self.unchanged += 1,
                Err(error) if error.is_local() => {
                    local.get_or_insert(error);
                }
                Err(error) => self.failed.push(format!("{}: {error}", job.url)),
            }
        }
        online.save_fetch_index(&mut index)?;
        local.map_or(Ok(()), Err)
    }
}

impl UpstreamSync for Adapter<'_> {
    fn metadata<'a>(
        &'a mut self,
        _: &'a Online,
        _: &'a Fetch<'a>,
        _: jiff::Timestamp,
    ) -> Local<'a, Result<(), Error>> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn missing(&self, _: &Online) -> Result<Missing, Error> {
        Ok(Missing::default())
    }

    fn data<'a>(
        &'a mut self,
        online: &'a Online,
        fetch: &'a Fetch<'a>,
        view: &'a str,
    ) -> Local<'a, Result<(), Error>> {
        Box::pin(async move {
            if view != self.repository.id {
                return Ok(());
            }
            self.urls(online, fetch).await
        })
    }

    fn finish(self: Box<Self>, report: &mut SyncReport) {
        report.fetched += self.fetched;
        report.unchanged += self.unchanged;
        report.failed.extend(self.failed);
    }

    fn plan(&self, online: &Online, _: &str) -> Result<Built, Error> {
        plan(online, self.repository)
    }
}

/// Plan an `http` repository from its fetch index.
fn plan(online: &Online, http: &HttpRepository) -> Result<Built, Error> {
    let index = online.fetch_index(&http.id);
    let mut files = Vec::new();
    let mut absent = 0;
    for url in &http.urls {
        match index.get(url)? {
            Some(entry) => files.push(SnapshotFile {
                path: agm_core::url::served_path(url)
                    .map_err(|error| Error::Config(format!("{}: {error}", http.id)))?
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
        upstream_point: index.digest()?.to_hex(),
        note: if absent > 0 {
            format!(" ({absent} URLs not fetched yet)")
        } else {
            String::new()
        },
        kind: Kind::Http,
        view: None,
        instead: None,
        recorded: None,
    }))
}
