//! `agm sync` for a `cargo` upstream and its views (A5, B19, DESIGN §7.3,
//! §11.3, decision 38).
//!
//! One sync of an upstream fetches each URL once for all its views, in two
//! phases (B23): [`metadata`] fetches
//!
//! 1. `config.json` of the sparse index;
//! 2. the index file of every crate the selection needs, to a fixed point:
//!    the crates the pins and lockfiles name, then every crate a selected
//!    version depends on (the same rules the registry follows: every
//!    target, every optional dependency, dev dependencies only with
//!    `dev_deps`);
//!
//! and [`Pending::data`], view by view, in the order `agm sync` gives,
//!
//! 3. the `.crate` file of every selected version, checked against the
//!    index `cksum` while it streams and never stored unless it matches
//!    (R68), unless the store already holds that `cksum`: a published
//!    version never changes, so it is not asked. The ones the store lacks
//!    are asked as one batch (R66); one that fails fails its view, which
//!    keeps its previous selection.
//!
//! Index files and `.crate` files go through the same fetch path as an
//! `http` repository's URLs (DESIGN §3.5): the fetch index records their
//! validators, so a second sync asks for the index files and gets
//! `304 Not Modified` unless something changed.
//!
//! The selection is written to the online directory (`selection/<id>.json`)
//! for `agm plan`, which plans the snapshot from it (A6).
//!
//! Everything here is a function of the configuration and the operator's
//! files: the lockfiles are read from the online directory, nothing reads a
//! clock, and the same inputs give the same selection.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use agm_core::cjson;
use agm_core::store::Hash;
use agm_fetch::Engine;
use agm_plan::{Cargo, Dep, Ecosystem, PkgVer, PlanConfig, PlanInput, plan as run_plan};
use agm_src_cargo::{
    CrateEntry, base_url_host, crate_url, drop_versions, index_path, is_valid_crate_name,
    lockfile_deps, parse_index_file, parse_lockfile, registry,
};
use agm_src_http::{FetchIndex, FetchSpec, Fetcher};

use crate::config::CargoRepository;
use crate::dir::Online;
use crate::error::{Error, FetchFailure};
use crate::kind::{Local, Missing, UpstreamSync};
use crate::sync::{Fetch, SyncReport, UrlJob, session};

// The sparse index's host, where the index files and `config.json` live,
// and the configuration file every crates.io snapshot carries (protocol
// §3.3).
use agm_core::served::{CARGO_CONFIG as CONFIG_FILE, CARGO_INDEX_HOST};

/// How deep below the online directory a `lockfiles` glob is followed.
const MAX_DEPTH: usize = 16;

/// How many files one glob may consider.
const MAX_FILES: usize = 100_000;

/// The format tag of the names document (A7).
pub(crate) const NAMES_FORMAT: &str = "cargo-names/1";

/// What one sync of a cargo repository did.
#[derive(Debug, Default)]
pub struct Report {
    /// Whether the crates.io database dump was read for the name list.
    pub names: bool,
    /// Notes for the operator, such as a dump that could not be fetched.
    pub notes: Vec<String>,
    /// Index files fetched.
    pub index_files: u64,
    /// Selectors fetched.
    pub crates: u64,
    /// URLs the server said were unchanged.
    pub unchanged: u64,
    /// `.crate` files already in the store under their `cksum`, not asked.
    pub known: u64,
    /// Selected versions, summed over the views.
    pub selected: u64,
    /// One message per URL or hold that failed.
    pub failed: Vec<String>,
}

impl Report {
    /// The summary line.
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "index files {}, crates {}, unchanged {}, already in the store {}, selected {}, \
             failed {}",
            self.index_files,
            self.crates,
            self.unchanged,
            self.known,
            self.selected,
            self.failed.len()
        )
    }
}

/// Sync the `cargo` upstream of `views`, every view of it the configuration
/// declares (A5, B19, decision 38): both phases in a row, the views in the
/// order given. `agm sync` runs the phases itself, across upstreams (B23).
///
/// # Errors
/// As [`metadata`] and [`Pending::data`].
pub fn sync(
    online: &Online,
    views: &[&CargoRepository],
    now: jiff::Timestamp,
    engine: &Engine<impl Fetcher>,
) -> Result<Report, Error> {
    session(online, engine, async |fetch| {
        let mut pending = metadata(online, views, now, fetch).await?;
        for view in views {
            pending.data(online, &view.id, fetch).await?;
        }
        Ok(pending.finish())
    })
}

/// The metadata phase of a `cargo` upstream (B23, DESIGN §3.5): the name
/// list, `config.json`, and the closure of every view, each index file
/// asked once for all of them. No `.crate` file is asked: each view's list
/// of them waits in the result for the data phase.
///
/// A view whose closure cannot be completed is a failure in the report;
/// its selection is left as it was, and the other views go on.
///
/// # Errors
/// Returns an error when the fetch index or the store cannot
/// be read or written, or the names document cannot be.
async fn metadata(
    online: &Online,
    views: &[&CargoRepository],
    now: jiff::Timestamp,
    fetch: &Fetch<'_>,
) -> Result<Pending, Error> {
    let mut report = Report::default();
    let Some(first) = views.first() else {
        return Err(Error::Config("a cargo upstream with no view".to_string()));
    };
    let popularity = views.iter().any(|view| view.popularity.is_some());
    refresh_names(online, first, popularity, now, fetch, &mut report).await?;
    // The fetch index and the name list are the upstream's (decision 38).
    let mut run = Run {
        index: online.fetch_index(&first.upstream)?,
        asked: BTreeSet::new(),
        entries: BTreeMap::new(),
        failed: BTreeMap::new(),
    };
    let mut closed = BTreeMap::new();
    // config.json first: it is part of every snapshot and cheap.
    let synced = fetch_metadata(
        fetch,
        &mut run,
        &format!("https://{CARGO_INDEX_HOST}/{CONFIG_FILE}"),
        &mut report,
    )
    .await;
    if synced.is_ok() {
        for view in views {
            match sync_view(online, view, fetch, &mut run, &mut report).await {
                Ok(wants) => {
                    closed.insert(view.id.clone(), wants);
                }
                Err(error) => report.failed.push(error.to_string()),
            }
        }
    }
    online.save_fetch_index(&first.upstream, &run.index)?;
    synced.map(|()| Pending {
        upstream: first.upstream.clone(),
        run,
        report,
        closed,
    })
}

