//! `agm sync` and `agm plan` for `github-release` repositories (F2).
//!
//! Release JSON comes only from `api.github.com`; assets come only from
//! their `github.com` `browser_download_url`. The optional token is borrowed
//! from this sync's [`Fetch`] and is never written to the selection, fetch
//! index, budget, report or snapshot. All times come from the sync's reference
//! time, and all iteration is sorted.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;

use agm_core::build::SnapshotFile;
use agm_core::cjson;
use agm_core::root::Kind;
use agm_core::store::Hash;
use agm_src_ghrel::{Asset, Release, Repo, parse_release, parse_release_list, plan_snapshot};
use agm_src_http::{FetchError, FetchIndex, FetchSpec, GithubRequest, Headers, IndexEntry};
use serde::{Deserialize, Serialize};

use crate::config::{GithubAssets, GithubReleaseRepository, TagSelector};
use crate::dir::Online;
use crate::error::{Error, FetchFailure};
use crate::kind::{Local, Missing, UpstreamSync};
use crate::release::{Built, Planned};
use crate::sync::{Fetch, SyncReport, UrlJob};

/// The online selection/cache document format. It never crosses the gap.
const FORMAT: &str = "github-release-selection/1";
/// One API response body is bounded before it is parsed.
const MAX_API_BODY: usize = 16 * 1024 * 1024;
/// A selection and its metadata cache are bounded when read back.
const MAX_SELECTION: usize = 64 * 1024 * 1024;
/// Decision 44's shared fetch-host unauthenticated core API budget.
pub(crate) const UNAUTHENTICATED_CALLS_PER_HOUR: u32 = 20;
/// The REST version observed as GitHub's default during the F1 study.
pub(crate) const API_VERSION: &str = "2022-11-28";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Selection {
    agm: String,
    repository: String,
    selected: Vec<SelectedRepo>,
    cache: Vec<ApiCache>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SelectedRepo {
    repo: Repo,
    releases: Vec<Release>,
}

/// One GitHub API answer kept with its validators, so a `304` reuses it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ApiCache {
    url: String,
    etag: Option<String>,
    link: Option<String>,
    releases: Vec<Release>,
}

/// The shared, persistent decision-44 budget and the last GitHub limit
/// headers. No credential is a field of this document.
#[derive(Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Budget {
    window_start: Option<String>,
    calls: u32,
    /// The auth class that `remaining` and `reset` belong to. A transition
    /// clears those remote headers; the unauthenticated `calls` window stays.
    authenticated: Option<bool>,
    remaining: Option<u32>,
    reset: Option<String>,
}

fn budget_path(online: &Online) -> std::path::PathBuf {
    online.dir.join("github-api-budget.json")
}

/// Read an online state file without allocating beyond `limit + 1` bytes.
/// Missing state is the empty default; oversize and I/O failures stay typed.
fn read_state_bytes(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, Error> {
    match agm_core::fsio::read_bounded(path, limit) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(agm_core::fsio::BoundedError::Missing) => Ok(None),
        Err(agm_core::fsio::BoundedError::TooLarge { limit }) => Err(Error::state(
            path.display().to_string(),
            format!("larger than {limit} bytes"),
        )),
        Err(agm_core::fsio::BoundedError::Io(error)) => {
            Err(Error::io(format!("reading {}", path.display()), error))
        }
    }
}

fn read_budget(online: &Online) -> Result<Budget, Error> {
    let path = budget_path(online);
    let Some(bytes) = read_state_bytes(&path, 4096)? else {
        return Ok(Budget::default());
    };
    let budget: Budget = cjson::from_reader(bytes.as_slice())
        .map_err(|error| Error::state(path.display().to_string(), error))?;
    for value in [&budget.window_start, &budget.reset].into_iter().flatten() {
        timestamp(value)?;
    }
    Ok(budget)
}

fn write_budget(online: &Online, budget: &Budget) -> Result<(), Error> {
    let path = budget_path(online);
    let text = cjson::to_string(budget)
        .map_err(|error| Error::state(path.display().to_string(), error))?;
    agm_core::fsio::write_atomic(&path, text.as_bytes())
        .map_err(|error| Error::io(format!("writing {}", path.display()), error))
}

fn timestamp(text: &str) -> Result<jiff::Timestamp, Error> {
    text.parse()
        .map_err(|error| Error::state("github-api-budget.json", format!("bad timestamp: {error}")))
}

/// Select the auth class that owns the remote limit headers. Returns whether
/// this is a transition, whose old headers must never authorize or block the
/// new class. A budget with no class yet, a new one, is cleared too.
fn transition_auth_class(budget: &mut Budget, authenticated: bool) -> bool {
    if budget.authenticated == Some(authenticated) {
        return false;
    }
    budget.authenticated = Some(authenticated);
    budget.remaining = None;
    budget.reset = None;
    true
}

/// Check and record decision 44 before an unauthenticated call. Authenticated
/// calls instead stop when GitHub's last response says its limit is exhausted.
fn before_api(online: &Online, now: jiff::Timestamp, authenticated: bool) -> Result<(), Error> {
    let mut budget = read_budget(online)?;
    // Persist a class transition even when the new class is then blocked:
    // its first preflight must not leave the other class's headers behind.
    if transition_auth_class(&mut budget, authenticated) {
        write_budget(online, &budget)?;
    }
    let hour = jiff::SignedDuration::from_hours(1);
    if budget
        .window_start
        .as_deref()
        .is_some_and(|start| timestamp(start).is_ok_and(|start| now.duration_since(start) >= hour))
    {
        budget.window_start = None;
        budget.calls = 0;
    }
    if budget
        .reset
        .as_deref()
        .is_some_and(|reset| timestamp(reset).is_ok_and(|reset| now >= reset))
    {
        budget.remaining = None;
        budget.reset = None;
    }
    if budget.remaining == Some(0) {
        return Err(Error::upstream(
            "api.github.com",
            format!(
                "GitHub {} API limit exhausted; reset {}; no request was sent",
                if authenticated {
                    "authenticated"
                } else {
                    "unauthenticated"
                },
                budget.reset.as_deref().unwrap_or("unknown")
            ),
        ));
    }
    if authenticated {
        return Ok(());
    }
    if budget.calls >= UNAUTHENTICATED_CALLS_PER_HOUR {
        let reset = budget.window_start.as_deref().map_or_else(
            || "unknown".to_string(),
            |start| {
                timestamp(start).map_or_else(
                    |_| "unknown".to_string(),
                    |start| (start + hour).to_string(),
                )
            },
        );
        return Err(Error::upstream(
            "api.github.com",
            format!(
                "agm's shared unauthenticated GitHub budget of {UNAUTHENTICATED_CALLS_PER_HOUR} calls/hour is exhausted until {reset}; no request was sent"
            ),
        ));
    }
    if budget.window_start.is_none() {
        budget.window_start = Some(now.to_string());
    }
    budget.calls += 1;
    // Persist before the network: even a transport failure consumes our
    // conservative local allowance, and the 21st call is stopped before I/O.
    write_budget(online, &budget)
}

fn header<'a>(headers: &'a Headers, name: &str) -> Option<&'a str> {
    headers.extra.get(name).map(String::as_str)
}

/// Record GitHub's response limits, converting its Unix/relative seconds at
/// this HTTP edge to jiff timestamps. No response body or credential is saved.
fn after_api(
    online: &Online,
    now: jiff::Timestamp,
    headers: &Headers,
    authenticated: bool,
) -> Result<(), Error> {
    let mut budget = read_budget(online)?;
    transition_auth_class(&mut budget, authenticated);
    if let Some(remaining) = header(headers, "x-ratelimit-remaining") {
        budget.remaining = Some(remaining.parse().map_err(|_| {
            Error::upstream("api.github.com", "invalid x-ratelimit-remaining header")
        })?);
    }
    let reset = if let Some(reset) = header(headers, "x-ratelimit-reset") {
        let seconds = reset
            .parse::<i64>()
            .map_err(|_| Error::upstream("api.github.com", "invalid x-ratelimit-reset header"))?;
        Some(
            jiff::Timestamp::from_second(seconds)
                .map_err(|error| Error::upstream("api.github.com", error.to_string()))?
                .to_string(),
        )
    } else {
        header(headers, "retry-after").and_then(|retry| {
            if let Ok(seconds) = retry.parse::<i64>() {
                Some((now + jiff::SignedDuration::from_secs(seconds)).to_string())
            } else {
                // HTTP also permits an IMF-fixdate/RFC 2822 date. Convert it
                // at this edge rather than comparing raw seconds or reading a clock.
                jiff::fmt::rfc2822::parse(retry)
                    .ok()
                    .map(|date| date.timestamp().to_string())
            }
        })
    };
    if reset.is_some() {
        budget.reset = reset;
    }
    write_budget(online, &budget)
}

fn rate_error(url: &str, headers: &Headers) -> Error {
    let reset = header(headers, "x-ratelimit-reset")
        .map(|value| format!("x-ratelimit-reset={value}"))
        .or_else(|| header(headers, "retry-after").map(|value| format!("Retry-After={value}")))
        .unwrap_or_else(|| "reset/Retry-After not supplied".to_string());
    Error::upstream(
        url,
        format!(
            "GitHub API HTTP {}; {reset}; no retry will be attempted",
            headers.status
        ),
    )
}

struct Api<'a> {
    online: &'a Online,
    fetch: &'a Fetch<'a>,
    now: jiff::Timestamp,
    /// Total response bytes read by this view, across every page and repo.
    received: Cell<usize>,
}