/// A `cargo` upstream between the phases (B23): its run, and the `.crate`
/// files of each view whose closure is complete.
struct Pending {
    /// The upstream id.
    upstream: String,
    /// What the views share.
    run: Run,
    /// The report so far.
    report: Report,
    /// The `.crate` files of each view, by id.
    closed: BTreeMap<String, Vec<Want>>,
}

impl Pending {
    /// The `.crate` files the views still need that the store lacks, each
    /// counted once: the index gives no size, so only their number is
    /// known.
    ///
    /// # Errors
    /// Returns [`Error::Upstream`] when a checksum is not a SHA-256, or
    /// [`Error::Store`] when the store cannot be read.
    pub fn missing(&self, online: &Online) -> Result<u64, Error> {
        let mut missing = BTreeSet::new();
        for want in self.closed.values().flatten() {
            let hash = Hash::from_hex(&want.cksum)
                .map_err(|error| Error::upstream(&want.url, format!("cksum: {error}")))?;
            if online.store.size(&hash)?.is_none() {
                missing.insert(hash);
            }
        }
        Ok(u64::try_from(missing.len()).unwrap_or(u64::MAX))
    }

    /// The data phase of the view `id` (B23): its `.crate` files, each
    /// asked once for all the views and not at all when the store holds its
    /// `cksum`; then its selection, saved. A file that fails fails this
    /// view only, which keeps its previous selection: a `404` on a listed
    /// version says upstream moved since its index file was read.
    ///
    /// # Errors
    /// Returns an error when the fetch index cannot be
    /// written. A view that fails is in the report instead.
    async fn data(&mut self, online: &Online, id: &str, fetch: &Fetch<'_>) -> Result<(), Error> {
        let Some(wants) = self.closed.remove(id) else {
            return Ok(());
        };
        let before = self.report.selected;
        let outcome = fetch_crates(online, &wants, fetch, &mut self.run, &mut self.report)
            .await
            .and_then(|mut selected| save_selection(online, id, &mut selected));
        match outcome {
            Ok(()) => self.report.notes.push(format!(
                "{id}: {} versions selected",
                self.report.selected - before
            )),
            Err(error) => self
                .report
                .failed
                .push(format!("{id}: {error}; its previous selection stays")),
        }
        online.save_fetch_index(&self.upstream, &self.run.index)
    }

    /// The report, once every view had its data phase.
    #[must_use]
    pub fn finish(self) -> Report {
        self.report
    }
}

/// The [`UpstreamSync`] of a `cargo` upstream and its views (R59).
pub(crate) struct Adapter<'a> {
    /// Its views, in configuration order.
    views: Vec<&'a CargoRepository>,
    /// What the metadata phase left for the data phase.
    pending: Option<Pending>,
}

impl<'a> Adapter<'a> {
    /// The adapter of the upstream whose views are `views`.
    pub(crate) fn new(views: Vec<&'a CargoRepository>) -> Self {
        Self {
            views,
            pending: None,
        }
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
            self.pending = Some(metadata(online, &self.views, now, fetch).await?);
            Ok(())
        })
    }

    fn missing(&self, online: &Online) -> Result<Missing, Error> {
        Ok(Missing {
            bytes: 0,
            unknown: match &self.pending {
                Some(pending) => pending.missing(online)?,
                None => 0,
            },
        })
    }

    fn data<'a>(
        &'a mut self,
        online: &'a Online,
        fetch: &'a Fetch<'a>,
        view: &'a str,
    ) -> Local<'a, Result<(), Error>> {
        Box::pin(async move {
            match &mut self.pending {
                Some(pending) => pending.data(online, view, fetch).await,
                None => Ok(()),
            }
        })
    }

    fn finish(self: Box<Self>, report: &mut SyncReport) {
        let (Some(pending), Some(first)) = (self.pending, self.views.first()) else {
            return;
        };
        let cargo = pending.finish();
        report.fetched += cargo.index_files + cargo.crates;
        report.unchanged += cargo.unchanged;
        report
            .notes
            .push(format!("upstream {}: {}", first.upstream, cargo.summary()));
        report.failed.extend(cargo.failed);
        report.notes.extend(cargo.notes);
    }

    fn plan(&self, online: &Online, view: &str) -> Result<crate::release::Built, Error> {
        let repository = self
            .views
            .iter()
            .find(|repository| repository.id == view)
            .ok_or_else(|| Error::Config(format!("{view}: not a cargo view")))?;
        plan(online, repository)
    }
}

/// A `.crate` file a view needs: its version and where it is.
#[derive(Clone)]
pub(crate) struct Want {
    /// The crate name.
    name: String,
    /// The exact version.
    version: String,
    /// The index `cksum`.
    cksum: String,
    /// The download URL.
    url: String,
}

/// What the views of one upstream share in one sync.
struct Run {
    /// The upstream's fetch index.
    index: FetchIndex,
    /// The URLs asked so far in this sync: each is asked once.
    asked: BTreeSet<String>,
    /// Each index file read, parsed.
    entries: BTreeMap<String, Vec<CrateEntry>>,
    /// Why each URL asked ahead failed (B25), for the view that reads it.
    failed: BTreeMap<String, FetchFailure>,
}

/// The closure of one view of the upstream, and the `.crate` files it
/// needs.
async fn sync_view(
    online: &Online,
    repository: &CargoRepository,
    fetch: &Fetch<'_>,
    run: &mut Run,
    report: &mut Report,
) -> Result<Vec<Want>, Error> {
    let requested = mandatory(online, repository)?;

    // The index files, to a fixed point over the requirements the
    // selection reaches. `wanted` keeps every (crate, requirement, whether
    // to follow its dependencies) still to visit, and `followed` the ones
    // visited: two requirements on one crate can resolve to different
    // versions, whose dependencies both count. A lockfile entry is visited
    // for its index file only. `entries` holds the view's index files, from
    // the run, which fetches each once for all the views: the view's
    // registry is its own closure, whatever the other views read.
    let mut entries: BTreeMap<String, Vec<CrateEntry>> = BTreeMap::new();
    let mut followed: BTreeSet<(String, String, bool)> = BTreeSet::new();
    let mut wanted: Vec<(String, String, bool)> = requested
        .locked
        .iter()
        .map(|dep| (dep.name.clone(), dep.req_text(), false))
        .chain(
            requested
                .pins
                .iter()
                .map(|dep| (dep.name.clone(), dep.req_text(), true)),
        )
        .collect();
    // A round at a time: the index files the round names are asked at once
    // (B25), then the round is followed, which names the next.
    while !wanted.is_empty() {
        prefetch(fetch, run, &wanted, report).await;
        let round = std::mem::take(&mut wanted);
        for (name, req, follow) in round.into_iter().rev() {
            follow_one(
                repository,
                online,
                fetch,
                run,
                report,
                (&mut entries, &mut followed, &mut wanted),
                (name, req, follow),
            )
            .await?;
        }
    }
    select(repository, &requested, &entries, report)
}

/// The state of one view's closure: its index files, the requirements
/// followed, and those still to visit.
type Closure<'a> = (
    &'a mut BTreeMap<String, Vec<CrateEntry>>,
    &'a mut BTreeSet<(String, String, bool)>,
    &'a mut Vec<(String, String, bool)>,
);

/// Ask the index files of the crates `wanted` names that the run has not
/// read, at once (B25).
async fn prefetch(
    fetch: &Fetch<'_>,
    run: &mut Run,
    wanted: &[(String, String, bool)],
    report: &mut Report,
) {
    let mut urls: Vec<String> = wanted
        .iter()
        .filter(|(name, _, _)| !run.entries.contains_key(name))
        .filter_map(|(name, _, _)| index_path(name).ok())
        .map(|layout| format!("https://{CARGO_INDEX_HOST}/{layout}"))
        .filter(|url| !run.asked.contains(url))
        .collect();
    urls.sort_unstable();
    urls.dedup();
    let jobs: Vec<UrlJob> = urls
        .into_iter()
        .map(|url| UrlJob {
            previous: run.index.get(&url).cloned(),
            url,
            expected: None,
        })
        .collect();
    let results = fetch.urls(&jobs).await;
    for (UrlJob { url, .. }, result) in jobs.into_iter().zip(results) {
        run.asked.insert(url.clone());
        match result {
            Ok(Some(entry)) => {
                run.index.insert(entry);
                report.index_files += 1;
            }
            Ok(None) => report.unchanged += 1,
            Err(failure) => {
                run.failed.insert(url, failure);
            }
        }
    }
}

/// Visit one requirement of the closure: read its crate's index file, and
/// when it is followed, want the dependencies of the version it resolves
/// to.
async fn follow_one(
    repository: &CargoRepository,
    online: &Online,
    fetch: &Fetch<'_>,
    run: &mut Run,
    report: &mut Report,
    (entries, followed, wanted): Closure<'_>,
    (name, req, follow): (String, String, bool),
) -> Result<(), Error> {
    if !is_valid_crate_name(&name) {
        report.failed.push(format!("{name:?} is not a crate name"));
        return Ok(());
    }
    if !followed.insert((name.clone(), req.clone(), follow)) {
        return Ok(());
    }
    if !entries.contains_key(&name) {
        if !run.entries.contains_key(&name) {
            let layout =
                index_path(&name).map_err(|error| Error::selection(&repository.id, error))?;
            let url = format!("https://{CARGO_INDEX_HOST}/{layout}");
            fetch_metadata(fetch, run, &url, report).await?;
            let text = stored(online, &run.index, &url)?;
            let parsed = parse_index_file(&text).map_err(|error| Error::upstream(&url, error))?;
            run.entries.insert(name.clone(), parsed);
        }
        entries.insert(name.clone(), run.entries[&name].clone());
    }
    // The dependencies of the version this requirement resolves to,
    // under the repository's own rules (drop and holds included).
    let parsed = &entries[&name];
    let req_parsed = Cargo::parse_req(&req).ok_or_else(|| {
        Error::selection(
            &repository.id,
            format!("{name}: {req:?} is not a Cargo requirement"),
        )
    })?;
    let hold = repository.hold.iter().find(|hold| hold.name == name);
    if !follow {
        return Ok(());
    }
    if let Some(entry) = resolve(parsed, &req_parsed, hold, &repository.drop) {
        for dep in &entry.deps {
            if dep.kind.as_deref() == Some("dev") && !repository.dev_deps {
                continue;
            }
            let target = dep.package.clone().unwrap_or_else(|| dep.name.clone());
            if !followed.contains(&(target.clone(), dep.req.clone(), true)) {
                wanted.push((target, dep.req.clone(), true));
            }
        }
    } else {
        // A note: the planner fails the sync if a pin or lockfile entry
        // is the one left without a version.
        report.notes.push(format!(
            "{name}: no version matches {}",
            Cargo::req_text(&req_parsed)
        ));
    }

    Ok(())
}