impl Api<'_> {
    /// One API call, with no retry loop. A 304 reuses the cached typed
    /// releases for this exact URL; a 200 replaces that cache entry.
    async fn get(
        &self,
        cache: &mut Vec<ApiCache>,
        url: &str,
        list: bool,
    ) -> Result<(Vec<Release>, Option<String>), Error> {
        let at = cache.iter().position(|entry| entry.url == url);
        let previous = at.map(|at| &cache[at]);
        let token = self.fetch.github_token().map(ToString::to_string);
        let authenticated = token.is_some();
        before_api(self.online, self.now, authenticated)?;
        let spec = FetchSpec {
            url: url.to_string(),
            etag: previous.and_then(|entry| entry.etag.clone()),
            github: Some(GithubRequest {
                token,
                api_version: API_VERSION.to_string(),
            }),
            ..FetchSpec::default()
        };
        // Read whole and recorded (J2): a replay gives back the same answer.
        let (headers, bytes) =
            self.fetch
                .get_recorded(&spec, MAX_API_BODY)
                .await
                .map_err(|error| {
                    let message = match error {
                        FetchError::Io(std::io::ErrorKind::InvalidData) => {
                            format!("API response exceeds {MAX_API_BODY} bytes")
                        }
                        error => error.to_string(),
                    };
                    Error::Fetch(FetchFailure {
                        url: url.to_string(),
                        status: None,
                        message,
                    })
                })?;
        // A metadata redirect is refused before its headers can be recorded
        // or its body parsed. In particular, a non-API target cannot turn a
        // second core call into one allowance or misclassify its auth state.
        if (300..400).contains(&headers.status) && headers.status != 304 {
            return Err(Error::upstream(
                url,
                format!(
                    "GitHub API redirect HTTP {} refused; no redirect target was requested",
                    headers.status
                ),
            ));
        }
        after_api(self.online, self.now, &headers, authenticated)?;
        if matches!(headers.status, 403 | 429) {
            return Err(rate_error(url, &headers));
        }
        if headers.status == 304 {
            return previous
                .map(|entry| (entry.releases.clone(), entry.link.clone()))
                .ok_or_else(|| Error::upstream(url, "304 without cached release metadata"));
        }
        if headers.status != 200 {
            return Err(Error::upstream(
                url,
                format!(
                    "GitHub API HTTP {}; previous selection stays",
                    headers.status
                ),
            ));
        }
        let received = self.received.get() + bytes.len();
        if received > MAX_SELECTION {
            return Err(Error::upstream(
                url,
                format!("API metadata for this view exceeds {MAX_SELECTION} bytes"),
            ));
        }
        self.received.set(received);
        let text = std::str::from_utf8(&bytes)
            .map_err(|error| Error::upstream(url, format!("API JSON is not UTF-8: {error}")))?;
        let releases = if list {
            parse_release_list(text)
        } else {
            parse_release(text).map(|release| vec![release])
        }
        .map_err(|error| Error::upstream(url, format!("invalid release JSON: {error}")))?;
        let link = header(&headers, "link").map(ToString::to_string);
        let entry = ApiCache {
            url: url.to_string(),
            etag: headers.etag.clone(),
            link: link.clone(),
            releases: releases.clone(),
        };
        if let Some(at) = at {
            cache[at] = entry;
        } else {
            cache.push(entry);
            cache.sort_by(|left, right| left.url.cmp(&right.url));
        }
        Ok((releases, link))
    }
}

/// The adapter of one independent `github-release` view.
pub(crate) struct Adapter<'a> {
    repository: &'a GithubReleaseRepository,
    pending: Option<Selection>,
    fetched: u64,
    unchanged: u64,
    failed: Vec<String>,
    notes: Vec<String>,
}

impl<'a> Adapter<'a> {
    pub(crate) fn new(repository: &'a GithubReleaseRepository) -> Self {
        Self {
            repository,
            pending: None,
            fetched: 0,
            unchanged: 0,
            failed: Vec::new(),
            notes: Vec::new(),
        }
    }

    async fn resolve(
        &self,
        online: &Online,
        fetch: &Fetch<'_>,
        now: jiff::Timestamp,
    ) -> Result<Selection, Error> {
        let previous = read_selection(online, &self.repository.id)?;
        let mut cache = previous
            .as_ref()
            .map_or_else(Vec::new, |selection| selection.cache.clone());
        let api = Api {
            online,
            fetch,
            now,
            received: Cell::new(0),
        };
        let mut selected = Vec::new();
        for (name, assets) in &self.repository.assets {
            let releases = Box::pin(resolve_repo(
                &api,
                &mut cache,
                &self.repository.id,
                name,
                assets,
            ))
            .await?;
            selected.push(SelectedRepo {
                repo: assets.repo.clone(),
                releases,
            });
        }
        Ok(Selection {
            agm: FORMAT.to_string(),
            repository: self.repository.id.clone(),
            selected,
            cache,
        })
    }

    fn missing_selection(&self, online: &Online) -> Result<Missing, Error> {
        let mut missing = Missing::default();
        let Some(selection) = &self.pending else {
            return Ok(missing);
        };
        let mut seen = BTreeSet::new();
        for asset in selected_assets(selection) {
            if !seen.insert(asset.url.as_str()) {
                continue;
            }
            let known = match &asset.sha256 {
                Some(hex) => {
                    let hash = Hash::from_hex(hex).map_err(|error| {
                        Error::state("github-release selection", error.to_string())
                    })?;
                    online.store.contains(&hash)?
                }
                None => false,
            };
            if !known {
                if let Some(size) = asset.size {
                    missing.bytes = missing.bytes.saturating_add(size);
                } else {
                    missing.unknown += 1;
                }
            }
        }
        Ok(missing)
    }

    async fn download(
        &mut self,
        online: &Online,
        fetch: &Fetch<'_>,
        view: &str,
    ) -> Result<(), Error> {
        let Some(selection) = self.pending.take() else {
            return Ok(());
        };
        let selection_path = online.selection_path(view);
        let previous = read_state_bytes(&selection_path, MAX_SELECTION as u64)?;
        // The fetch index stays staged in memory until every asset and the
        // selection write succeed. A failed view therefore cannot leave its
        // old selection pointing at new index entries.
        let mut index = match self
            .download_selection(online, fetch, view, &selection)
            .await
        {
            Ok(index) => index,
            Err(error) if error.is_local() => return Err(error),
            Err(error) => {
                self.failed.push(error.to_string());
                return Ok(());
            }
        };
        write_selection(online, &selection)?;
        if let Err(error) = online.save_fetch_index(&mut index) {
            // The index save is one transaction. Restore the old selection if
            // that transaction fails, so the two states never knowingly mix.
            let rollback = match previous {
                Some(bytes) => agm_core::fsio::write_atomic(&selection_path, &bytes)
                    .map_err(|error| Error::io("restoring the previous selection", error)),
                None => match fs::remove_file(&selection_path) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(Error::io("removing the new selection", error)),
                },
            };
            return Err(match rollback {
                Ok(()) => error,
                Err(rollback) => Error::state(
                    selection_path.display().to_string(),
                    format!(
                        "{error}; additionally could not restore the previous selection: {rollback}"
                    ),
                ),
            });
        }
        let count = selected_assets(&selection).count();
        self.notes
            .push(format!("{view}: {count} release assets selected"));
        Ok(())
    }

    async fn download_selection(
        &mut self,
        online: &Online,
        fetch: &Fetch<'_>,
        view: &str,
        selection: &Selection,
    ) -> Result<FetchIndex, Error> {
        let mut index = online.fetch_index(view);
        let mut jobs = Vec::new();
        let mut seen = BTreeSet::new();
        for asset in selected_assets(selection) {
            if !seen.insert(asset.url.as_str()) {
                continue;
            }
            let previous = index.get(&asset.url)?;
            let known = match &asset.sha256 {
                Some(hex) => {
                    let hash = Hash::from_hex(hex)
                        .map_err(|error| Error::selection(view, error.to_string()))?;
                    online.store.contains(&hash)?.then_some(hash)
                }
                None => None,
            };
            if let Some(hash) = known {
                let size = online.store.size(&hash)?.ok_or_else(|| {
                    Error::selection(view, format!("stored asset {} has no size", asset.url))
                })?;
                if let Some(published) = asset.size
                    && published != size
                {
                    return Err(Error::selection(
                        view,
                        format!(
                            "{}: stored size {size} did not match the published size {published}; previous selection stays",
                            asset.url
                        ),
                    ));
                }
                index.insert(IndexEntry {
                    url: asset.url.clone(),
                    etag: None,
                    last_modified: None,
                    sha256: hash,
                    size,
                });
                continue;
            }
            let expected = asset
                .sha256
                .as_deref()
                .map(Hash::from_hex)
                .transpose()
                .map_err(|error| Error::selection(view, error.to_string()))?;
            jobs.push(UrlJob {
                url: asset.url.clone(),
                previous,
                expected,
                expected_size: asset.size,
                signed: None,
            });
        }
        let results = fetch.urls(&jobs).await;
        let mut outcome = Ok(());
        for (job, result) in jobs.iter().zip(results) {
            match result {
                Ok(Some(entry)) => {
                    index.insert(entry);
                    self.fetched += 1;
                }
                Ok(None) => self.unchanged += 1,
                Err(error) if error.is_local() => return Err(error),
                Err(error) => {
                    let message = if error.status() == Some(404) {
                        format!(
                            "{}: 404 Not Found: upstream moved since the release listed this asset; previous selection stays",
                            job.url
                        )
                    } else {
                        format!("{}: {error}; previous selection stays", job.url)
                    };
                    outcome = Err(Error::selection(view, message));
                    break;
                }
            }
        }
        outcome?;
        Ok(index)
    }
}

impl UpstreamSync for Adapter<'_> {
    fn metadata<'a>(
        &'a mut self,
        online: &'a Online,
        fetch: &'a Fetch<'a>,
        now: jiff::Timestamp,
    ) -> Local<'a, Result<(), Error>> {
        Box::pin(async move {
            match Box::pin(self.resolve(online, fetch, now)).await {
                Ok(selection) => {
                    self.pending = Some(selection);
                    Ok(())
                }
                Err(error) if error.is_local() => Err(error),
                Err(error) => Err(Error::selection(
                    &self.repository.id,
                    format!("{error}; previous selection stays"),
                )),
            }
        })
    }

    fn missing(&self, online: &Online) -> Result<Missing, Error> {
        self.missing_selection(online)
    }

    fn data<'a>(
        &'a mut self,
        online: &'a Online,
        fetch: &'a Fetch<'a>,
        view: &'a str,
    ) -> Local<'a, Result<(), Error>> {
        Box::pin(self.download(online, fetch, view))
    }

    fn finish(self: Box<Self>, report: &mut SyncReport) {
        report.fetched += self.fetched;
        report.unchanged += self.unchanged;
        report.failed.extend(self.failed);
        report.notes.extend(self.notes);
    }

    fn plan(&self, online: &Online, view: &str) -> Result<Built, Error> {
        plan(online, self.repository, view)
    }
}