/// The closure of the mandatory entries, and the `.crate` file of every
/// selected version (A4, A5).
///
/// The holds restrict the registry and the drop list is expanded to
/// versions, exactly as the planner's input expects. An incomplete closure
/// is an error: nothing is saved, so `agm plan` never plans a snapshot that
/// cannot be applied.
fn select(
    repository: &CargoRepository,
    requested: &Requested,
    entries: &BTreeMap<String, Vec<CrateEntry>>,
    report: &mut Report,
) -> Result<Vec<Want>, Error> {
    let all: Vec<CrateEntry> = entries.values().flatten().cloned().collect();
    let mut registry = registry(&all, repository.dev_deps)
        .map_err(|error| Error::selection(&repository.id, error))?;
    for hold in &repository.hold {
        if !registry.restrict_to(hold) {
            report.failed.push(format!(
                "hold {} {} matches no version",
                hold.name,
                hold.req_text()
            ));
        }
    }
    let dropped = drop_versions(&registry, &repository.drop);
    // Lockfile entries, exactly: a yanked version too, as Cargo accepts it
    // from a lockfile. `drop` still wins, and says so.
    let mut versions: BTreeSet<PkgVer<Cargo>> = BTreeSet::new();
    let mut missing: Vec<String> = Vec::new();
    for dep in &requested.locked {
        match registry.resolve_mandatory(dep) {
            Some(info) if dropped.contains(&info.ver) => report.failed.push(format!(
                "dropped, not selected: {} {}",
                info.ver.name,
                info.ver.version_text()
            )),
            Some(info) => {
                versions.insert(info.ver.clone());
            }
            None => missing.push(format!("{} {}", dep.name, dep.req_text())),
        }
    }
    let outcome = run_plan(&PlanInput {
        registry,
        roots: Vec::new(),
        mandatory: requested.pins.clone(),
        previous: Vec::new(),
        drop: dropped,
        config: PlanConfig::default(),
        // Phase 2a records no ages: without a previous selection, a new
        // snapshot or not plans the same.
        new_snapshot: false,
    });
    // A pin or lockfile entry left out is fatal. An unresolvable dependency
    // deeper in a pin's closure is not: the planner left out the version
    // that needs it (often an old one, behind a yanked dependency) and its
    // dependents moved to another, so it is a note.
    missing.extend(
        requested
            .pins
            .iter()
            .filter(|dep| {
                !outcome
                    .selected
                    .keys()
                    .any(|ver| ver.name == dep.name && Cargo::req_matches(&dep.req, &ver.version))
            })
            .map(|dep| format!("{} {}", dep.name, dep.req_text())),
    );
    if !missing.is_empty() {
        // The report is not returned with the error, so the error names
        // what is missing and why: the first few, and how many in all.
        return Err(Error::selection(
            &repository.id,
            format!(
                "the closure is incomplete; nothing was saved.\n\
             Not selected ({}):\n  {}\nUnresolved ({}):\n  {}",
                missing.len(),
                first_few(&missing),
                outcome.unresolved.len(),
                first_few(&outcome.unresolved.iter().cloned().collect::<Vec<_>>()),
            ),
        ));
    }
    for unresolved in &outcome.unresolved {
        report.notes.push(format!(
            "{}: left out, unresolvable: {unresolved}",
            repository.id
        ));
    }
    for conflict in &outcome.conflicts {
        report
            .failed
            .push(format!("dropped, not selected: {conflict}"));
    }

    // One `.crate` file per selected version, for the data phase.
    base_url_host(&repository.base_url)
        .map_err(|error| Error::Config(format!("{}: {error}", repository.id)))?;
    versions.extend(outcome.selected.into_keys());
    let mut wants = Vec::with_capacity(versions.len());
    for ver in versions {
        let version = ver.version_text();
        wants.push(Want {
            cksum: checksum(entries, &ver.name, &version)?,
            url: crate_url(&ver.name, &version, &repository.base_url)
                .map_err(|error| Error::Config(format!("{}: {error}", repository.id)))?,
            name: ver.name,
            version,
        });
    }
    Ok(wants)
}

/// One `.crate` file per selected version, checked against its cksum:
/// those the store lacks asked at once, as one batch (R66), each once per
/// sync.
async fn fetch_crates(
    online: &Online,
    wants: &[Want],
    fetch: &Fetch<'_>,
    run: &mut Run,
    report: &mut Report,
) -> Result<Vec<Selected>, Error> {
    let mut jobs = Vec::new();
    for Want { url, cksum, .. } in wants {
        let known = in_store(online, &mut run.index, url, cksum)?;
        if !run.asked.insert(url.clone()) {
            continue;
        }
        if known {
            report.known += 1;
        } else {
            // Checked on arrival (R68): a body that is not the `cksum` is
            // never stored, and fails the view as a `404` does.
            let expected = Hash::from_hex(cksum)
                .map_err(|error| Error::upstream(url, format!("cksum: {error}")))?;
            jobs.push(UrlJob {
                url: url.clone(),
                previous: run.index.get(url).cloned(),
                expected: Some(expected),
            });
        }
    }
    let mut failed = None;
    for (job, result) in jobs.iter().zip(fetch.urls(&jobs).await) {
        match result {
            Ok(Some(entry)) => {
                run.index.insert(entry);
                report.crates += 1;
            }
            Ok(None) => report.unchanged += 1,
            Err(failure) => {
                failed.get_or_insert_with(|| data_failure(&job.url, failure));
            }
        }
    }
    // A file that fails fails the view: the first, in the order of the
    // wants.
    if let Some(error) = failed {
        return Err(error);
    }
    let mut selected = Vec::new();
    for Want {
        name,
        version,
        cksum,
        url,
    } in wants
    {
        report.selected += 1;
        let entry = run
            .index
            .get(url)
            .ok_or_else(|| Error::state(url.as_str(), "not in the fetch index after its fetch"))?;
        if entry.sha256.to_hex() != *cksum {
            report
                .failed
                .push(format!("{url}: its SHA-256 is not the index cksum {cksum}"));
            continue;
        }
        selected.push(Selected {
            name: name.clone(),
            version: version.clone(),
            cksum: cksum.clone(),
        });
    }
    Ok(selected)
}

/// The first 20 lines of `lines`, one per line, and how many more.
fn first_few(lines: &[String]) -> String {
    const SHOWN: usize = 20;
    let mut text = lines
        .iter()
        .take(SHOWN)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n  ");
    if lines.len() > SHOWN {
        let _ = write!(text, "\n  … and {} more", lines.len() - SHOWN);
    }
    text
}