/// The releases `assets` selects, their assets cut to its globs, resolved
/// as a `github-release` view resolves them (decisions 44–47): the same
/// calls, budget and token, `cache` the answers kept from the last sync
/// and updated. The `uv` repository's uv releases (H8).
///
/// # Errors
/// As a `github-release` view: a view error when the API refuses or a
/// selector matches nothing, a local error otherwise.
pub(crate) async fn resolve_releases(
    online: &Online,
    fetch: &Fetch<'_>,
    now: jiff::Timestamp,
    view: &str,
    assets: &GithubAssets,
    cache: &mut Vec<ApiCache>,
) -> Result<Vec<Release>, Error> {
    let api = Api {
        online,
        fetch,
        now,
        received: Cell::new(0),
    };
    let name = format!("{}/{}", assets.repo.owner, assets.repo.name);
    Box::pin(resolve_repo(&api, cache, view, &name, assets)).await
}

fn selected_assets(selection: &Selection) -> impl Iterator<Item = &Asset> {
    selection
        .selected
        .iter()
        .flat_map(|selected| &selected.releases)
        .flat_map(|release| &release.assets)
}

#[allow(
    clippy::too_many_lines,
    reason = "all selector phases share one ordered, paginated metadata read"
)]
async fn resolve_repo(
    api: &Api<'_>,
    cache: &mut Vec<ApiCache>,
    view: &str,
    name: &str,
    assets: &GithubAssets,
) -> Result<Vec<Release>, Error> {
    let repo = &assets.repo;
    let base = format!(
        "https://api.github.com/repos/{}/{}/releases",
        repo.owner, repo.name
    );
    let mut by_tag = BTreeMap::new();
    for selector in &assets.tags {
        match selector {
            TagSelector::Latest => {
                let url = format!("{base}/latest");
                let release = Box::pin(api.get(cache, &url, false))
                    .await?
                    .0
                    .into_iter()
                    .next()
                    .ok_or_else(|| Error::selection(view, "latest returned no release"))?;
                if release.draft || release.prerelease {
                    return Err(Error::selection(
                        view,
                        "latest returned a draft or prerelease (decision 45)",
                    ));
                }
                by_tag.insert(release.tag.clone(), release);
            }
            TagSelector::Exact(tag) => {
                let url = format!("{base}/tags/{tag}");
                let release = Box::pin(api.get(cache, &url, false))
                    .await?
                    .0
                    .into_iter()
                    .next()
                    .ok_or_else(|| {
                        Error::selection(view, format!("tag {tag:?} returned no release"))
                    })?;
                // Explicit tags intentionally do not filter draft/prerelease:
                // visibility is exactly GitHub's response (decision 45).
                by_tag.insert(release.tag.clone(), release);
            }
            TagSelector::LatestN(_) | TagSelector::Glob(_) => {}
        }
    }
    let list_selectors: Vec<&TagSelector> = assets
        .tags
        .iter()
        .filter(|selector| matches!(selector, TagSelector::LatestN(_) | TagSelector::Glob(_)))
        .collect();
    if !list_selectors.is_empty() {
        let needed = list_selectors
            .iter()
            .filter_map(|selector| match selector {
                TagSelector::LatestN(n) => Some(*n),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        let has_glob = list_selectors
            .iter()
            .any(|selector| matches!(selector, TagSelector::Glob(_)));
        let mut eligible = Vec::new();
        let mut url = Some(format!("{base}?per_page=100&page=1"));
        let mut pages = 0usize;
        while let Some(next) = url {
            pages += 1;
            if pages > 1024 {
                return Err(Error::selection(
                    view,
                    "release pagination exceeds 1024 pages",
                ));
            }
            let (releases, link) = Box::pin(api.get(cache, &next, true)).await?;
            eligible.extend(
                releases
                    .into_iter()
                    .filter(|release| !release.draft && !release.prerelease),
            );
            if !has_glob && eligible.len() >= usize::try_from(needed).unwrap_or(usize::MAX) {
                url = None;
            } else {
                url = next_link_headers(link.as_deref(), repo)?;
            }
        }
        for selector in list_selectors {
            match selector {
                TagSelector::LatestN(n) => {
                    let chosen: Vec<Release> = eligible
                        .iter()
                        .take(usize::try_from(*n).unwrap_or(usize::MAX))
                        .cloned()
                        .collect();
                    if chosen.is_empty() {
                        return Err(Error::selection(
                            view,
                            format!("{name}: latest-n matched no non-draft, non-prerelease tag"),
                        ));
                    }
                    for release in chosen {
                        by_tag.entry(release.tag.clone()).or_insert(release);
                    }
                }
                TagSelector::Glob(pattern) => {
                    let mut matched = false;
                    for release in eligible
                        .iter()
                        .filter(|release| crate::glob::matches(pattern, &release.tag))
                    {
                        matched = true;
                        by_tag
                            .entry(release.tag.clone())
                            .or_insert_with(|| release.clone());
                    }
                    if !matched {
                        return Err(Error::selection(
                            view,
                            format!("{name}: tag glob {pattern:?} matched nothing"),
                        ));
                    }
                }
                TagSelector::Latest | TagSelector::Exact(_) => {}
            }
        }
    }
    if by_tag.is_empty() {
        return Err(Error::selection(
            view,
            format!("{name}: tag selection matched nothing"),
        ));
    }
    let mut matched_files = BTreeSet::new();
    let mut releases = Vec::new();
    for (_, mut release) in by_tag {
        // Every pattern is tried, not only up to the first that matches:
        // two patterns that match one asset have both matched something.
        release.assets.retain(|asset| {
            let mut kept = false;
            for (at, pattern) in assets.files.iter().enumerate() {
                if crate::glob::matches(pattern, &asset.name) {
                    matched_files.insert(at);
                    kept = true;
                }
            }
            kept
        });
        releases.push(release);
    }
    if matched_files.len() != assets.files.len() {
        let missing = assets
            .files
            .iter()
            .enumerate()
            .filter(|(at, _)| !matched_files.contains(at))
            .map(|(_, pattern)| pattern.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(Error::selection(
            view,
            format!("{name}: asset glob(s) {missing:?} matched nothing"),
        ));
    }
    // Validate the exact canonical GitHub URL of every selected asset before
    // any asset request or selection write. Planning uses the same validator.
    for release in &releases {
        plan_snapshot(repo, release)
            .map_err(|error| Error::selection(view, format!("{name}: {error}")))?;
    }
    Ok(releases)
}

fn read_selection(online: &Online, repository: &str) -> Result<Option<Selection>, Error> {
    let path = online.selection_path(repository);
    let Some(bytes) = read_state_bytes(&path, MAX_SELECTION as u64)? else {
        return Ok(None);
    };
    let selection: Selection = cjson::from_reader(bytes.as_slice())
        .map_err(|error| Error::state(path.display().to_string(), error))?;
    if selection.agm != FORMAT || selection.repository != repository {
        return Err(Error::state(
            path.display().to_string(),
            "not this github-release selection",
        ));
    }
    Ok(Some(selection))
}

fn write_selection(online: &Online, selection: &Selection) -> Result<(), Error> {
    let path = online.selection_path(&selection.repository);
    let text = cjson::to_string(selection)
        .map_err(|error| Error::state(path.display().to_string(), error))?;
    if text.len() > MAX_SELECTION {
        return Err(Error::selection(
            &selection.repository,
            format!("selection exceeds {MAX_SELECTION} bytes; previous selection stays"),
        ));
    }
    agm_core::fsio::write_atomic(&path, text.as_bytes())
        .map_err(|error| Error::io(format!("writing {}", path.display()), error))
}

fn plan(online: &Online, repository: &GithubReleaseRepository, view: &str) -> Result<Built, Error> {
    let Some(selection) = read_selection(online, view)? else {
        return Ok(Built::Skip(format!(
            "{view}: nothing synced yet; run `agm sync`"
        )));
    };
    let index = online.fetch_index(view);
    let mut files = BTreeMap::new();
    for selected in &selection.selected {
        for release in &selected.releases {
            let planned = plan_snapshot(&selected.repo, release)
                .map_err(|error| Error::plan(view, error.to_string()))?;
            for file in planned.files {
                let asset = release
                    .assets
                    .iter()
                    .find(|asset| {
                        agm_src_ghrel::asset_path(&selected.repo, &release.tag, &asset.name)
                            == file.path
                    })
                    .ok_or_else(|| Error::plan(view, format!("no asset for {}", file.path)))?;
                let entry = index.get(&asset.url)?.ok_or_else(|| {
                    Error::plan(
                        view,
                        format!("{} was not fetched; run `agm sync`", asset.url),
                    )
                })?;
                if !online.store.contains(&entry.sha256)? {
                    return Err(Error::plan(
                        view,
                        format!("the blob for {} is missing; run `agm sync`", asset.url),
                    ));
                }
                if file
                    .sha256
                    .as_ref()
                    .is_some_and(|hex| Hash::from_hex(hex).ok() != Some(entry.sha256))
                {
                    return Err(Error::plan(view, format!("{} changed on disk", asset.url)));
                }
                if file.size.is_some() && file.size != Some(entry.size) {
                    return Err(Error::plan(view, format!("{} changed size", asset.url)));
                }
                let snapshot = SnapshotFile {
                    path: file.path,
                    hash: entry.sha256,
                    size: entry.size,
                };
                if files
                    .insert(snapshot.path.clone(), snapshot.clone())
                    .is_some_and(|previous| previous != snapshot)
                {
                    return Err(Error::plan(
                        view,
                        format!("conflicting assets for {}", snapshot.path),
                    ));
                }
            }
        }
    }
    let files: Vec<SnapshotFile> = files.into_values().collect();
    let metadata = cjson::to_string(&selection.selected)
        .map_err(|error| Error::plan(view, error.to_string()))?;
    let repositories = selection
        .selected
        .iter()
        .map(|selected| format!("{}/{}", selected.repo.owner, selected.repo.name))
        .collect();
    Ok(Built::Go(Planned {
        files,
        upstream_point: format!("github-release {}", Hash::of(metadata.as_bytes()).to_hex()),
        note: String::new(),
        kind: Kind::GithubRelease,
        view: Some(agm_core::root::View {
            upstream: repository.id.clone(),
            suites: Vec::new(),
            repositories,
        }),
        instead: None,
        recorded: None,
    }))
}

/// The next `rel=\"next\"` URL in a GitHub `Link` header, restricted to the
/// same HTTPS API host so a header can never redirect credentials elsewhere.
fn next_link_headers(link: Option<&str>, repo: &Repo) -> Result<Option<String>, Error> {
    let Some(link) = link else {
        return Ok(None);
    };
    for part in link.split(',') {
        if !part.contains("rel=\"next\"") {
            continue;
        }
        let start = part
            .find('<')
            .ok_or_else(|| Error::upstream("Link", "missing <"))?;
        let end = part[start + 1..]
            .find('>')
            .map(|end| start + 1 + end)
            .ok_or_else(|| Error::upstream("Link", "missing >"))?;
        let url = &part[start + 1..end];
        let prefix = format!(
            "https://api.github.com/repos/{}/{}/releases",
            repo.owner, repo.name
        );
        if !url
            .strip_prefix(&prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['?', '/']))
        {
            return Err(Error::upstream(
                url,
                "pagination left this repository's HTTPS API URL",
            ));
        }
        return Ok(Some(url.to_string()));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;
    use std::io;
    use std::path::Path;

    use agm_src_http::{BoxBody, FetchError, Fetcher, ReadBody};
    use agm_testutil::TestDir;

    use super::*;
    use crate::config::Config;
    use crate::sync::{session, sync_with_github_token};

    const NOW: &str = "2026-12-19T00:00:00Z";
    const REPO: &str = "BurntSushi/ripgrep";
    const API16: &str = "https://api.github.com/repos/BurntSushi/ripgrep/releases/tags/16.0.0";
    const ASSET: &str = "https://github.com/BurntSushi/ripgrep/releases/download/16.0.0/ripgrep-16.0.0-aarch64-apple-darwin.tar.gz.sha256";
    const FIXTURE16: &str = include_str!("../../agm-src-ghrel/tests/fixtures/ripgrep-16.0.0.json");
    const FIXTURE11: &str = include_str!("../../agm-src-ghrel/tests/fixtures/ripgrep-11.0.0.json");
    const ASSET_BYTES: &[u8] = include_bytes!(
        "../../agm-src-ghrel/tests/fixtures/ripgrep-16.0.0-aarch64-apple-darwin.tar.gz.sha256"
    );

    #[derive(Clone)]
    struct Answer {
        status: u16,
        body: Vec<u8>,
        etag: Option<String>,
        link: Option<String>,
        location: Option<String>,
        remaining: Option<String>,
        reset: Option<String>,
        retry_after: Option<String>,
    }

    impl Answer {
        fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
            Self {
                status,
                body: body.into(),
                etag: None,
                link: None,
                location: None,
                remaining: None,
                reset: None,
                retry_after: None,
            }
        }

        fn etag(mut self, etag: &str) -> Self {
            self.etag = Some(etag.to_string());
            self
        }

        fn link(mut self, link: &str) -> Self {
            self.link = Some(link.to_string());
            self
        }

        fn location(mut self, location: &str) -> Self {
            self.location = Some(location.to_string());
            self
        }

        fn limit(mut self, remaining: u32, reset: i64) -> Self {
            self.remaining = Some(remaining.to_string());
            self.reset = Some(reset.to_string());
            self
        }
    }

    #[derive(Default)]
    struct Mock {
        answers: RefCell<Vec<Answer>>,
        calls: RefCell<Vec<FetchSpec>>,
    }

    impl Mock {
        fn new(answers: Vec<Answer>) -> Self {
            Self {
                answers: RefCell::new(answers),
                calls: RefCell::new(Vec::new()),
            }
        }

        fn urls(&self) -> Vec<String> {
            self.calls
                .borrow()
                .iter()
                .map(|spec| spec.url.clone())
                .collect()
        }
    }

    impl Fetcher for Mock {
        fn get(
            &self,
            spec: &FetchSpec,
        ) -> impl Future<Output = Result<(Headers, BoxBody<'_>), FetchError>> {
            self.calls.borrow_mut().push(spec.clone());
            let answer = self.answers.borrow_mut().remove(0);
            let mut extra = BTreeMap::new();
            if let Some(link) = answer.link {
                extra.insert("link".to_string(), link);
            }
            if let Some(location) = answer.location {
                extra.insert("location".to_string(), location);
            }
            if let Some(remaining) = answer.remaining {
                extra.insert("x-ratelimit-remaining".to_string(), remaining);
            }
            if let Some(reset) = answer.reset {
                extra.insert("x-ratelimit-reset".to_string(), reset);
            }
            if let Some(retry) = answer.retry_after {
                extra.insert("retry-after".to_string(), retry);
            }
            let headers = Headers {
                etag: answer.etag,
                last_modified: None,
                content_length: Some(answer.body.len() as u64),
                range_start: None,
                status: answer.status,
                extra,
            };
            std::future::ready(Ok((
                headers,
                Box::pin(ReadBody(io::Cursor::new(answer.body))) as BoxBody<'_>,
            )))
        }
    }

    fn now() -> jiff::Timestamp {
        NOW.parse().expect("the reference time")
    }

    fn make_online(tag: &str, config: &str) -> (TestDir, Online) {
        let dir = TestDir::new(tag);
        fs::write(dir.join("agm.toml"), config).expect("write agm.toml");
        let online = Online::open(&dir).expect("open online");
        (dir, online)
    }

    fn recorded_config(files: &str, tags: &str) -> String {
        format!(
            "[repository.assets]\nkind = \"github-release\"\n\
             assets = {{ \"{REPO}\" = {{ tags = {tags:?}, files = [{files:?}] }} }}\n\n\
             [channel.weekly]\ncadence = \"weekly\"\noverlap = 1\nseed = \"quarterly\"\n"
        )
    }

    fn recorded_online(tag: &str) -> (TestDir, Online) {
        make_online(
            tag,
            &recorded_config("*aarch64-apple-darwin.tar.gz.sha256", "16.0.0"),
        )
    }

    fn resolve_only(
        online: &Online,
        mock: &Mock,
        token: Option<String>,
    ) -> Result<Selection, Error> {
        let repository = online.config.repositories["assets"]
            .github_release()
            .expect("github-release config");
        let engine = agm_fetch::Engine::new(mock).expect("engine");
        session(online, &engine, token, async |fetch| {
            Box::pin(Adapter::new(repository).resolve(online, fetch, now())).await
        })
    }

    fn canonical_asset_url(repo: &str, tag: &str, name: &str) -> String {
        format!("https://github.com/{repo}/releases/download/{tag}/{name}")
    }

    fn asset_json(name: &str, url: &str, digest: Option<&str>, size: u64) -> String {
        let digest = digest.map_or_else(|| "null".to_string(), |hex| format!("\"sha256:{hex}\""));
        format!(
            "{{\"name\":{name:?},\"browser_download_url\":{url:?},\"size\":{size},\"digest\":{digest}}}"
        )
    }

    fn release_with_assets(tag: &str, draft: bool, prerelease: bool, assets: &[String]) -> String {
        format!(
            "{{\"tag_name\":{tag:?},\"draft\":{draft},\"prerelease\":{prerelease},\"assets\":[{}]}}",
            assets.join(",")
        )
    }

    fn release_json(repo: &str, tag: &str, draft: bool, prerelease: bool) -> String {
        let url = canonical_asset_url(repo, tag, "a.txt");
        release_with_assets(
            tag,
            draft,
            prerelease,
            &[asset_json("a.txt", &url, None, 1)],
        )
    }

    fn index_bytes(online: &Online, view: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        online
            .fetch_index(view)
            .write_lines(&mut bytes)
            .expect("read fetch index");
        bytes
    }

    fn view_config(id: &str, repos: &[String], tags: &str) -> String {
        let assets = repos
            .iter()
            .map(|repo| format!("{repo:?} = {{ tags = {tags:?} }}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("[repository.{id}]\nkind = \"github-release\"\nassets = {{ {assets} }}\n")
    }

    fn one_repo_config(repos: &[String], tags: &str) -> String {
        view_config("assets", repos, tags)
    }

    fn resolve_all(online: &Online, mock: &Mock, token: Option<String>) -> Result<usize, Error> {
        let engine = agm_fetch::Engine::new(mock).expect("engine");
        session(online, &engine, token, async |fetch| {
            let mut resolved = 0;
            for repository in online.config.repositories.values() {
                if let Some(github) = repository.github_release() {
                    Box::pin(Adapter::new(github).resolve(online, fetch, now())).await?;
                    resolved += 1;
                }
            }
            Ok(resolved)
        })
    }

    fn assert_tree_lacks_token(dir: &Path, token: &str) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                assert_tree_lacks_token(&path, token);
            } else {
                let bytes = fs::read(&path).unwrap();
                assert!(
                    !bytes
                        .windows(token.len())
                        .any(|window| window == token.as_bytes()),
                    "token leaked into {}",
                    path.display()
                );
            }
        }
    }

    #[test]
    fn a_recorded_sync_replays_with_its_api_answers_and_headers() {
        let (_fetch_dir, fetch_host) = recorded_online("ghrel-replay-a");
        let (_sign_dir, sign_host) = recorded_online("ghrel-replay-b");
        let mock = Mock::new(vec![
            Answer::new(200, FIXTURE16.as_bytes().to_vec()).etag("\"api16\""),
            Answer::new(200, ASSET_BYTES.to_vec()).etag("\"asset16\""),
        ]);
        let engine = agm_fetch::Engine::new(&mock).unwrap();
        let record = crate::testing::assert_replays(&fetch_host, &sign_host, &engine, now());
        let Some(crate::record::Outcome::Response { status, etag, .. }) =
            record.requests().get(API16)
        else {
            panic!("{:?}", record.requests().get(API16));
        };
        assert_eq!((*status, etag.as_deref()), (200, Some("\"api16\"")));
    }

    #[test]
    fn recorded_fixture_syncs_and_api_304_reuses_the_selection() {
        let (_dir, online) = recorded_online("ghrel-recorded");
        let mock = Mock::new(vec![
            Answer::new(200, FIXTURE16.as_bytes().to_vec()).etag("\"api16\""),
            Answer::new(200, ASSET_BYTES.to_vec()).etag("\"asset16\""),
        ]);
        let report = sync_with_github_token(
            &online,
            now(),
            &agm_fetch::Engine::new(&mock).unwrap(),
            None,
        )
        .expect("sync succeeds");
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert_eq!(report.fetched, 1);
        assert_eq!(mock.urls(), [API16, ASSET]);
        let calls = mock.calls.borrow();
        assert_eq!(calls[0].github.as_ref().unwrap().api_version, API_VERSION);
        assert!(calls[0].github.as_ref().unwrap().token.is_none());
        assert!(calls[1].github.is_none(), "asset got API headers");
        drop(calls);
        let before = fs::read(online.selection_path("assets")).unwrap();
        let lines = crate::release::plan(&online, NOW).unwrap();
        assert!(lines[0].starts_with("assets: #1 "), "{lines:?}");

        // The published digest already names the blob in the store, so the
        // asset needs no request at all. The API's 304 reuses its cache.
        let mock = Mock::new(vec![Answer::new(304, Vec::new()).etag("\"api16\"")]);
        let report = sync_with_github_token(
            &online,
            now(),
            &agm_fetch::Engine::new(&mock).unwrap(),
            None,
        )
        .expect("304 sync succeeds");
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert_eq!(report.unchanged, 0, "a known digest needs no asset request");
        assert_eq!(mock.urls(), [API16]);
        assert_eq!(mock.calls.borrow()[0].etag.as_deref(), Some("\"api16\""));
        assert_eq!(fs::read(online.selection_path("assets")).unwrap(), before);
        assert_eq!(
            crate::release::plan(&online, "2026-12-19T00:00:01Z").unwrap(),
            ["assets: unchanged at #1"]
        );
    }

    /// I12: a wish for an asset of a listed repository widens its `tags`
    /// and `files` for the run, so the sync selects that asset; the
    /// configuration file is not touched.
    #[test]
    fn a_wished_asset_is_selected_for_the_run() {
        let (dir, mut online) = make_online(
            "ghrel-wish",
            &recorded_config("*aarch64-apple-darwin.tar.gz.sha256", "11.0.0"),
        );
        let config_before = fs::read(dir.join("agm.toml")).unwrap();
        let named = BTreeSet::from(["assets".to_string()]);
        let wish = agm_core::report::Wish {
            url: ASSET.to_string(),
            hits: 1,
        };
        let asked = crate::wishes::asked(
            &online.config,
            &named,
            &[wish],
            &agm_core::report::Scan::default(),
        );
        let lines = online.take_asked(asked).unwrap();
        // The configured tag alone has no such asset; the wished tag does.
        assert_eq!(lines.len(), 2, "{lines:?}");
        let api11 = "https://api.github.com/repos/BurntSushi/ripgrep/releases/tags/11.0.0";
        let mock = Mock::new(vec![
            Answer::new(200, FIXTURE11.as_bytes().to_vec()),
            Answer::new(200, FIXTURE16.as_bytes().to_vec()),
            Answer::new(200, ASSET_BYTES.to_vec()),
        ]);
        let report = sync_with_github_token(
            &online,
            now(),
            &agm_fetch::Engine::new(&mock).unwrap(),
            None,
        )
        .expect("sync succeeds");
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert_eq!(mock.urls(), [api11, API16, ASSET]);
        let selection = fs::read_to_string(online.selection_path("assets")).unwrap();
        assert!(
            selection.contains("ripgrep-16.0.0-aarch64-apple-darwin.tar.gz.sha256"),
            "{selection}"
        );
        assert_eq!(fs::read(dir.join("agm.toml")).unwrap(), config_before);
    }

    #[test]
    fn listed_404_and_empty_globs_preserve_the_previous_selection() {
        let (_dir, online) =
            make_online("ghrel-moved", &one_repo_config(&[REPO.to_string()], "v1"));
        // A null digest forces a conditional asset request on every sync, so
        // replacement and disappearance are visible rather than assumed away.
        let release = release_json(REPO, "v1", false, false);
        let first = Mock::new(vec![
            Answer::new(200, release.as_bytes().to_vec()).etag("\"api-v1\""),
            Answer::new(200, b"a".to_vec()).etag("\"asset-v1\""),
        ]);
        sync_with_github_token(
            &online,
            now(),
            &agm_fetch::Engine::new(&first).unwrap(),
            None,
        )
        .unwrap();
        let before = fs::read(online.selection_path("assets")).unwrap();
        let unchanged = Mock::new(vec![
            Answer::new(200, release.as_bytes().to_vec()).etag("\"api-v1\""),
            Answer::new(304, Vec::new()).etag("\"asset-v1\""),
        ]);
        let report = sync_with_github_token(
            &online,
            now(),
            &agm_fetch::Engine::new(&unchanged).unwrap(),
            None,
        )
        .unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert_eq!(report.unchanged, 1);
        assert_eq!(
            unchanged.calls.borrow()[1].etag.as_deref(),
            Some("\"asset-v1\"")
        );
        let moved = Mock::new(vec![
            Answer::new(200, release.as_bytes().to_vec()).etag("\"api-v1\""),
            Answer::new(404, b"Not Found".to_vec()),
        ]);
        let report = sync_with_github_token(
            &online,
            now(),
            &agm_fetch::Engine::new(&moved).unwrap(),
            None,
        )
        .unwrap();
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        assert!(
            report.failed[0].contains("upstream moved"),
            "{:?}",
            report.failed
        );
        assert_eq!(fs::read(online.selection_path("assets")).unwrap(), before);

        let (_other_dir, empty) = make_online(
            "ghrel-empty-asset",
            &recorded_config("does-not-match", "16.0.0"),
        );
        fs::write(empty.selection_path("assets"), &before).unwrap();
        let mock = Mock::new(vec![Answer::new(200, FIXTURE16.as_bytes().to_vec())]);
        let report =
            sync_with_github_token(&empty, now(), &agm_fetch::Engine::new(&mock).unwrap(), None)
                .unwrap();
        assert!(
            report.failed[0].contains("matched nothing"),
            "{:?}",
            report.failed
        );
        assert_eq!(fs::read(empty.selection_path("assets")).unwrap(), before);

        let (_tag_dir, tag_empty) = make_online("ghrel-empty-tag", &recorded_config("*", "\"1*\""));
        let mock = Mock::new(vec![Answer::new(200, b"[]".to_vec())]);
        let error = resolve_only(&tag_empty, &mock, None).unwrap_err();
        assert!(error.to_string().contains("matched nothing"), "{error}");
        assert_eq!(mock.calls.borrow().len(), 1);
    }

    /// R82: an asset this machine cannot write stops the sync, with the
    /// error's type, and the state stays as it was.
    #[test]
    fn a_local_failure_stops_the_sync() {
        let (_dir, online) = recorded_online("ghrel-local");
        let mock = Mock::new(vec![
            Answer::new(200, FIXTURE16.as_bytes().to_vec()),
            Answer::new(200, ASSET_BYTES.to_vec()),
        ]);
        fs::write(online.tmp().join("partial"), b"not a directory").unwrap();
        let engine = agm_fetch::Engine::new(&mock).unwrap();
        let error = sync_with_github_token(&online, now(), &engine, None).unwrap_err();
        assert!(matches!(error, Error::Io { .. }), "{error:?}");
        assert!(!online.selection_path("assets").exists());
    }

    #[test]
    fn selectors_skip_drafts_and_prereleases_but_explicit_tags_do_not() {
        let config = format!(
            "[repository.assets]\nkind = \"github-release\"\n\
             assets = {{ \"{REPO}\" = {{ tags = [\"latest-n:2\", \"1*\", \"11.0.0\", \"16-rc\", \"17-draft\"], files = [\"*\"] }} }}\n"
        );
        let (_dir, online) = make_online("ghrel-selectors", &config);
        let page2 = "https://api.github.com/repos/BurntSushi/ripgrep/releases?per_page=100&page=2";
        let page3 = "https://api.github.com/repos/BurntSushi/ripgrep/releases?per_page=100&page=3";
        let page1 = format!(
            "[{},{},{}]",
            release_json(REPO, "17-draft", true, false),
            release_json(REPO, "16-rc", false, true),
            release_json(REPO, "16.0.0", false, false)
        );
        let page2_body = format!(
            "[{},{}]",
            release_json(REPO, "15.0.0", false, false),
            release_json(REPO, "14.0.0", false, false)
        );
        let mock = Mock::new(vec![
            Answer::new(200, FIXTURE11.as_bytes().to_vec()),
            Answer::new(200, release_json(REPO, "16-rc", false, true)),
            Answer::new(200, release_json(REPO, "17-draft", true, false)),
            Answer::new(200, page1)
                .link(&format!("<{page2}>; rel=\"next\", <{page3}>; rel=\"last\"")),
            Answer::new(200, page2_body).link(&format!("<{page3}>; rel=\"next\"")),
            Answer::new(200, b"[]".to_vec()),
        ]);
        let selection = resolve_only(&online, &mock, None).expect("selectors resolve");
        let tags: Vec<&str> = selection.selected[0]
            .releases
            .iter()
            .map(|release| release.tag.as_str())
            .collect();
        assert_eq!(
            tags,
            ["11.0.0", "14.0.0", "15.0.0", "16-rc", "16.0.0", "17-draft"],
            "{tags:?}"
        );
        assert!(
            selection.selected[0]
                .releases
                .iter()
                .any(|release| release.tag == "16-rc" && release.prerelease)
        );
        assert!(
            selection.selected[0]
                .releases
                .iter()
                .any(|release| release.tag == "17-draft" && release.draft)
        );
        assert!(!selection.selected[0].releases.iter().any(|release| {
            (release.draft && release.tag != "17-draft")
                || (release.prerelease && release.tag != "16-rc")
        }));
        // The explicit old tag is first, then every list page: a glob must
        // see the end to know its complete match set. Latest-n alone stops early.
        assert_eq!(mock.calls.borrow().len(), 6);
        assert!(mock.urls()[3].ends_with("page=1"));
        assert!(mock.urls()[4].ends_with("page=2"));
        assert!(mock.urls()[5].ends_with("page=3"));
    }

    #[test]
    fn latest_n_follows_link_only_until_n_stable_releases() {
        let (_dir, online) = make_online(
            "ghrel-latest-n",
            &one_repo_config(&[REPO.to_string()], "latest-n:2"),
        );
        let page2 = "https://api.github.com/repos/BurntSushi/ripgrep/releases?per_page=100&page=2";
        let page3 = "https://api.github.com/repos/BurntSushi/ripgrep/releases?per_page=100&page=3";
        let first = format!(
            "[{},{}]",
            release_json(REPO, "draft", true, false),
            release_json(REPO, "16.0.0", false, false)
        );
        let second = format!(
            "[{},{}]",
            release_json(REPO, "rc", false, true),
            release_json(REPO, "15.0.0", false, false)
        );
        let mock = Mock::new(vec![
            Answer::new(200, first).link(&format!("<{page2}>; rel=\"next\"")),
            Answer::new(200, second).link(&format!("<{page3}>; rel=\"next\"")),
        ]);
        let selection = resolve_only(&online, &mock, None).unwrap();
        let tags: Vec<&str> = selection.selected[0]
            .releases
            .iter()
            .map(|release| release.tag.as_str())
            .collect();
        assert_eq!(tags, ["15.0.0", "16.0.0"]);
        assert_eq!(mock.calls.borrow().len(), 2, "page 3 was not requested");
    }

    #[test]
    fn unauthenticated_budget_blocks_21_before_network_and_resets_with_jiff() {
        let mut repos: Vec<String> = (0..21).map(|n| format!("owner/repo{n}")).collect();
        repos.sort();
        let config = format!(
            "{}\n{}",
            view_config("assets", &repos[..11], "latest"),
            view_config("other", &repos[11..], "latest")
        );
        let (_dir, online) = make_online("ghrel-budget", &config);
        let answers = repos
            .iter()
            .map(|repo| Answer::new(200, release_json(repo, "v1", false, false)))
            .collect();
        let mock = Mock::new(answers);
        let error = resolve_all(&online, &mock, None).unwrap_err();
        assert!(error.to_string().contains("20 calls/hour"), "{error}");
        assert!(error.to_string().contains("no request was sent"), "{error}");
        assert_eq!(
            mock.calls.borrow().len(),
            20,
            "the 21st reached the fetcher"
        );
        let budget = read_budget(&online).unwrap();
        assert_eq!(budget.calls, 20);
        let later = now() + jiff::SignedDuration::from_hours(1);
        before_api(&online, later, false).expect("a new hour resets the window");
        assert_eq!(read_budget(&online).unwrap().calls, 1);
    }

    #[test]
    fn auth_class_transitions_never_share_remote_limit_or_reset_state() {
        let (_dir, online) = make_online(
            "ghrel-auth-class-transitions",
            &one_repo_config(&[REPO.to_string()], "latest"),
        );
        let reset = (now() + jiff::SignedDuration::from_hours(1)).to_string();
        let headers = |remaining: u32| Headers {
            etag: None,
            last_modified: None,
            content_length: Some(0),
            range_start: None,
            status: 200,
            extra: BTreeMap::from([
                ("x-ratelimit-remaining".to_string(), remaining.to_string()),
                (
                    "x-ratelimit-reset".to_string(),
                    (now().as_second() + 3600).to_string(),
                ),
            ]),
        };
        // An authenticated zero/remaining reset must not block an
        // unauthenticated call. The shared local counter still advances.
        write_budget(
            &online,
            &Budget {
                window_start: Some(NOW.to_string()),
                calls: 0,
                authenticated: Some(true),
                remaining: Some(0),
                reset: Some(reset.clone()),
            },
        )
        .unwrap();
        before_api(&online, now(), false).expect("the other class's zero is irrelevant");
        let budget = read_budget(&online).unwrap();
        assert_eq!(budget.calls, 1);
        assert_eq!(budget.authenticated, Some(false));
        assert_eq!((budget.remaining, budget.reset), (None, None));

        // The unauthenticated response's zero/reset belongs only to that
        // class. A token transition clears it and does not increment calls.
        after_api(&online, now(), &headers(0), false).unwrap();
        assert_eq!(read_budget(&online).unwrap().remaining, Some(0));
        before_api(&online, now(), true).expect("unauthenticated zero must not block a token");
        let budget = read_budget(&online).unwrap();
        assert_eq!(budget.calls, 1, "the token bypassed the local counter");
        assert_eq!(budget.authenticated, Some(true));
        assert_eq!((budget.remaining, budget.reset), (None, None));
        after_api(&online, now(), &headers(5000), true).unwrap();
        let budget = read_budget(&online).unwrap();
        assert_eq!(budget.remaining, Some(5000));
        assert_eq!(budget.reset.as_deref(), Some(reset.as_str()));
    }

    #[test]
    fn auth_transition_preserves_only_the_shared_unauthenticated_counter() {
        let (_dir, online) = make_online(
            "ghrel-auth-class-counter",
            &one_repo_config(&[REPO.to_string()], "latest"),
        );
        write_budget(
            &online,
            &Budget {
                window_start: Some(NOW.to_string()),
                calls: 20,
                authenticated: Some(true),
                remaining: Some(5000),
                reset: Some((now() + jiff::SignedDuration::from_hours(1)).to_string()),
            },
        )
        .unwrap();
        // Authenticated 5000 remaining cannot authorize call 21 without a
        // token. The transition is persisted even though this call is blocked.
        let error = before_api(&online, now(), false).unwrap_err();
        assert!(error.to_string().contains("20 calls/hour"), "{error}");
        let budget = read_budget(&online).unwrap();
        assert_eq!(budget.calls, 20);
        assert_eq!(budget.authenticated, Some(false));
        assert_eq!((budget.remaining, budget.reset), (None, None));
        // Conversely, the unauthenticated cap cannot block an authenticated
        // call, and transitioning back still leaves the counter at 20.
        before_api(&online, now(), true).expect("the token ignores only the local cap");
        let budget = read_budget(&online).unwrap();
        assert_eq!(budget.calls, 20);
        assert_eq!(budget.authenticated, Some(true));
        assert_eq!((budget.remaining, budget.reset), (None, None));
    }

    #[test]
    fn budget_cjson_golden() {
        let budget = Budget {
            window_start: Some(NOW.to_string()),
            calls: 7,
            authenticated: Some(true),
            remaining: Some(5000),
            reset: Some("2026-12-19T01:00:00Z".to_string()),
        };
        let text = cjson::to_string(&budget).unwrap();
        assert_eq!(
            text,
            "{\"window_start\":\"2026-12-19T00:00:00Z\",\"calls\":7,\"authenticated\":true,\"remaining\":5000,\"reset\":\"2026-12-19T01:00:00Z\"}"
        );
        assert_eq!(
            cjson::from_reader::<_, Budget>(text.as_bytes()).unwrap(),
            budget
        );
    }

    #[test]
    fn token_bypasses_20_but_follows_github_limits_and_never_enters_state() {
        let mut repos: Vec<String> = (0..21).map(|n| format!("owner/repo{n}")).collect();
        repos.sort();
        let (_dir, online) = make_online("ghrel-token-21", &one_repo_config(&repos, "latest"));
        let reset = now().as_second() + 3600;
        let answers = repos
            .iter()
            .map(|repo| Answer::new(200, release_json(repo, "v1", false, false)).limit(5000, reset))
            .collect();
        let mock = Mock::new(answers);
        resolve_only(&online, &mock, Some("test-secret-token".to_string())).unwrap();
        assert_eq!(mock.calls.borrow().len(), 21);
        assert!(mock.calls.borrow().iter().all(|spec| {
            spec.github.as_ref().unwrap().token.as_deref() == Some("test-secret-token")
        }));
        assert_tree_lacks_token(&online.dir, "test-secret-token");

        let repos = vec!["owner/one".to_string(), "owner/two".to_string()];
        let (_limited_dir, limited) =
            make_online("ghrel-token-limited", &one_repo_config(&repos, "latest"));
        let mock = Mock::new(vec![
            Answer::new(200, release_json("owner/one", "v1", false, false)).limit(0, reset),
        ]);
        let error =
            resolve_only(&limited, &mock, Some("test-secret-token".to_string())).unwrap_err();
        assert!(
            error.to_string().contains("authenticated API limit"),
            "{error}"
        );
        assert_eq!(
            mock.calls.borrow().len(),
            1,
            "exhausted auth limit was not preflighted"
        );
    }

    #[test]
    fn token_is_not_sent_to_assets_or_persisted() {
        let (_dir, online) = recorded_online("ghrel-token-asset");
        let mock = Mock::new(vec![
            Answer::new(200, FIXTURE16.as_bytes().to_vec()),
            Answer::new(200, ASSET_BYTES.to_vec()),
        ]);
        let report = sync_with_github_token(
            &online,
            now(),
            &agm_fetch::Engine::new(&mock).unwrap(),
            Some("test-secret-token".to_string()),
        )
        .unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert!(
            mock.calls.borrow()[0]
                .github
                .as_ref()
                .unwrap()
                .token
                .is_some()
        );
        assert!(mock.calls.borrow()[1].github.is_none());
        let report_text = format!("{report:?}");
        assert!(!report_text.contains("test-secret-token"));
        assert_tree_lacks_token(&online.dir, "test-secret-token");
    }

    #[test]
    fn retry_after_http_date_is_recorded_as_a_jiff_timestamp() {
        let (_dir, online) = make_online(
            "ghrel-retry-date",
            &one_repo_config(&[REPO.to_string()], "latest"),
        );
        let headers = Headers {
            etag: None,
            last_modified: None,
            content_length: Some(0),
            range_start: None,
            status: 429,
            extra: BTreeMap::from([(
                "retry-after".to_string(),
                "Sat, 19 Dec 2026 01:00:00 GMT".to_string(),
            )]),
        };
        after_api(&online, now(), &headers, false).unwrap();
        assert_eq!(
            read_budget(&online).unwrap().reset.as_deref(),
            Some("2026-12-19T01:00:00Z")
        );
    }

    #[test]
    fn quota_403_and_429_fail_once_with_reset_and_no_retry() {
        for status in [403, 429] {
            let (_dir, online) = make_online(
                &format!("ghrel-quota-{status}"),
                &one_repo_config(&[REPO.to_string()], "latest"),
            );
            let mut answer = Answer::new(status, b"{}".to_vec());
            answer.retry_after = Some("120".to_string());
            answer.reset = Some((now().as_second() + 120).to_string());
            let mock = Mock::new(vec![answer]);
            let error = resolve_only(&online, &mock, None).unwrap_err();
            let message = error.to_string();
            assert!(message.contains(&status.to_string()), "{message}");
            assert!(message.contains("x-ratelimit-reset") || message.contains("Retry-After"));
            assert!(message.contains("no retry"), "{message}");
            assert_eq!(mock.calls.borrow().len(), 1);
        }
    }

    #[test]
    fn digest_and_size_mismatches_fail_before_the_blob_is_stored() {
        for (digest, published_size, body, expected) in [
            (None, Some(2), b"a".as_slice(), "size"),
            (
                Some(Hash::of(b"expected").to_hex()),
                Some(1),
                b"a".as_slice(),
                "SHA-256",
            ),
        ] {
            let (_dir, online) = make_online(
                &format!("ghrel-integrity-{expected}"),
                &one_repo_config(&[REPO.to_string()], "v1"),
            );
            let digest =
                digest.map_or_else(|| "null".to_string(), |hex| format!("\"sha256:{hex}\""));
            let release = format!(
                "{{\"tag_name\":\"v1\",\"draft\":false,\"prerelease\":false,\"assets\":[{{\"name\":\"a.txt\",\"browser_download_url\":\"https://github.com/BurntSushi/ripgrep/releases/download/v1/a.txt\",\"size\":{},\"digest\":{digest}}}]}}",
                published_size.unwrap()
            );
            let mock = Mock::new(vec![
                Answer::new(200, release),
                Answer::new(200, body.to_vec()),
            ]);
            let report = sync_with_github_token(
                &online,
                now(),
                &agm_fetch::Engine::new(&mock).unwrap(),
                None,
            )
            .unwrap();
            assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
            assert!(report.failed[0].contains(expected), "{:?}", report.failed);
            assert!(!online.store.contains(&Hash::of(body)).unwrap());
            assert!(!online.selection_path("assets").exists());
        }
    }

    #[test]
    fn a_known_digest_still_checks_the_published_size() {
        let (_dir, online) = make_online(
            "ghrel-known-size",
            &one_repo_config(&[REPO.to_string()], "v1"),
        );
        let hash = Hash::of(b"a").to_hex();
        let release = |size: u64| {
            format!(
                "{{\"tag_name\":\"v1\",\"draft\":false,\"prerelease\":false,\"assets\":[{{\"name\":\"a.txt\",\"browser_download_url\":\"https://github.com/BurntSushi/ripgrep/releases/download/v1/a.txt\",\"size\":{size},\"digest\":\"sha256:{hash}\"}}]}}"
            )
        };
        let first = Mock::new(vec![
            Answer::new(200, release(1)),
            Answer::new(200, b"a".to_vec()),
        ]);
        sync_with_github_token(
            &online,
            now(),
            &agm_fetch::Engine::new(&first).unwrap(),
            None,
        )
        .unwrap();
        let before = fs::read(online.selection_path("assets")).unwrap();
        // The hash is already stored, so no asset request is needed; the
        // inconsistent new size must nevertheless fail instead of being trusted.
        let second = Mock::new(vec![Answer::new(200, release(2))]);
        let report = sync_with_github_token(
            &online,
            now(),
            &agm_fetch::Engine::new(&second).unwrap(),
            None,
        )
        .unwrap();
        assert!(
            report.failed[0].contains("stored size 1"),
            "{:?}",
            report.failed
        );
        assert_eq!(second.calls.borrow().len(), 1);
        assert_eq!(fs::read(online.selection_path("assets")).unwrap(), before);
    }

    #[test]
    fn an_api_404_is_one_failed_request_and_preserves_state() {
        let (_dir, online) = make_online(
            "ghrel-api-404",
            &one_repo_config(&[REPO.to_string()], "missing"),
        );
        let mock = Mock::new(vec![Answer::new(
            404,
            b"{\"message\":\"Not Found\"}".to_vec(),
        )]);
        let error = resolve_only(&online, &mock, None).unwrap_err();
        assert!(error.to_string().contains("404"), "{error}");
        assert_eq!(mock.calls.borrow().len(), 1);
        assert!(!online.selection_path("assets").exists());
    }

    #[test]
    fn api_redirects_stop_after_one_initial_allowance_in_both_auth_classes() {
        for authenticated in [false, true] {
            let (_dir, online) = make_online(
                &format!("ghrel-api-redirect-{authenticated}"),
                &one_repo_config(&[REPO.to_string()], "latest"),
            );
            let target = "https://example.com/never-request-this";
            let mock = Mock::new(vec![
                Answer::new(302, FIXTURE16.as_bytes().to_vec())
                    .location(target)
                    .limit(0, now().as_second() + 3600),
            ]);
            let token = authenticated.then(|| "test-secret-token".to_string());
            let error = resolve_only(&online, &mock, token).unwrap_err();
            assert!(error.to_string().contains("redirect"), "{error}");
            assert!(error.to_string().contains("no redirect target"), "{error}");
            assert_eq!(
                mock.urls(),
                ["https://api.github.com/repos/BurntSushi/ripgrep/releases/latest"]
            );
            assert_eq!(
                mock.calls.borrow()[0]
                    .github
                    .as_ref()
                    .unwrap()
                    .token
                    .is_some(),
                authenticated
            );
            let budget = read_budget(&online).unwrap();
            assert_eq!(budget.authenticated, Some(authenticated));
            assert_eq!(budget.calls, u32::from(!authenticated));
            assert_eq!(
                (budget.remaining, budget.reset),
                (None, None),
                "redirect headers were recorded by after_api"
            );
        }
    }

    fn assert_304_change_preserves_old_state(
        tag: &str,
        old_digest: Option<&str>,
        new_digest: Option<&str>,
        new_size: u64,
        expected_error: &str,
    ) {
        let (_dir, online) = make_online(tag, &one_repo_config(&[REPO.to_string()], "v1"));
        let url = canonical_asset_url(REPO, "v1", "a.txt");
        let old_release = release_with_assets(
            "v1",
            false,
            false,
            &[asset_json("a.txt", &url, old_digest, 1)],
        );
        let first = Mock::new(vec![
            Answer::new(200, old_release).etag("\"api-v1\""),
            Answer::new(200, b"a".to_vec()).etag("\"asset-v1\""),
        ]);
        let report = sync_with_github_token(
            &online,
            now(),
            &agm_fetch::Engine::new(&first).unwrap(),
            None,
        )
        .unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert!(crate::release::plan(&online, NOW).unwrap()[0].starts_with("assets: #1 "));
        let old_selection = fs::read(online.selection_path("assets")).unwrap();
        let old_index = index_bytes(&online, "assets");

        let new_release = release_with_assets(
            "v1",
            false,
            false,
            &[asset_json("a.txt", &url, new_digest, new_size)],
        );
        let second = Mock::new(vec![
            Answer::new(200, new_release).etag("\"api-v1\""),
            Answer::new(304, Vec::new()).etag("\"asset-v1\""),
        ]);
        let report = sync_with_github_token(
            &online,
            now(),
            &agm_fetch::Engine::new(&second).unwrap(),
            None,
        )
        .unwrap();
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        assert!(
            report.failed[0].contains(expected_error),
            "{:?}",
            report.failed
        );
        assert_eq!(
            fs::read(online.selection_path("assets")).unwrap(),
            old_selection
        );
        assert_eq!(index_bytes(&online, "assets"), old_index);
        assert_eq!(
            crate::release::plan(&online, "2026-12-19T00:00:01Z").unwrap(),
            ["assets: unchanged at #1"]
        );
        assert!(online.store.contains(&Hash::of(b"a")).unwrap());
    }

    #[test]
    fn asset_304_with_changed_digest_preserves_selection_and_index() {
        let old = Hash::of(b"a").to_hex();
        let new = Hash::of(b"b").to_hex();
        assert_304_change_preserves_old_state(
            "ghrel-304-digest",
            Some(&old),
            Some(&new),
            1,
            "SHA-256",
        );
    }

    #[test]
    fn asset_304_with_changed_size_preserves_selection_and_index() {
        assert_304_change_preserves_old_state("ghrel-304-size", None, None, 2, "size");
    }

    #[test]
    fn listed_404_does_not_commit_a_partial_fetch_index() {
        let config = format!(
            "[sync]\nfetch_concurrency = 1\n\n{}",
            one_repo_config(&[REPO.to_string()], "v1")
        );
        let (_dir, online) = make_online("ghrel-partial-index", &config);
        let url_a = canonical_asset_url(REPO, "v1", "a.txt");
        let url_b = canonical_asset_url(REPO, "v1", "b.txt");
        let old_a = Hash::of(b"one").to_hex();
        let old_b = Hash::of(b"two").to_hex();
        let old_release = release_with_assets(
            "v1",
            false,
            false,
            &[
                asset_json("a.txt", &url_a, Some(&old_a), 3),
                asset_json("b.txt", &url_b, Some(&old_b), 3),
            ],
        );
        let first = Mock::new(vec![
            Answer::new(200, old_release).etag("\"api-v1\""),
            Answer::new(200, b"one".to_vec()).etag("\"old-a\""),
            Answer::new(200, b"two".to_vec()).etag("\"old-b\""),
        ]);
        let report = sync_with_github_token(
            &online,
            now(),
            &agm_fetch::Engine::new(&first).unwrap(),
            None,
        )
        .unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        crate::release::plan(&online, NOW).unwrap();
        let old_selection = fs::read(online.selection_path("assets")).unwrap();
        let old_index = index_bytes(&online, "assets");

        let new_a = Hash::of(b"ONE").to_hex();
        let new_b = Hash::of(b"TWO").to_hex();
        let new_release = release_with_assets(
            "v1",
            false,
            false,
            &[
                asset_json("a.txt", &url_a, Some(&new_a), 3),
                asset_json("b.txt", &url_b, Some(&new_b), 3),
            ],
        );
        let second = Mock::new(vec![
            Answer::new(200, new_release).etag("\"api-v1\""),
            Answer::new(200, b"ONE".to_vec()).etag("\"new-a\""),
            Answer::new(404, b"Not Found".to_vec()),
        ]);
        let report = sync_with_github_token(
            &online,
            now(),
            &agm_fetch::Engine::new(&second).unwrap(),
            None,
        )
        .unwrap();
        assert!(
            report.failed[0].contains("upstream moved"),
            "{:?}",
            report.failed
        );
        assert_eq!(
            second.urls(),
            [
                format!("https://api.github.com/repos/{REPO}/releases/tags/v1"),
                url_a.clone(),
                url_b.clone()
            ]
        );
        assert_eq!(
            fs::read(online.selection_path("assets")).unwrap(),
            old_selection
        );
        assert_eq!(index_bytes(&online, "assets"), old_index);
        assert_eq!(
            online
                .fetch_index("assets")
                .get(&url_a)
                .unwrap()
                .unwrap()
                .sha256,
            Hash::from_hex(&old_a).unwrap()
        );
        assert_eq!(
            crate::release::plan(&online, "2026-12-19T00:00:01Z").unwrap(),
            ["assets: unchanged at #1"]
        );
        assert!(online.store.contains(&Hash::of(b"one")).unwrap());
        assert!(online.store.contains(&Hash::of(b"two")).unwrap());
    }

    /// R94: GitHub writes a `+` of an asset's name as `%2B`; the asset is
    /// fetched at that URL and planned at its decoded path.
    #[test]
    fn an_asset_url_with_an_escaped_plus_syncs_and_plans() {
        let (_dir, online) = make_online(
            "ghrel-escaped-plus",
            &one_repo_config(&[REPO.to_string()], "v1"),
        );
        let url = canonical_asset_url(REPO, "v1", "a%2Bb.txt");
        let release =
            release_with_assets("v1", false, false, &[asset_json("a+b.txt", &url, None, 1)]);
        let mock = Mock::new(vec![
            Answer::new(200, release).etag("\"api-v1\""),
            Answer::new(200, b"a".to_vec()).etag("\"asset-v1\""),
        ]);
        let report = sync_with_github_token(
            &online,
            now(),
            &agm_fetch::Engine::new(&mock).unwrap(),
            None,
        )
        .unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert_eq!(mock.urls()[1], url);
        let lines = crate::release::plan(&online, NOW).unwrap();
        assert!(lines[0].starts_with("assets: #1 "), "{lines:?}");
        // Served at the decoded path, as a site would, whether the client
        // writes the `+` or GitHub's `%2B`.
        let root = online
            .store
            .snapshots("assets")
            .unwrap()
            .unwrap()
            .latest()
            .unwrap()
            .root;
        let store_dir = online.dir.join("store");
        drop(online);
        let store = std::sync::Arc::new(agm_core::store::Store::open(&store_dir).unwrap());
        let view = agm_serve::TreeView::open(store, root).unwrap();
        for path in ["a+b.txt", "a%2Bb.txt"] {
            let path = format!("/{REPO}/releases/download/v1/{path}");
            assert!(
                matches!(
                    view.lookup("github.com", &path).unwrap(),
                    agm_serve::Response::File { .. }
                ),
                "{path}"
            );
        }
    }

    #[test]
    fn noncanonical_asset_url_is_refused_before_any_asset_request() {
        let (_dir, online) = make_online(
            "ghrel-noncanonical-url",
            &one_repo_config(&[REPO.to_string()], "v1"),
        );
        let canonical = canonical_asset_url(REPO, "v1", "a.txt");
        let old_release = release_with_assets(
            "v1",
            false,
            false,
            &[asset_json("a.txt", &canonical, None, 1)],
        );
        let first = Mock::new(vec![
            Answer::new(200, old_release).etag("\"api-v1\""),
            Answer::new(200, b"a".to_vec()).etag("\"asset-v1\""),
        ]);
        sync_with_github_token(
            &online,
            now(),
            &agm_fetch::Engine::new(&first).unwrap(),
            None,
        )
        .unwrap();
        crate::release::plan(&online, NOW).unwrap();
        let old_selection = fs::read(online.selection_path("assets")).unwrap();
        let old_index = index_bytes(&online, "assets");

        let outside = "https://example.com/a.txt";
        let new_release =
            release_with_assets("v1", false, false, &[asset_json("a.txt", outside, None, 1)]);
        let second = Mock::new(vec![Answer::new(200, new_release).etag("\"api-v1\"")]);
        let report = sync_with_github_token(
            &online,
            now(),
            &agm_fetch::Engine::new(&second).unwrap(),
            None,
        )
        .unwrap();
        assert!(
            report.failed[0].contains("asset URL"),
            "{:?}",
            report.failed
        );
        assert_eq!(second.calls.borrow().len(), 1, "an asset was requested");
        assert!(!second.urls().iter().any(|url| url == outside));
        assert_eq!(
            fs::read(online.selection_path("assets")).unwrap(),
            old_selection
        );
        assert_eq!(index_bytes(&online, "assets"), old_index);
        assert_eq!(
            crate::release::plan(&online, "2026-12-19T00:00:01Z").unwrap(),
            ["assets: unchanged at #1"]
        );
    }

    #[test]
    fn state_reads_refuse_oversize_at_the_boundary() {
        let (_dir, online) = make_online(
            "ghrel-bounded-state",
            &one_repo_config(&[REPO.to_string()], "latest"),
        );
        let path = budget_path(&online);
        let valid = cjson::to_string(&Budget::default()).unwrap();
        fs::write(&path, format!("{valid:>4096}")).unwrap();
        assert_eq!(read_budget(&online).unwrap(), Budget::default());
        fs::write(&path, format!("{valid:>4097}")).unwrap();
        assert!(
            read_budget(&online)
                .unwrap_err()
                .to_string()
                .contains("larger than 4096")
        );

        let selection = online.selection_path("assets");
        fs::write(&selection, b"1234").unwrap();
        assert_eq!(
            read_state_bytes(&selection, 4).unwrap(),
            Some(b"1234".to_vec())
        );
        fs::write(&selection, b"12345").unwrap();
        assert!(
            read_state_bytes(&selection, 4)
                .unwrap_err()
                .to_string()
                .contains("larger than 4")
        );
        fs::remove_file(selection).unwrap();
        assert_eq!(
            read_state_bytes(&online.selection_path("assets"), 4).unwrap(),
            None
        );
    }

    #[test]
    fn strict_config_defaults_and_refuses_unknown_or_unsafe_fields() {
        let config = Config::parse(&one_repo_config(&[REPO.to_string()], "latest")).unwrap();
        let github = config.repositories["assets"].github_release().unwrap();
        assert_eq!(github.assets[REPO].files, ["*"]);
        assert_eq!(github.assets[REPO].tags, [TagSelector::Latest]);
        for config in [
            "[repository.assets]\nkind=\"github-release\"\nassets={}\n",
            "[repository.assets]\nkind=\"github-release\"\nunknown=1\nassets={\"o/r\"={}}\n",
            "[repository.assets]\nkind=\"github-release\"\nassets={\"o/r\"={unknown=1}}\n",
            "[repository.assets]\nkind=\"github-release\"\nassets={\"o/r\"={tags=\"latest\",n=2}}\n",
            "[repository.assets]\nkind=\"github-release\"\nassets={\"o/r\"={files=\"*\"}}\n",
            "[repository.assets]\nkind=\"github-release\"\nassets={\"o/r\"={tags=\"latest-n\"}}\n",
            "[repository.assets]\nkind=\"github-release\"\nassets={\"o/r\"={tags=\"bad/tag\"}}\n",
            "[repository.assets]\nkind=\"github-release\"\nassets={\"o/r\"={files=[\".agm-*\"]}}\n",
            "[repository.assets]\nkind=\"github-release\"\nassets={\"o/r\"={files=[]}}\n",
            "[repository.assets]\nkind=\"github-release\"\nassets={\".agm-owner/r\"={}}\n",
            "[repository.assets]\nkind=\"github-release\"\nassets={\"o/.agm-repo\"={}}\n",
        ] {
            assert!(Config::parse(config).is_err(), "accepted {config}");
        }
        let duplicate = Config::parse(
            "[repository.assets]\nkind=\"github-release\"\nassets={\"o/r\"={tags=\"latest\"},\"https://github.com/o/r\"={tags=\"latest\"}}\n",
        )
        .unwrap_err();
        assert!(
            duplicate
                .to_string()
                .contains("duplicates normalized repository"),
            "{duplicate}"
        );
    }
}