/// Plan the next snapshot of a `cargo` repository from its selection
/// (A6, protocol §3.3).
///
/// The files are the ones `plan_snapshot` gives for the selected versions:
/// `index.crates.io/config.json`, one raw index file per crate, the
/// `.agm-names` leaf, and the `.crate` file of every selected version under
/// `static.crates.io`. Their blobs are the ones `agm sync` fetched, so their
/// hashes and sizes come from the fetch index; a file the sync did not
/// fetch is an error rather than a missing leaf.
///
/// The upstream point is the hash of the selection document: the snapshot
/// says exactly which selection it is of, and two runs over the same store
/// give the same root (A6's determinism test).
///
/// # Errors
/// Returns [`Error::Plan`] when the selection does not make a snapshot or
/// names a file not fetched yet, or an error reading the selection, the
/// fetch index or the store.
pub(crate) fn plan(
    online: &Online,
    repository: &CargoRepository,
) -> Result<crate::release::Built, Error> {
    use crate::release::{Built, Planned};
    let Some((_text, selected)) = read_selection(online, &repository.id)? else {
        return Ok(Built::Skip(format!(
            "{}: nothing synced yet; run `agm sync`",
            repository.id
        )));
    };
    if selected.is_empty() {
        return Ok(Built::Skip(format!(
            "{}: the selection is empty; nothing to plan",
            repository.id
        )));
    }
    let entries: Vec<CrateEntry> = selected
        .iter()
        .map(|selected| CrateEntry {
            name: selected.name.clone(),
            version: selected.version.clone(),
            checksum: selected.cksum.clone(),
            yanked: false,
            deps: Vec::new(),
        })
        .collect();
    let pinned: BTreeSet<(String, String)> = selected
        .iter()
        .map(|selected| (selected.name.clone(), selected.version.clone()))
        .collect();
    let planned = agm_src_cargo::plan_snapshot(&entries, &pinned, &repository.base_url)
        .map_err(|error| Error::plan(&repository.id, error))?;
    let index = online.fetch_index(&repository.upstream)?;
    // The name list of the db dump, when one has been read (A7); otherwise
    // the plan's own list, the crates the index files know.
    let names = names_state(online, &repository.upstream)?;
    let mut files = Vec::with_capacity(planned.files.len());
    for file in &planned.files {
        let (hash, size) = if file.path.ends_with(".agm-names") {
            if let Some(state) = &names {
                let hash = Hash::from_hex(&state.sha256)
                    .map_err(|_| Error::state(file.path.as_str(), "not a hash"))?;
                (hash, state.size)
            } else {
                // The name list is built here, so its hash and size are
                // known — and it has to be in the store, or the snapshot
                // would name a leaf that is not there.
                let bytes = agm_src_cargo::names_bytes(&planned.names);
                let hash = Hash::of(&bytes);
                online.store.insert(&hash, &bytes)?;
                (hash, u64::try_from(bytes.len()).unwrap_or(u64::MAX))
            }
        } else {
            let url = format!("https://{}", file.path);
            let entry = index.get(&url).ok_or_else(|| {
                Error::plan(
                    &repository.id,
                    format!(
                        "{}: not fetched yet; run `agm sync` before `agm plan`",
                        file.path
                    ),
                )
            })?;
            if let Some(planned) = &file.sha256
                && *planned != entry.sha256.to_hex()
            {
                return Err(Error::plan(
                    &repository.id,
                    format!("{}: the fetched blob is not the planned one", file.path),
                ));
            }
            (entry.sha256, entry.size)
        };
        files.push(agm_core::build::SnapshotFile {
            path: file.path.clone(),
            hash,
            size,
        });
    }
    Ok(Built::Go(Planned {
        upstream_point: upstream_point(&files),
        files,
        note: match &names {
            Some(state) => format!(
                " ({} crates, {} names from the db dump)",
                selected.len(),
                state.crates
            ),
            None => format!(" ({} crates, names from the index files)", selected.len()),
        },
        kind: agm_core::root::Kind::Cargo,
        // A view names its upstream (decision 38); a repository that is
        // its own upstream keeps `snapshot/1`.
        view: (repository.upstream != repository.id).then(|| agm_core::root::View {
            upstream: repository.upstream.clone(),
            suites: Vec::new(),
        }),
    }))
}

/// The upstream point of a cargo snapshot: the hash of its file list.
///
/// A selection names versions; the files say exactly which bytes, index
/// files included, so a root that names this point names the upstream state
/// it mirrors (DESIGN §3.2). The selection's own hash would not change when
/// an index file gains a version.
fn upstream_point(files: &[agm_core::build::SnapshotFile]) -> String {
    let mut text = String::new();
    for file in files {
        text.push_str(&file.path);
        text.push('\u{0}');
        text.push_str(&file.hash.to_hex());
        text.push('\n');
    }
    Hash::of(text.as_bytes()).to_hex()
}

/// The selection document of `repository`, with its text.
///
/// Strict like every document: the format tag, the repository and one
/// object per crate, with `name`, `version` and `cksum`.
fn read_selection(
    online: &Online,
    repository: &str,
) -> Result<Option<(String, Vec<Selected>)>, Error> {
    let path = online.selection_path(repository);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::io(format!("reading {}", path.display()), error)),
    };
    let value = cjson::from_cjson(&text)
        .map_err(|error| Error::state(path.display().to_string(), error))?;
    let object = value
        .as_object()
        .ok_or_else(|| Error::state(path.display().to_string(), "not a selection"))?;
    for key in object.keys() {
        if !["agm", "repository", "crates"].contains(&key.as_str()) {
            return Err(Error::state(
                path.display().to_string(),
                format!("unknown field {key:?}"),
            ));
        }
    }
    let string = |field: &str| -> Result<String, Error> {
        object
            .get(field)
            .and_then(serde_json::Value::as_str)
            .map(ToString::to_string)
            .ok_or_else(|| Error::state(path.display().to_string(), format!("{field} is missing")))
    };
    if string("agm")? != SELECTION_FORMAT {
        return Err(Error::state(
            path.display().to_string(),
            format!("not a {SELECTION_FORMAT}"),
        ));
    }
    if string("repository")? != repository {
        return Err(Error::state(
            path.display().to_string(),
            "the selection of another repository",
        ));
    }
    let crates = object
        .get("crates")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| Error::state(path.display().to_string(), "crates is missing"))?;
    let mut selected = Vec::with_capacity(crates.len());
    for (index, entry) in crates.iter().enumerate() {
        let object = entry.as_object().ok_or_else(|| {
            Error::state(
                path.display().to_string(),
                format!("crates[{index}] is not an object"),
            )
        })?;
        for key in object.keys() {
            if !["name", "version", "cksum"].contains(&key.as_str()) {
                return Err(Error::state(
                    path.display().to_string(),
                    format!("crates[{index}] has an unknown field {key:?}"),
                ));
            }
        }
        let field = |name: &str| -> Result<String, Error> {
            object
                .get(name)
                .and_then(serde_json::Value::as_str)
                .map(ToString::to_string)
                .ok_or_else(|| {
                    Error::state(
                        path.display().to_string(),
                        format!("crates[{index}].{name} is missing"),
                    )
                })
        };
        selected.push(Selected {
            name: field("name")?,
            version: field("version")?,
            cksum: field("cksum")?,
        });
    }
    Ok(Some((text, selected)))
}

/// Whether the `.crate` file at `url` is in the store under its index
/// `cksum` (B19): then it is not asked, and the fetch index gets an entry
/// for it if it had none, for `agm plan`.
fn in_store(
    online: &Online,
    index: &mut FetchIndex,
    url: &str,
    cksum: &str,
) -> Result<bool, Error> {
    let hash =
        Hash::from_hex(cksum).map_err(|error| Error::upstream(url, format!("cksum: {error}")))?;
    let Some(size) = online.store.size(&hash)? else {
        return Ok(false);
    };
    if index.get(url).is_none_or(|entry| entry.sha256 != hash) {
        index.insert(agm_src_http::IndexEntry {
            url: url.to_string(),
            etag: None,
            last_modified: None,
            sha256: hash,
            size,
        });
    }
    Ok(true)
}

/// Fetch `url` through the fetch path, once per sync, and count it in the
/// report.
async fn fetch_metadata(
    fetch: &Fetch<'_>,
    run: &mut Run,
    url: &str,
    report: &mut Report,
) -> Result<(), Error> {
    if !run.asked.insert(url.to_string()) {
        return match run.failed.get(url) {
            Some(failure) => Err(Error::Fetch(failure.clone())),
            None => Ok(()),
        };
    }
    let previous = run.index.get(url).cloned();
    let changed = fetch.url(previous.as_ref(), url).await?;
    match changed {
        Some(entry) => {
            run.index.insert(entry);
            if url.starts_with("https://index.crates.io/") {
                report.index_files += 1;
            } else {
                report.crates += 1;
            }
        }
        None => report.unchanged += 1,
    }
    Ok(())
}

/// Why the data file `url` failed (B23): a `404` says that upstream moved
/// since the metadata phase read the index file that lists it.
fn data_failure(url: &str, failure: FetchFailure) -> Error {
    match failure {
        FetchFailure {
            status: Some(404), ..
        } => Error::Fetch(FetchFailure {
            url: url.to_string(),
            status: Some(404),
            message: format!("{url}: 404 Not Found: upstream moved since its index file was read"),
        }),
        failure => Error::Fetch(FetchFailure {
            message: format!("{url}: {}", failure.message),
            ..failure
        }),
    }
}

/// The text of the blob the fetch index holds for `url`.
fn stored(online: &Online, index: &FetchIndex, url: &str) -> Result<String, Error> {
    let entry = index
        .get(url)
        .ok_or_else(|| Error::state(url, "not in the fetch index"))?;
    let bytes = online
        .store
        .get(&entry.sha256)?
        .ok_or_else(|| Error::state(url, "its blob is not in the store"))?;
    String::from_utf8(bytes).map_err(|_| Error::upstream(url, "not UTF-8"))
}

/// The version a requirement resolves to: the newest match that is not
/// yanked, not dropped, and allowed by the repository's hold, if it has
/// one.
///
/// The sync follows exactly what the planner will select, so it fetches
/// exactly the closure (A5).
fn resolve<'a>(
    entries: &'a [CrateEntry],
    req: &<Cargo as Ecosystem>::Req,
    hold: Option<&Dep<Cargo>>,
    drop: &[String],
) -> Option<&'a CrateEntry> {
    entries
        .iter()
        .filter(|entry| !entry.yanked)
        .filter(|entry| !drop.iter().any(|name| name == &entry.name))
        .filter(|entry| {
            Cargo::parse_version(&entry.version)
                .is_some_and(|version| Cargo::req_matches(req, &version))
        })
        .filter(|entry| {
            hold.is_none_or(|hold| {
                Cargo::parse_version(&entry.version)
                    .is_some_and(|version| Cargo::req_matches(&hold.req, &version))
            })
        })
        .filter_map(|entry| Cargo::parse_version(&entry.version).map(|version| (version, entry)))
        .max_by(|left, right| left.0.cmp(&right.0))
        .map(|(_, entry)| entry)
}

/// The checksum the index gives `name` at `version`.
fn checksum(
    entries: &BTreeMap<String, Vec<CrateEntry>>,
    name: &str,
    version: &str,
) -> Result<String, Error> {
    entries
        .get(name)
        .and_then(|versions| versions.iter().find(|entry| entry.version == version))
        .map(|entry| entry.checksum.clone())
        .ok_or_else(|| {
            Error::state(
                format!("{name} {version}"),
                "not in an index file the sync read",
            )
        })
}

/// The pins and lockfile entries of a repository (A2, A3).
fn mandatory(online: &Online, repository: &CargoRepository) -> Result<Requested, Error> {
    let mut locked = Vec::new();
    for pattern in &repository.lockfiles {
        for path in expand(&online.dir, pattern)? {
            let text = fs::read_to_string(&path)
                .map_err(|error| Error::io(format!("reading {}", path.display()), error))?;
            let lockfile = parse_lockfile(&text)
                .map_err(|error| Error::state(path.display().to_string(), error))?;
            locked.extend(
                lockfile_deps(&lockfile)
                    .map_err(|error| Error::state(path.display().to_string(), error))?,
            );
        }
    }
    Ok(Requested {
        pins: repository.pins.clone(),
        locked,
    })
}

/// What a repository asks for (DESIGN §7.3): pins, each with its closure,
/// and lockfile entries, each exactly as named. A lockfile is already
/// Cargo's resolution of its project, on every target and with the
/// features it enables, so its entries need no closure of their own.
struct Requested {
    /// `name@requirement` pins, closed over all their dependencies.
    pins: Vec<Dep<Cargo>>,
    /// Lockfile entries, `=version` each, taken alone.
    locked: Vec<Dep<Cargo>>,
}

/// The files below `dir` that `pattern` matches, sorted.
///
/// Only the directory before the pattern's first wildcard is walked, so
/// `inputs/**/Cargo.lock` never looks at the store. The walk is bounded:
/// [`MAX_DEPTH`] levels and [`MAX_FILES`] files.
fn expand(dir: &Path, pattern: &str) -> Result<Vec<PathBuf>, Error> {
    // The directory before the pattern's first wildcard: `inputs` for
    // `inputs/**/Cargo.lock`, the online directory for `Cargo.lock` or
    // `*/Cargo.lock`. The walk never enters the store that way.
    let mut base = dir.to_path_buf();
    let mut segments = pattern.split('/').peekable();
    while let Some(segment) = segments.next() {
        if segment.contains(['*', '?', '[']) || segments.peek().is_none() {
            break;
        }
        base.push(segment);
    }
    if !base.is_dir() {
        // A glob that names no directory matches nothing yet: the operator
        // may add the lockfiles later.
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    let mut stack = vec![(base, 0usize)];
    let mut considered = 0usize;
    while let Some((directory, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            return Err(Error::Config(format!(
                "{}: a lockfiles glob goes deeper than {MAX_DEPTH} directories",
                directory.display()
            )));
        }
        let entries = fs::read_dir(&directory)
            .map_err(|error| Error::io(format!("reading {}", directory.display()), error))?;
        for entry in entries {
            let entry = entry
                .map_err(|error| Error::io(format!("reading {}", directory.display()), error))?;
            considered += 1;
            if considered > MAX_FILES {
                return Err(Error::Config(format!(
                    "{}: a lockfiles glob considers more than {MAX_FILES} files",
                    directory.display()
                )));
            }
            let kind = entry
                .file_type()
                .map_err(|error| Error::io(format!("reading {}", entry.path().display()), error))?;
            if kind.is_dir() {
                stack.push((entry.path(), depth + 1));
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            let relative = entry
                .path()
                .strip_prefix(dir)
                .map_err(|_| Error::Config("a path outside the online directory".to_string()))?
                .to_string_lossy()
                .into_owned();
            if crate::glob::matches(pattern, &relative) {
                found.push(entry.path());
            }
        }
    }
    found.sort();
    Ok(found)
}

/// The recorded names document of a repository.
#[derive(Clone, Debug, PartialEq, Eq)]
struct NamesState {
    /// The SHA-256 of the name list blob.
    sha256: String,
    /// Its size in bytes.
    size: u64,
    /// How many names it holds.
    crates: u64,
    /// When it was read, as RFC 3339 UTC.
    read_at: String,
    /// The popularity list read with it, when a view needed one (E5).
    popularity: Option<PopularityState>,
}

/// The popularity list of the dump, as the names document records it
/// (`cargo-popularity/1`, E1, E5).
#[derive(Clone, Debug, PartialEq, Eq)]
struct PopularityState {
    /// The SHA-256 of its blob in the online store.
    sha256: String,
    /// Its size in bytes.
    size: u64,
    /// How many versions the dump lists that the list leaves out, because
    /// their text cannot be a `.crate` URL's segment.
    left_out: u64,
}

/// Read the crates.io database dump for the name list, when it is due,
/// and for the popularity list when a view has popularity roots (E5).
///
/// The dump is fetched at most once per `names_refresh` (`agm sync` passes
/// the time), and at once when a view needs the popularity list and the
/// last read did not keep one. It is streamed straight into
/// [`crate::db_dump::read`]: only the names, and the popularity list when
/// asked, are kept, as blobs, and the dump itself is never written to
/// disk. A dump that cannot be fetched is a note, not a failure — the plan
/// then names the crates the index files do (A7). A dump that fetches but
/// does not parse is a failure: the upstream is broken.
async fn refresh_names(
    online: &Online,
    repository: &CargoRepository,
    popularity: bool,
    now: jiff::Timestamp,
    fetch: &Fetch<'_>,
    report: &mut Report,
) -> Result<(), Error> {
    if let Some(state) = names_state(online, &repository.upstream)?
        && (!popularity || state.popularity.is_some())
    {
        let refresh = repository.names_refresh.0;
        let read_at: jiff::Timestamp = state
            .read_at
            .parse()
            .map_err(|error| Error::state(&repository.id, format!("names read_at: {error}")))?;
        if crate::config::after(read_at, refresh).is_ok_and(|next| now < next) {
            return Ok(());
        }
    }
    let spec = FetchSpec {
        url: crate::db_dump::DUMP_URL.to_string(),
        etag: None,
        last_modified: None,
        expected_sha256: None,
        range_from: 0,
        if_range: None,
    };
    let (headers, body) = match fetch.get(&spec).await {
        Ok(response) => response,
        Err(error) => {
            report.notes.push(format!(
                "{}: {error}; the names come from the index files",
                crate::db_dump::DUMP_URL
            ));
            return Ok(());
        }
    };
    if headers.status != 200 {
        report.notes.push(format!(
            "{}: status {}; the names come from the index files",
            crate::db_dump::DUMP_URL,
            headers.status
        ));
        return Ok(());
    }
    let dump = crate::db_dump::read_body(body, popularity)
        .await
        .map_err(|error| Error::upstream(crate::db_dump::DUMP_URL, error))?;
    let names = dump.names;
    let crates = names.len();
    let popularity = match &dump.popularity {
        Some(list) => {
            let bytes = list
                .to_bytes()
                .map_err(|error| Error::upstream(crate::db_dump::DUMP_URL, error))?;
            let hash = Hash::of(&bytes);
            online.store.insert(&hash, &bytes)?;
            let left_out = u64::try_from(dump.left_out).unwrap_or(u64::MAX);
            report.notes.push(format!(
                "{}: popularity of {} crates from the db dump; {left_out} versions left out, \
                 their text cannot be in a .crate URL",
                repository.id,
                list.crates.len()
            ));
            Some(PopularityState {
                sha256: hash.to_hex(),
                size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                left_out,
            })
        }
        None => None,
    };
    let bytes = agm_src_cargo::names_bytes(&names);
    let hash = Hash::of(&bytes);
    online.store.insert(&hash, &bytes)?;
    save_names_state(
        online,
        &NamesState {
            sha256: hash.to_hex(),
            size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            crates: u64::try_from(crates).unwrap_or(u64::MAX),
            read_at: now.to_string(),
            popularity,
        },
        &repository.upstream,
    )?;
    report.names = true;
    report.notes.push(format!(
        "{}: {crates} names from the db dump",
        repository.id
    ));
    Ok(())
}

/// The names document of `repository`, when the dump has been read.
fn names_state(online: &Online, repository: &str) -> Result<Option<NamesState>, Error> {
    let path = online.names_path(repository);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::io(format!("reading {}", path.display()), error)),
    };
    let value = cjson::from_cjson(&text)
        .map_err(|error| Error::state(path.display().to_string(), error))?;
    let object = value
        .as_object()
        .ok_or_else(|| Error::state(path.display().to_string(), "not a names document"))?;
    for key in object.keys() {
        if ![
            "agm",
            "repository",
            "sha256",
            "size",
            "crates",
            "read_at",
            "popularity",
        ]
        .contains(&key.as_str())
        {
            return Err(Error::state(
                path.display().to_string(),
                format!("unknown field {key:?}"),
            ));
        }
    }
    let string = |field: &str| -> Result<String, Error> {
        object
            .get(field)
            .and_then(serde_json::Value::as_str)
            .map(ToString::to_string)
            .ok_or_else(|| Error::state(path.display().to_string(), format!("{field} is missing")))
    };
    let integer = |field: &str| -> Result<u64, Error> {
        object
            .get(field)
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| Error::state(path.display().to_string(), format!("{field} is missing")))
    };
    if string("agm")? != NAMES_FORMAT {
        return Err(Error::state(
            path.display().to_string(),
            format!("not a {NAMES_FORMAT}"),
        ));
    }
    if string("repository")? != repository {
        return Err(Error::state(
            path.display().to_string(),
            "the names of another repository",
        ));
    }
    let popularity = match object.get("popularity") {
        None => None,
        Some(value) => Some(popularity_state(value).map_err(|error| {
            Error::state(path.display().to_string(), format!("popularity: {error}"))
        })?),
    };
    Ok(Some(NamesState {
        sha256: string("sha256")?,
        size: integer("size")?,
        crates: integer("crates")?,
        read_at: string("read_at")?,
        popularity,
    }))
}

/// The `popularity` object of a names document, strictly.
fn popularity_state(value: &serde_json::Value) -> Result<PopularityState, String> {
    let object = value.as_object().ok_or("not an object")?;
    if let Some(key) = object
        .keys()
        .find(|key| !["sha256", "size", "left_out"].contains(&key.as_str()))
    {
        return Err(format!("unknown field {key:?}"));
    }
    let integer = |field: &str| {
        object
            .get(field)
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| format!("{field} is missing"))
    };
    let sha256 = object
        .get("sha256")
        .and_then(serde_json::Value::as_str)
        .ok_or("sha256 is missing")?;
    Hash::from_hex(sha256).map_err(|_| "sha256 is not a hash".to_string())?;
    Ok(PopularityState {
        sha256: sha256.to_string(),
        size: integer("size")?,
        left_out: integer("left_out")?,
    })
}

/// The blobs the names document of `upstream` names: the name list and
/// the popularity list. No snapshot holds the popularity list, so the
/// online GC keeps them from here (E5).
///
/// # Errors
/// Returns an error when the names document cannot be read.
pub(crate) fn names_blobs(online: &Online, upstream: &str) -> Result<Vec<Hash>, Error> {
    let Some(state) = names_state(online, upstream)? else {
        return Ok(Vec::new());
    };
    let path = online.names_path(upstream);
    let hash = |text: &str| {
        Hash::from_hex(text).map_err(|_| Error::state(path.display().to_string(), "not a hash"))
    };
    let mut blobs = vec![hash(&state.sha256)?];
    if let Some(popularity) = &state.popularity {
        blobs.push(hash(&popularity.sha256)?);
    }
    Ok(blobs)
}

/// Write the names document of `repository`.
fn save_names_state(online: &Online, state: &NamesState, repository: &str) -> Result<(), Error> {
    let mut object = serde_json::Map::new();
    object.insert(
        "agm".to_string(),
        serde_json::Value::String(NAMES_FORMAT.to_string()),
    );
    object.insert(
        "repository".to_string(),
        serde_json::Value::String(repository.to_string()),
    );
    object.insert(
        "sha256".to_string(),
        serde_json::Value::String(state.sha256.clone()),
    );
    object.insert("size".to_string(), serde_json::Value::from(state.size));
    object.insert("crates".to_string(), serde_json::Value::from(state.crates));
    object.insert(
        "read_at".to_string(),
        serde_json::Value::String(state.read_at.clone()),
    );
    if let Some(popularity) = &state.popularity {
        object.insert(
            "popularity".to_string(),
            serde_json::json!({
                "sha256": popularity.sha256,
                "size": popularity.size,
                "left_out": popularity.left_out,
            }),
        );
    }
    let text = cjson::to_cjson(&serde_json::Value::Object(object))
        .map_err(|error| Error::state(repository, error))?;
    let path = online.names_path(repository);
    agm_core::fsio::write_atomic(&path, text.as_bytes())
        .map_err(|error| Error::io(format!("writing {}", path.display()), error))
}

/// One selected version, as the selection document lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Selected {
    /// The crate name.
    pub name: String,
    /// The exact version.
    pub version: String,
    /// The index `cksum` of its `.crate` file.
    pub cksum: String,
}

/// The format tag of a selection document.
pub(crate) const SELECTION_FORMAT: &str = "cargo-selection/1";

/// Write the selection of `repository` for `agm plan` (A6).
///
/// The document is CJSON so it can be compared byte for byte: the
/// repository, then every selected version sorted by name and version. The
/// fetch index beside it has the blobs.
fn save_selection(
    online: &Online,
    repository: &str,
    selected: &mut [Selected],
) -> Result<(), Error> {
    selected.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then_with(|| left.version.cmp(&right.version))
    });
    let mut object = serde_json::Map::new();
    object.insert(
        "agm".to_string(),
        serde_json::Value::String(SELECTION_FORMAT.to_string()),
    );
    object.insert(
        "repository".to_string(),
        serde_json::Value::String(repository.to_string()),
    );
    object.insert(
        "crates".to_string(),
        serde_json::Value::Array(
            selected
                .iter()
                .map(|selected| {
                    let mut object = serde_json::Map::new();
                    object.insert(
                        "name".to_string(),
                        serde_json::Value::String(selected.name.clone()),
                    );
                    object.insert(
                        "version".to_string(),
                        serde_json::Value::String(selected.version.clone()),
                    );
                    object.insert(
                        "cksum".to_string(),
                        serde_json::Value::String(selected.cksum.clone()),
                    );
                    serde_json::Value::Object(object)
                })
                .collect(),
        ),
    );
    let text = cjson::to_cjson(&serde_json::Value::Object(object))
        .map_err(|error| Error::state(repository, error))?;
    let path = online.selection_path(repository);
    agm_core::fsio::write_atomic(&path, text.as_bytes())
        .map_err(|error| Error::io(format!("writing {}", path.display()), error))
}
