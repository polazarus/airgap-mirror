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
use agm_plan::{
    Cargo, Dep, Ecosystem, PkgVer, PlanConfig, PlanInput, PlanOutcome, PrevVer, Root,
    plan as run_plan,
};
use agm_src_cargo::popularity::Popularity;
use agm_src_cargo::{
    CrateEntry, base_url_host, crate_url, drop_versions, index_path, is_valid_crate_name,
    lockfile_deps, parse_index_file, parse_lockfile, registry,
};
use agm_src_http::{FetchIndex, FetchSpec, Fetcher};

use crate::config::{CargoRepository, PopularityView, Rank};
use crate::dir::Online;
use crate::error::{Error, FetchFailure};
use crate::kind::{Local, Missing, UpstreamSync};
use crate::record::CratesDump;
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
    session(online, engine, None, async |fetch| {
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
    let popularity = views
        .iter()
        .any(|view| view.popularity.is_some() || view.full);
    refresh_names(online, first, popularity, now, fetch, &mut report).await?;
    // The fetch index and the name list are the upstream's (decision 38).
    let mut run = Run {
        index: online.fetch_index(&first.upstream),
        asked: BTreeSet::new(),
        entries: BTreeMap::new(),
        failed: BTreeMap::new(),
    };
    let mut closed = BTreeMap::new();
    // config.json first: it is part of every snapshot and cheap.
    let mut synced = fetch_metadata(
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
                Err(error) if error.is_local() => {
                    synced = Err(error);
                    break;
                }
                Err(error) => report.failed.push(error.to_string()),
            }
        }
    }
    online.save_fetch_index(&mut run.index)?;
    synced.map(|()| Pending {
        run,
        report,
        closed,
    })
}

/// A `cargo` upstream between the phases (B23): its run, and the `.crate`
/// files of each view whose closure is complete.
struct Pending {
    /// What the views share.
    run: Run,
    /// The report so far.
    report: Report,
    /// The `.crate` files of each view, by id.
    closed: BTreeMap<String, Closed>,
}

/// What the metadata phase of a view leaves for its data phase.
pub(crate) struct Closed {
    /// The `.crate` files it needs.
    wants: Vec<Want>,
    /// The crates whose index files its closure read.
    index: Vec<String>,
    /// The view's base URL, where the `.crate` files are.
    base_url: String,
}

impl Pending {
    /// The `.crate` files the views still need that the store lacks, each
    /// counted once: their bytes when the popularity list gives their size
    /// (E7), and how many more whose size is not known, as the index gives
    /// none.
    ///
    /// # Errors
    /// Returns [`Error::Store`] when the store cannot be read.
    pub(crate) fn missing(&self, online: &Online) -> Result<Missing, Error> {
        let mut missing: BTreeMap<Hash, Option<u64>> = BTreeMap::new();
        for want in self.closed.values().flat_map(|closed| &closed.wants) {
            if !missing.contains_key(&want.cksum) && online.store.size(&want.cksum)?.is_none() {
                missing.insert(want.cksum, want.size);
            }
        }
        let mut total = Missing::default();
        for size in missing.into_values() {
            match size {
                Some(size) => total.bytes = total.bytes.saturating_add(size),
                None => total.unknown += 1,
            }
        }
        Ok(total)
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
        let Some(closed) = self.closed.remove(id) else {
            return Ok(());
        };
        let before = self.report.selected;
        let outcome = fetch_crates(online, &closed, fetch, &mut self.run, &mut self.report)
            .await
            .and_then(|mut selected| {
                drop(closed.wants);
                save_selection(online, id, &mut selected, &closed.index)
            });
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
        online.save_fetch_index(&mut self.run.index)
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
        match &self.pending {
            Some(pending) => pending.missing(online),
            None => Ok(Missing::default()),
        }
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

    fn explain(
        &self,
        online: &Online,
        view: &str,
        package: Option<&str>,
    ) -> Result<Option<String>, Error> {
        let repository = self
            .views
            .iter()
            .find(|repository| repository.id == view)
            .ok_or_else(|| Error::Config(format!("{view}: not a cargo view")))?;
        explain(online, repository, package).map(Some)
    }
}

/// The planner's report of a cargo view, or why `package` is in or out,
/// for the next plan (DESIGN §6, E6).
///
/// It plans again from what the last sync read: the index files its
/// selection names, from the store, the popularity list, the lockfiles and
/// the live snapshot's ages, so it is the sync's plan when nothing changed
/// in between. A full view's plan is its selection document's own (E7), not
/// a planner run.
///
/// # Errors
/// Returns an error when the selection, an index file, the popularity list
/// or the ages cannot be read, or the input cannot be built.
fn explain(
    online: &Online,
    repository: &CargoRepository,
    package: Option<&str>,
) -> Result<String, Error> {
    let Some(document) = read_selection(online, &repository.id)? else {
        return Ok("nothing synced yet; run `agm sync`\n".to_string());
    };
    if repository.full {
        return explain_full(online, repository, &document.selected, package);
    }
    let fetched = online.fetch_index(&repository.upstream);
    let mut entries = BTreeMap::new();
    for name in document.index {
        let layout = index_path(&name).map_err(|error| Error::selection(&repository.id, error))?;
        let url = format!("https://{CARGO_INDEX_HOST}/{layout}");
        let text = stored(online, &fetched, &url)?;
        let parsed = parse_index_file(&text).map_err(|error| Error::upstream(&url, error))?;
        entries.insert(name, parsed);
    }
    let requested = mandatory(online, repository)?;
    let previous = live_ages(online, repository)?;
    let list = match &repository.popularity {
        Some(_) => Some(popularity_list(online, repository)?),
        None => None,
    };
    let roots = match (&repository.popularity, &list) {
        (Some(view), Some(list)) => popular_roots(view, list),
        _ => Vec::new(),
    };
    let mut report = Report::default();
    let mut view = view_input(
        repository,
        &requested,
        &previous,
        (&roots, list.as_ref()),
        &entries,
        &mut report,
    )?;
    let (now, new) = both_plans(&mut view);
    // The plan `agm plan` would record: the one that ages nothing when its
    // files are the live snapshot's, the one that ages otherwise.
    let mut kept: BTreeSet<&PkgVer<Cargo>> = now.selected.keys().chain(&view.locked).collect();
    view.input.new_snapshot = false;
    for (ver, age) in &view.locked_before {
        if locked_stays(&view.input, ver, *age) {
            kept.insert(ver);
        }
    }
    if kept.is_empty() {
        return Ok("the selection is empty; nothing to plan\n".to_string());
    }
    let selected = kept
        .into_iter()
        .map(|ver| {
            let version = ver.version_text();
            Ok(Selected {
                cksum: checksum(&entries, &ver.name, &version)?,
                name: ver.name.clone(),
                version,
                ages: Ages::default(),
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let selected: Vec<&Selected> = selected.iter().collect();
    let unchanged = crate::release::is_live(
        online,
        "1970-01-01T00:00:00Z",
        &repository.id,
        plan_files(online, repository, &selected)?,
    )?;
    let (mut outcome, line, new_snapshot) = if unchanged {
        (now, "next plan: unchanged, nothing ages\n", false)
    } else {
        (new, "next plan: a new snapshot\n", true)
    };
    add_locked(&mut outcome, &mut view, new_snapshot);
    outcome.unresolved.extend(view.missing.iter().cloned());
    let text = match package {
        Some(package) => {
            agm_plan::explain::explain_with_locked(&view.input, &outcome, &view.locked, package)
        }
        None => agm_plan::explain::report(&view.input, &outcome),
    };
    Ok(format!("{line}{text}"))
}

/// Add the lockfile entries to a planner outcome: those a lockfile names
/// now at age 0, and those of the live snapshot it no longer names when
/// they stay by the sticky rule (decision 30, DESIGN §6.3).
fn add_locked(
    outcome: &mut agm_plan::PlanOutcome<Cargo>,
    view: &mut ViewInput,
    new_snapshot: bool,
) {
    view.input.new_snapshot = new_snapshot;
    for ver in &view.locked {
        outcome.selected.insert(ver.clone(), 0);
    }
    for (ver, age) in &view.locked_before {
        if locked_stays(&view.input, ver, *age) {
            outcome
                .selected
                .insert(ver.clone(), age.saturating_add(u32::from(new_snapshot)));
        }
    }
}

/// The report of a full cargo view (`mode = "full"`, E7): its selection is
/// every version upstream lists, less `drop`, so the plan is the selection
/// document's own and not a planner run (DESIGN §6).
fn explain_full(
    online: &Online,
    repository: &CargoRepository,
    selected: &[Selected],
    package: Option<&str>,
) -> Result<String, Error> {
    let with_age: Vec<&Selected> = selected
        .iter()
        .filter(|selected| selected.ages.new.is_some())
        .collect();
    if with_age.is_empty() {
        return Ok("the selection is empty; nothing to plan\n".to_string());
    }
    let as_is: Vec<&Selected> = selected
        .iter()
        .filter(|selected| selected.ages.now.is_some())
        .collect();
    let same = as_is.len() == with_age.len()
        && as_is
            .iter()
            .zip(&with_age)
            .all(|(left, right)| left.name == right.name && left.version == right.version);
    // `cargo::plan` builds the new plan when both name the same versions,
    // and the unaged plan otherwise, recording the new one only when the
    // unaged plan differs from the live snapshot.
    let first: &[&Selected] = if as_is.is_empty() || same {
        &with_age
    } else {
        &as_is
    };
    let unchanged = crate::release::is_live(
        online,
        "1970-01-01T00:00:00Z",
        &repository.id,
        plan_files(online, repository, first)?,
    )?;
    let active: &[&Selected] = if unchanged { first } else { &with_age };
    let uses_now = unchanged && !as_is.is_empty() && !same;
    let line = if unchanged {
        "next plan: unchanged, nothing ages\n"
    } else {
        "next plan: a new snapshot\n"
    };
    let list = popularity_list(online, repository)?;
    let size = |selected: &Selected| {
        popularity_size(&list, &selected.name, &selected.version).unwrap_or(0)
    };
    let text = match package {
        None => {
            let bytes: u64 = active.iter().map(|selected| size(selected)).sum();
            format!("selected: {} versions, {bytes} bytes\n", active.len())
        }
        Some(package) => {
            let mut lines: Vec<String> = Vec::new();
            let versions: Vec<&Selected> = active
                .iter()
                .copied()
                .filter(|selected| selected.name == package)
                .collect();
            if versions.is_empty() {
                lines.push(format!("{package}: not selected"));
                if repository.drop.iter().any(|name| name == package) {
                    lines.push(format!("dropped: {package}"));
                }
            } else {
                for selected in versions {
                    let ages = selected.ages;
                    let age = if uses_now {
                        ages.now.unwrap_or(0)
                    } else {
                        ages.new.unwrap_or(0)
                    };
                    lines.push(format!(
                        "{} {} (age {age}, {} bytes) - full",
                        selected.name,
                        selected.version,
                        size(selected)
                    ));
                }
            }
            format!("{}\n", lines.join("\n"))
        }
    };
    Ok(format!("{line}{text}"))
}

/// The size of `name` `version` in the popularity list, or `None` when the
/// dump did not list it (published after the dump).
fn popularity_size(list: &Popularity, name: &str, version: &str) -> Option<u64> {
    let at = list
        .crates
        .binary_search_by(|krate| krate.name.as_bytes().cmp(name.as_bytes()))
        .ok()?;
    let krate = &list.crates[at];
    let at = krate
        .versions
        .binary_search_by(|entry| entry.num.as_bytes().cmp(version.as_bytes()))
        .ok()?;
    Some(krate.versions[at].size)
}

/// A `.crate` file a view needs: its version, whose URL comes from the
/// view's base URL. A full view holds one per version upstream, so it is
/// kept small (E11): no URL, the `cksum` as a hash.
#[derive(Clone)]
pub(crate) struct Want {
    /// The crate name.
    name: String,
    /// The exact version.
    version: String,
    /// The index `cksum`.
    cksum: Hash,
    /// Its ages in the two plans (decision 40).
    ages: Ages,
    /// Its size, when the popularity list gives it (E7): the index does
    /// not.
    size: Option<u64>,
}

impl Want {
    /// Its download URL under `base_url`, checked when the want was made.
    fn url(&self, base_url: &str) -> Result<String, Error> {
        crate_url(&self.name, &self.version, base_url)
            .map_err(|error| Error::state(format!("{} {}", self.name, self.version), error))
    }
}

/// The index `cksum` of `name` `version` as a hash.
fn cksum_hash(name: &str, version: &str, cksum: &str) -> Result<Hash, Error> {
    Hash::from_hex(cksum)
        .map_err(|error| Error::upstream(format!("{name} {version}"), format!("cksum: {error}")))
}

/// The age of a selected version in each of the two plans of decision 40:
/// the one that makes no new snapshot and the one that does; `None` when
/// that plan leaves the version out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) struct Ages {
    /// Its age when no new snapshot is made.
    pub now: Option<u32>,
    /// Its age in a new snapshot.
    pub new: Option<u32>,
    /// Whether it is a lockfile entry, taken exactly, without a closure.
    pub locked: bool,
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
    failed: BTreeMap<String, Error>,
}

/// The closure of one view of the upstream, and the `.crate` files it
/// needs.
async fn sync_view(
    online: &Online,
    repository: &CargoRepository,
    fetch: &Fetch<'_>,
    run: &mut Run,
    report: &mut Report,
) -> Result<Closed, Error> {
    if repository.full {
        return full_view(online, repository, fetch, run, report).await;
    }
    let mut requested = mandatory(online, repository)?;
    // What a site wished for, first: pins of this run only (I11).
    let wished = wished(online, repository, fetch, run, report).await?;
    requested.pins.splice(0..0, wished);
    let previous = live_ages(online, repository)?;
    let list = match &repository.popularity {
        Some(_) => Some(popularity_list(online, repository)?),
        None => None,
    };
    let roots = match (&repository.popularity, &list) {
        (Some(view), Some(list)) => popular_roots(view, list),
        _ => Vec::new(),
    };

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
        // The live snapshot's versions, each exactly, with its closure
        // unless a lockfile named it (decision 40).
        .chain(previous.iter().map(|aged| {
            (
                aged.name.clone(),
                format!("={}", aged.version),
                !aged.locked,
            )
        }))
        // The roots' index files first: their policy picks the versions to
        // follow (DESIGN §6.1).
        .chain(
            roots
                .iter()
                .map(|(name, _)| (name.clone(), "*".to_string(), false)),
        )
        .collect();
    let mut seeded = false;
    loop {
        // A round at a time: the index files the round names are asked at
        // once (B25), then the round is followed, which names the next.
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
        if seeded {
            break;
        }
        seeded = true;
        for (name, version) in root_seeds(repository, &roots, list.as_ref(), &entries)? {
            wanted.push((name, format!("={version}"), true));
        }
    }
    let index: Vec<String> = entries.keys().cloned().collect();
    let wants = select(
        repository,
        &requested,
        &previous,
        (&roots, list.as_ref()),
        &entries,
        report,
    )?;
    Ok(Closed {
        wants,
        index,
        base_url: repository.base_url.clone(),
    })
}

/// Every version of every crate upstream lists, yanked ones included, less
/// the crates `drop` names (`mode = "full"`, decision 36, E7).
///
/// The crates are the popularity list's, which names every crate of the
/// dump and gives each version's size, so the data phase can be checked
/// against the free space before any `.crate` file is asked. A crate whose
/// index file cannot be fetched (deleted since the dump) is a note.
async fn full_view(
    online: &Online,
    repository: &CargoRepository,
    fetch: &Fetch<'_>,
    run: &mut Run,
    report: &mut Report,
) -> Result<Closed, Error> {
    let list = popularity_list(online, repository)?;
    let names: Vec<(String, String, bool)> = list
        .crates
        .iter()
        .filter(|krate| !repository.drop.contains(&krate.name))
        .map(|krate| (krate.name.clone(), "*".to_string(), false))
        .collect();
    prefetch(fetch, run, &names, report).await;
    base_url_host(&repository.base_url)
        .map_err(|error| Error::Config(format!("{}: {error}", repository.id)))?;
    let mut wants = Vec::new();
    let mut index = Vec::new();
    let mut unread = 0_usize;
    let mut no_url = 0_usize;
    for krate in &list.crates {
        if repository.drop.contains(&krate.name) {
            continue;
        }
        let url = format!(
            "https://{CARGO_INDEX_HOST}/{}",
            index_path(&krate.name).map_err(|error| Error::selection(&repository.id, error))?
        );
        if run.failed.contains_key(&url) {
            unread += 1;
            continue;
        }
        let text = stored(online, &run.index, &url)?;
        let entries = parse_index_file(&text).map_err(|error| Error::upstream(&url, error))?;
        for entry in &entries {
            let size = krate
                .versions
                .binary_search_by(|version| version.num.as_bytes().cmp(entry.version.as_bytes()))
                .ok()
                .map(|at| krate.versions[at].size);
            // The base URL was checked above: a version no `.crate` URL can
            // carry is left out, as the popularity list leaves it out.
            if crate_url(&entry.name, &entry.version, &repository.base_url).is_err() {
                no_url += 1;
                continue;
            }
            wants.push(Want {
                cksum: cksum_hash(&entry.name, &entry.version, &entry.checksum)?,
                name: entry.name.clone(),
                version: entry.version.clone(),
                ages: Ages {
                    now: Some(0),
                    new: Some(0),
                    locked: false,
                },
                size,
            });
        }
        // Not kept in `run.entries`: at the registry's scale the parsed
        // files are tens of gigabytes (E8), and a subset view of the same
        // upstream reads the few it needs from the store again.
        index.push(krate.name.clone());
    }
    if unread > 0 {
        report.notes.push(format!(
            "{}: {unread} crates of the dump have no index file now; left out",
            repository.id
        ));
    }
    if no_url > 0 {
        report.notes.push(format!(
            "{}: {no_url} versions have a text no `.crate` URL can carry; left out",
            repository.id
        ));
    }
    Ok(Closed {
        wants,
        index,
        base_url: repository.base_url.clone(),
    })
}

/// The versions each popularity root keeps under the view's policy (DESIGN
/// §6.1), from the root's own index file, so the sync follows exactly their
/// closures.
fn root_seeds(
    repository: &CargoRepository,
    roots: &[(String, u64)],
    list: Option<&Popularity>,
    entries: &BTreeMap<String, Vec<CrateEntry>>,
) -> Result<Vec<(String, String)>, Error> {
    let Some(view) = &repository.popularity else {
        return Ok(Vec::new());
    };
    let mut seeds = Vec::new();
    for (name, _) in roots {
        let Some(versions) = entries.get(name) else {
            continue;
        };
        let mut registry = registry(versions, repository.dev_deps)
            .map_err(|error| Error::selection(&repository.id, error))?;
        if let Some(list) = list {
            add_popularity(&mut registry, list, [name.as_str()]);
        }
        let dep = Dep::parse(name.clone(), "*")
            .ok_or_else(|| Error::selection(&repository.id, "`*` is a requirement"))?;
        let dropped = drop_versions(&registry, &repository.drop);
        for ver in registry.policy_seeds(&dep, view.versions, &dropped) {
            seeds.push((ver.name.clone(), ver.version_text()));
        }
    }
    Ok(seeds)
}

/// Give the versions of the crates `names` their sizes and recent
/// downloads from the popularity list (E1): the index gives neither.
fn add_popularity<'a>(
    registry: &mut agm_plan::Registry<Cargo>,
    list: &Popularity,
    names: impl IntoIterator<Item = &'a str>,
) {
    for name in names {
        let Ok(at) = list
            .crates
            .binary_search_by(|krate| krate.name.as_bytes().cmp(name.as_bytes()))
        else {
            continue;
        };
        for version in &list.crates[at].versions {
            let Some(ver) = PkgVer::<Cargo>::parse(name, &version.num) else {
                continue;
            };
            if registry.set_size(&ver, version.size) {
                registry.set_recent_downloads(ver, version.recent);
            }
        }
    }
}

/// The roots of a popularity view (DESIGN §6.1, E6): the top N of each
/// ranking, less the crates `exclude` matches, each worth its recent
/// downloads (plus one, so no root is worth nothing). Sorted by name.
fn popular_roots(view: &PopularityView, list: &Popularity) -> Vec<(String, u64)> {
    let mut roots: BTreeMap<String, u64> = BTreeMap::new();
    for from in &view.roots {
        let count = |at: usize| {
            let krate = &list.crates[at];
            match from.rank {
                Rank::Recent => krate.recent,
                Rank::AllTime => krate.all_time,
            }
        };
        let mut ranked: Vec<usize> = (0..list.crates.len()).collect();
        // By downloads, then by name: the list is sorted by name, so a
        // stable sort keeps names in order among equals.
        ranked.sort_by_key(|&at| std::cmp::Reverse(count(at)));
        for at in ranked
            .into_iter()
            .take(usize::try_from(from.top).unwrap_or(usize::MAX))
        {
            let krate = &list.crates[at];
            if view
                .exclude
                .iter()
                .any(|pattern| crate::glob::matches(pattern, &krate.name))
            {
                continue;
            }
            roots.insert(krate.name.clone(), krate.recent.saturating_add(1));
        }
    }
    roots.into_iter().collect()
}

/// The popularity list of the view's upstream, as the sync read it (E5).
fn popularity_list(online: &Online, repository: &CargoRepository) -> Result<Popularity, Error> {
    let state = names_state(online, &repository.upstream)?
        .and_then(|state| state.popularity)
        .ok_or_else(|| {
            Error::selection(
                &repository.id,
                "the popularity list is missing, and the db dump has not been read",
            )
        })?;
    let hash = Hash::from_hex(&state.sha256)
        .map_err(|_| Error::state(&repository.upstream, "the popularity list: not a hash"))?;
    let bytes = online.store.get(&hash)?.ok_or_else(|| {
        Error::state(
            &repository.upstream,
            "the popularity list is not in the store",
        )
    })?;
    Popularity::parse(&bytes).map_err(|error| Error::state(&repository.upstream, error))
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
    // A URL whose entry cannot be read is left out: the closure asks it
    // again, one at a time, and fails there with the error.
    let jobs: Vec<UrlJob> = urls
        .into_iter()
        .filter_map(|url| {
            Some(UrlJob {
                previous: run.index.get(&url).ok()?,
                url,
                expected: None,
                expected_size: None,
                signed: None,
            })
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
        let listed = &run.entries[&name];
        let kept = available(online, &repository.id, listed);
        if kept.len() < listed.len() {
            report.notes.push(format!(
                "{}: {name}: {} version(s) left out for this run, their .crate named for \
                 alternatives",
                repository.id,
                listed.len() - kept.len()
            ));
        }
        entries.insert(name.clone(), kept);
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

/// The planner's input for one view, and what the planner does not see:
/// lockfile entries are taken exactly, outside it (decision 30).
pub(crate) struct ViewInput {
    /// The planner's input, for the plan that makes no new snapshot.
    pub input: PlanInput<Cargo>,
    /// The lockfile entries, chosen this run.
    pub locked: BTreeSet<PkgVer<Cargo>>,
    /// The lockfile entries of the live snapshot no lockfile names now,
    /// with their age: sticky, exactly.
    pub locked_before: Vec<(PkgVer<Cargo>, u32)>,
    /// What a lockfile names that nothing gives.
    pub missing: Vec<String>,
}

/// The planner's input for one view (DESIGN §6, E6): the registry of the
/// index files its closure read, with sizes and recent downloads from the
/// popularity list, the holds and the drop list; its pins as mandatory, its
/// popularity roots, and the live snapshot's versions with their ages.
pub(crate) fn view_input(
    repository: &CargoRepository,
    requested: &Requested,
    previous: &[Aged],
    (roots, list): (&[(String, u64)], Option<&Popularity>),
    entries: &BTreeMap<String, Vec<CrateEntry>>,
    report: &mut Report,
) -> Result<ViewInput, Error> {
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
    if let Some(list) = list {
        add_popularity(&mut registry, list, entries.keys().map(String::as_str));
    }
    let dropped = drop_versions(&registry, &repository.drop);
    // Lockfile entries, exactly: a yanked version too, as Cargo accepts it
    // from a lockfile. `drop` still wins, and says so.
    let mut locked: BTreeSet<PkgVer<Cargo>> = BTreeSet::new();
    let mut missing: Vec<String> = Vec::new();
    for dep in &requested.locked {
        match registry.resolve_mandatory(dep) {
            Some(info) if dropped.contains(&info.ver) => report.failed.push(format!(
                "dropped, not selected: {} {}",
                info.ver.name,
                info.ver.version_text()
            )),
            Some(info) => {
                locked.insert(info.ver.clone());
            }
            None => missing.push(format!("{} {}", dep.name, dep.req_text())),
        }
    }
    let mut previous_versions = Vec::new();
    let mut locked_before = Vec::new();
    for aged in previous {
        let Some(ver) = PkgVer::<Cargo>::parse(aged.name.clone(), &aged.version) else {
            continue;
        };
        if aged.locked {
            if !locked.contains(&ver) {
                locked_before.push((ver, aged.age));
            }
        } else {
            previous_versions.push(PrevVer { ver, age: aged.age });
        }
    }
    let policy = repository
        .popularity
        .as_ref()
        .map_or(agm_plan::VersionPolicy::POPULAR, |view| view.versions);
    let roots = roots
        .iter()
        .filter_map(|(name, score)| {
            Dep::parse(name.clone(), "*").map(|dep| Root {
                dep,
                score: *score,
                policy,
            })
        })
        .collect();
    Ok(ViewInput {
        input: PlanInput {
            registry,
            roots,
            mandatory: requested.pins.clone(),
            previous: previous_versions,
            drop: dropped,
            config: PlanConfig {
                stick: repository.stick,
                budget: repository.budget,
            },
            new_snapshot: false,
        },
        locked,
        locked_before,
        missing,
    })
}

/// Whether a lockfile entry of the live snapshot that no lockfile names
/// now stays, as a sticky version does (DESIGN §6.3).
fn locked_stays(input: &PlanInput<Cargo>, ver: &PkgVer<Cargo>, age: u32) -> bool {
    let Some(info) = input.registry.get(&ver.name, &ver.version) else {
        return false;
    };
    !input.drop.contains(ver)
        && (!input.new_snapshot || !info.yanked)
        && age.saturating_add(u32::from(input.new_snapshot)) < input.config.stick
}

/// The two plans of a view (decision 40): the one that makes no new
/// snapshot, then the one that does.
pub(crate) fn both_plans(view: &mut ViewInput) -> (PlanOutcome<Cargo>, PlanOutcome<Cargo>) {
    view.input.new_snapshot = false;
    let now = run_plan(&view.input);
    view.input.new_snapshot = true;
    let new = run_plan(&view.input);
    (now, new)
}

/// The two plans of a view, and the `.crate` file of every version either
/// selects (A4, A5, E6).
///
/// The holds restrict the registry and the drop list is expanded to
/// versions, exactly as the planner's input expects. An incomplete closure
/// is an error: nothing is saved, so `agm plan` never plans a snapshot that
/// cannot be applied.
fn select(
    repository: &CargoRepository,
    requested: &Requested,
    previous: &[Aged],
    popularity: (&[(String, u64)], Option<&Popularity>),
    entries: &BTreeMap<String, Vec<CrateEntry>>,
    report: &mut Report,
) -> Result<Vec<Want>, Error> {
    let mut view = view_input(repository, requested, previous, popularity, entries, report)?;
    let (now, new) = both_plans(&mut view);
    let mut missing = std::mem::take(&mut view.missing);
    // A pin left out is fatal. An unresolvable dependency deeper in a
    // pin's closure is not: the planner left out the version that needs it
    // (often an old one, behind a yanked dependency) and its dependents
    // moved to another, so it is a note.
    missing.extend(
        requested
            .pins
            .iter()
            .filter(|dep| {
                !new.selected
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
                new.unresolved.len(),
                first_few(&new.unresolved.iter().cloned().collect::<Vec<_>>()),
            ),
        ));
    }
    for unresolved in &new.unresolved {
        report.notes.push(format!(
            "{}: left out, unresolvable: {unresolved}",
            repository.id
        ));
    }
    for conflict in &new.conflicts {
        report
            .failed
            .push(format!("dropped, not selected: {conflict}"));
    }
    let fits = new
        .cut
        .iter()
        .filter(|cut| cut.reason == agm_plan::CutReason::DoesNotFit)
        .count();
    if fits > 0 {
        report.notes.push(format!(
            "{}: {fits} roots do not fit the budget",
            repository.id
        ));
    }

    let aged = ages_of(&mut view, now, new);

    // One `.crate` file per selected version, for the data phase.
    base_url_host(&repository.base_url)
        .map_err(|error| Error::Config(format!("{}: {error}", repository.id)))?;
    let mut wants = Vec::with_capacity(aged.len());
    for (ver, ages) in aged {
        let version = ver.version_text();
        let size = popularity
            .1
            .and_then(|list| popularity_size(list, &ver.name, &version));
        crate_url(&ver.name, &version, &repository.base_url)
            .map_err(|error| Error::Config(format!("{}: {error}", repository.id)))?;
        wants.push(Want {
            size,
            cksum: cksum_hash(
                &ver.name,
                &version,
                &checksum(entries, &ver.name, &version)?,
            )?,
            name: ver.name,
            version,
            ages,
        });
    }
    Ok(wants)
}

/// Each version either plan selects, with its age in each (decision 40);
/// lockfile entries at age 0, and those of the live snapshot that no
/// lockfile names now by the sticky rule.
fn ages_of(
    view: &mut ViewInput,
    now: PlanOutcome<Cargo>,
    new: PlanOutcome<Cargo>,
) -> BTreeMap<PkgVer<Cargo>, Ages> {
    let mut aged: BTreeMap<PkgVer<Cargo>, Ages> = BTreeMap::new();
    for (ver, age) in now.selected {
        aged.entry(ver).or_default().now = Some(age);
    }
    for (ver, age) in new.selected {
        aged.entry(ver).or_default().new = Some(age);
    }
    for ver in &view.locked {
        aged.insert(
            ver.clone(),
            Ages {
                now: Some(0),
                new: Some(0),
                locked: true,
            },
        );
    }
    for (ver, age) in &view.locked_before {
        let mut kept = Ages {
            locked: true,
            ..Ages::default()
        };
        view.input.new_snapshot = false;
        if locked_stays(&view.input, ver, *age) {
            kept.now = Some(*age);
        }
        view.input.new_snapshot = true;
        if locked_stays(&view.input, ver, *age) {
            kept.new = Some(age + 1);
        }
        if kept.now.is_some() || kept.new.is_some() {
            aged.insert(ver.clone(), kept);
        }
    }
    aged
}

/// One `.crate` file per selected version, checked against its cksum:
/// those the store lacks asked together (R66), a batch of thousands at a
/// time (E11), each once per sync.
async fn fetch_crates(
    online: &Online,
    closed: &Closed,
    fetch: &Fetch<'_>,
    run: &mut Run,
    report: &mut Report,
) -> Result<Vec<Selected>, Error> {
    // In batches of `FETCH_BATCH`, so the jobs and their results stay
    // bounded whatever the view's size (E11); each batch is larger than
    // the engine's concurrency by far, so few requests wait on a batch's
    // last ones.
    let mut failed = None;
    let mut jobs = Vec::new();
    for (at, want) in closed.wants.iter().enumerate() {
        let url = want.url(&closed.base_url)?;
        let known = in_store(online, &mut run.index, &url, want.cksum)?;
        if run.asked.insert(url.clone()) {
            if known {
                report.known += 1;
            } else {
                // Checked on arrival (R68): a body that is not the `cksum`
                // is never stored, and fails the view as a `404` does.
                jobs.push(UrlJob {
                    previous: run.index.get(&url)?,
                    url,
                    expected: Some(want.cksum),
                    expected_size: None,
                    signed: None,
                });
            }
        }
        if jobs.len() >= FETCH_BATCH || (at + 1 == closed.wants.len() && !jobs.is_empty()) {
            for (job, result) in jobs.iter().zip(fetch.urls(&jobs).await) {
                match result {
                    Ok(Some(entry)) => {
                        run.index.insert(entry);
                        report.crates += 1;
                    }
                    Ok(None) => report.unchanged += 1,
                    Err(error) if error.is_local() => return Err(error),
                    Err(error) => {
                        failed.get_or_insert_with(|| data_failure(&job.url, error));
                    }
                }
            }
            jobs.clear();
        }
        // The entries are facts about their URLs, whatever the view's
        // outcome: written as they come, so a full view's are never all
        // held (R72).
        if run.index.changed() >= FETCH_BATCH {
            online.save_fetch_index(&mut run.index)?;
        }
    }
    // A file that fails fails the view: the first, in the order of the
    // wants.
    if let Some(error) = failed {
        return Err(error);
    }
    let mut selected = Vec::with_capacity(closed.wants.len());
    for want in &closed.wants {
        report.selected += 1;
        let url = want.url(&closed.base_url)?;
        let entry = run
            .index
            .get(&url)?
            .ok_or_else(|| Error::state(url.as_str(), "not in the fetch index after its fetch"))?;
        if entry.sha256 != want.cksum {
            report.failed.push(format!(
                "{url}: its SHA-256 is not the index cksum {}",
                want.cksum.to_hex()
            ));
            continue;
        }
        selected.push(Selected {
            name: want.name.clone(),
            version: want.version.clone(),
            cksum: want.cksum.to_hex(),
            ages: want.ages,
        });
    }
    Ok(selected)
}

/// How many `.crate` files the data phase asks at a time (E11).
const FETCH_BATCH: usize = 4096;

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
/// the base URL's host (by default `static.crates.io`). Their blobs are the
/// ones `agm sync` fetched, so their
/// hashes and sizes come from the fetch index; a file the sync did not
/// fetch is an error rather than a missing leaf.
///
/// The upstream point is the hash of the snapshot's file list (paths and
/// hashes), so it names the exact upstream state mirrored and moves when an
/// index file gains a version (DESIGN §11.3, A6); two runs over the same
/// store give the same root (A6's determinism test).
///
/// # Errors
/// Returns [`Error::Plan`] when the selection does not make a snapshot or
/// names a file not fetched yet, or an error reading the selection, the
/// fetch index or the store.
pub(crate) fn plan(
    online: &Online,
    repository: &CargoRepository,
) -> Result<crate::release::Built, Error> {
    use crate::release::Built;
    let Some(SelectionDocument { selected, .. }) = read_selection(online, &repository.id)? else {
        return Ok(Built::Skip(format!(
            "{}: nothing synced yet; run `agm sync`",
            repository.id
        )));
    };
    // Decision 40: the plan that makes no new snapshot, and the one that
    // does, which `release::record` takes only if the first is not the live
    // snapshot; recording it writes its ages.
    let now: Vec<&Selected> = selected.iter().filter(|s| s.ages.now.is_some()).collect();
    let new: Vec<&Selected> = selected.iter().filter(|s| s.ages.new.is_some()).collect();
    if new.is_empty() {
        return Ok(Built::Skip(format!(
            "{}: the selection is empty; nothing to plan",
            repository.id
        )));
    }
    let mut with_ages = plan_files(online, repository, &new)?;
    let aged: Vec<Aged> = new
        .iter()
        .map(|selected| Aged {
            name: selected.name.clone(),
            version: selected.version.clone(),
            age: selected.ages.new.unwrap_or(0),
            locked: selected.ages.locked,
        })
        .collect();
    let path = online.ages_path(&repository.id);
    let id = repository.id.clone();
    with_ages.recorded = Some(Box::new(move |_seq, root| {
        agm_core::fsio::write_atomic_with(&path, |out| write_ages(out, &id, root, &aged))
            .map_err(|error| Error::io(format!("writing {}", path.display()), error))
    }));
    // When both plans name the same versions they make the same snapshot,
    // and only the ages differ: the plan that ages alone is built, which
    // `release::record` records only when it is not the live snapshot, as
    // it would the other's. A full view is such (E12).
    let same = now.len() == new.len()
        && now
            .iter()
            .zip(&new)
            .all(|(left, right)| left.name == right.name && left.version == right.version);
    if now.is_empty() || same {
        return Ok(Built::Go(with_ages));
    }
    let mut as_is = plan_files(online, repository, &now)?;
    as_is.instead = Some(Box::new(with_ages));
    Ok(Built::Go(as_is))
}

/// The files of a snapshot of `selected`, from the fetch index, ready to
/// be recorded (A6).
fn plan_files(
    online: &Online,
    repository: &CargoRepository,
    selected: &[&Selected],
) -> Result<crate::release::Planned, Error> {
    use crate::release::Planned;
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
    // None is yanked here: the selection took each version as it is.
    let planned = agm_src_cargo::plan_snapshot(&entries, &BTreeSet::new(), &repository.base_url)
        .map_err(|error| Error::plan(&repository.id, error))?;
    let index = online.fetch_index(&repository.upstream);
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
            let entry = index.get(&url)?.ok_or_else(|| {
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
    Ok(Planned {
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
            repositories: Vec::new(),
        }),
        instead: None,
        recorded: None,
    })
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

/// A selection document, as read: its versions, and the crates whose index
/// files the view's closure read.
#[derive(Debug)]
struct SelectionDocument {
    selected: Vec<Selected>,
    index: Vec<String>,
}

/// The selection document of `repository`, when the sync has written one.
///
/// Strict like every document: the format tag, the repository, one object
/// per crate with `name`, `version`, `cksum` and its ages, and the index
/// names. Another format is refused (decision 64).
fn read_selection(online: &Online, repository: &str) -> Result<Option<SelectionDocument>, Error> {
    let path = online.selection_path(repository);
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::io(format!("reading {}", path.display()), error)),
    };
    parse_selection(std::io::BufReader::new(file), repository)
        .map(Some)
        .map_err(|error| Error::state(path.display().to_string(), error))
}

/// A selection document as its format declares it (`cargo-selection/1`,
/// DESIGN §3.5): the tag, the repository, the index names, then the
/// versions, sorted by name and version.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectionWire<C> {
    agm: String,
    repository: String,
    index: Vec<String>,
    crates: C,
}

/// One version of a selection document, in its declared order: `age` and
/// `new_age` when that plan has it, `locked` only when true.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectedWire<S> {
    name: S,
    version: S,
    cksum: S,
    #[serde(
        default,
        deserialize_with = "cjson::some",
        skip_serializing_if = "Option::is_none"
    )]
    age: Option<u32>,
    #[serde(
        default,
        deserialize_with = "cjson::some",
        skip_serializing_if = "Option::is_none"
    )]
    new_age: Option<u32>,
    #[serde(
        default,
        deserialize_with = "only_true",
        skip_serializing_if = "std::ops::Not::not"
    )]
    locked: bool,
}

impl serde::Serialize for Selected {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SelectedWire {
            name: self.name.as_str(),
            version: self.version.as_str(),
            cksum: self.cksum.as_str(),
            age: self.ages.now,
            new_age: self.ages.new,
            locked: self.ages.locked,
        }
        .serialize(serializer)
    }
}

/// The `crates` of a selection document, converted an entry at a time as
/// they are read (E12, decision 43), with what the format's check needs:
/// the first entry in neither plan.
#[derive(Default)]
struct SelectedList {
    items: Vec<Selected>,
    first_in_neither: Option<usize>,
}

impl<'de> serde::Deserialize<'de> for SelectedList {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visit;
        impl<'de> serde::de::Visitor<'de> for Visit {
            type Value = SelectedList;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a list of versions")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<SelectedList, A::Error> {
                let mut list = SelectedList::default();
                while let Some(entry) = seq.next_element::<SelectedWire<String>>()? {
                    let at = list.items.len();
                    if entry.age.is_none() && entry.new_age.is_none() {
                        list.first_in_neither.get_or_insert(at);
                    }
                    list.items.push(Selected {
                        name: entry.name,
                        version: entry.version,
                        cksum: entry.cksum,
                        ages: Ages {
                            now: entry.age,
                            new: entry.new_age,
                            locked: entry.locked,
                        },
                    });
                }
                Ok(list)
            }
        }
        deserializer.deserialize_seq(Visit)
    }
}

/// [`read_selection`]'s parse, from a buffered reader.
fn parse_selection(
    reader: impl std::io::Read,
    repository: &str,
) -> Result<SelectionDocument, String> {
    let document: SelectionWire<SelectedList> =
        cjson::from_reader(reader).map_err(|error| error.to_string())?;
    if document.agm != SELECTION_FORMAT {
        return Err(format!("not a {SELECTION_FORMAT}"));
    }
    if document.repository != repository {
        return Err("the selection of another repository".to_string());
    }
    if let Some(at) = document.crates.first_in_neither {
        return Err(format!("crates[{at}] is in neither plan"));
    }
    Ok(SelectionDocument {
        selected: document.crates.items,
        index: document.index,
    })
}

/// Whether the `.crate` file at `url` is in the store under its index
/// `cksum` (B19): then it is not asked, and the fetch index gets an entry
/// for it if it had none, for `agm plan`.
fn in_store(online: &Online, index: &mut FetchIndex, url: &str, hash: Hash) -> Result<bool, Error> {
    let Some(size) = online.store.size(&hash)? else {
        return Ok(false);
    };
    if index.get(url)?.is_none_or(|entry| entry.sha256 != hash) {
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
            Some(error) => Err(error.clone()),
            None => Ok(()),
        };
    }
    let previous = run.index.get(url)?;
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
fn data_failure(url: &str, error: Error) -> Error {
    match error {
        Error::Fetch(FetchFailure {
            status: Some(404), ..
        }) => Error::Fetch(FetchFailure {
            url: url.to_string(),
            status: Some(404),
            message: format!("{url}: 404 Not Found: upstream moved since its index file was read"),
        }),
        Error::Fetch(failure) => Error::Fetch(FetchFailure {
            message: format!("{url}: {}", failure.message),
            ..failure
        }),
        error => error,
    }
}

/// The text of the blob the fetch index holds for `url`.
fn stored(online: &Online, index: &FetchIndex, url: &str) -> Result<String, Error> {
    let entry = index
        .get(url)?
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
/// exactly the closure (A5). An exact requirement with only a yanked match
/// resolves to it: the live snapshot's yanked versions stay sticky until
/// the next new snapshot (decision 40), so their closures are read.
fn resolve<'a>(
    entries: &'a [CrateEntry],
    req: &<Cargo as Ecosystem>::Req,
    hold: Option<&Dep<Cargo>>,
    drop: &[String],
) -> Option<&'a CrateEntry> {
    resolve_among(entries, req, hold, drop, false).or_else(|| {
        Cargo::exact_pin(req).and_then(|_| resolve_among(entries, req, hold, drop, true))
    })
}

/// [`resolve`] among the versions that are not yanked, or among all of
/// them.
fn resolve_among<'a>(
    entries: &'a [CrateEntry],
    req: &<Cargo as Ecosystem>::Req,
    hold: Option<&Dep<Cargo>>,
    drop: &[String],
    yanked: bool,
) -> Option<&'a CrateEntry> {
    entries
        .iter()
        .filter(|entry| yanked || !entry.yanked)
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

/// The crates this run's wishes and scan ask of `repository` (I11,
/// protocol §10), as pins: each checked against its index file first, so
/// a crate upstream does not have, or none of whose versions matches, is
/// dropped with a note instead of failing the view.
///
/// # Errors
/// Returns a local error: the fetch index or the store cannot be read.
async fn wished(
    online: &Online,
    repository: &CargoRepository,
    fetch: &Fetch<'_>,
    run: &mut Run,
    report: &mut Report,
) -> Result<Vec<Dep<Cargo>>, Error> {
    let Some(asked) = online.asked.cargo.get(&repository.id) else {
        return Ok(Vec::new());
    };
    let mut pins = Vec::new();
    for (name, version) in asked {
        let req = version
            .as_ref()
            .map_or_else(|| "*".to_string(), |version| format!("={version}"));
        let dropped = |why: &str| {
            format!(
                "{}: the wish for {name} {req} is dropped: {why}",
                repository.id
            )
        };
        let Ok(layout) = index_path(name) else {
            report.notes.push(dropped("not a crate name"));
            continue;
        };
        if !run.entries.contains_key(name) {
            let url = format!("https://{CARGO_INDEX_HOST}/{layout}");
            let read = match fetch_metadata(fetch, run, &url, report).await {
                Ok(()) => stored(online, &run.index, &url).and_then(|text| {
                    parse_index_file(&text).map_err(|error| Error::upstream(&url, error))
                }),
                Err(error) => Err(error),
            };
            match read {
                Ok(parsed) => {
                    run.entries.insert(name.clone(), parsed);
                }
                Err(error) if error.is_local() => return Err(error),
                Err(error) => {
                    report
                        .notes
                        .push(dropped(&format!("not on crates.io ({error})")));
                    run.failed.insert(url, error);
                    continue;
                }
            }
        }
        let Some(req_parsed) = Cargo::parse_req(&req) else {
            report.notes.push(dropped("not a version"));
            continue;
        };
        let hold = repository.hold.iter().find(|hold| hold.name == *name);
        let listed = available(online, &repository.id, &run.entries[name]);
        if resolve(&listed, &req_parsed, hold, &repository.drop).is_none() {
            report.notes.push(dropped("no version matches"));
            continue;
        }
        pins.push(Dep::new(name.clone(), req_parsed));
    }
    Ok(pins)
}

/// The entries of `listed` the repository `id` may select in this run:
/// those whose `.crate` an alternatives repair named are left out (I13).
fn available(online: &Online, id: &str, listed: &[CrateEntry]) -> Vec<CrateEntry> {
    let Some(unavailable) = online.asked.unavailable.get(id) else {
        return listed.to_vec();
    };
    listed
        .iter()
        .filter(|entry| {
            !Hash::from_hex(&entry.checksum).is_ok_and(|hash| unavailable.contains(&hash))
        })
        .cloned()
        .collect()
}

/// The pins and lockfile entries of a repository (A2, A3). A lockfile that
/// cannot be read or parsed is an [`Error::Config`], the configuration of
/// this view alone: the others still sync (R82).
fn mandatory(online: &Online, repository: &CargoRepository) -> Result<Requested, Error> {
    read_mandatory(online, repository).map_err(|error| match error {
        error if error.is_local() => Error::Config(error.to_string()),
        error => error,
    })
}

/// [`mandatory`], each error by its own type.
fn read_mandatory(online: &Online, repository: &CargoRepository) -> Result<Requested, Error> {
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
pub(crate) struct Requested {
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
pub(crate) fn expand(dir: &Path, pattern: &str) -> Result<Vec<PathBuf>, Error> {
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
/// (`cargo-popularity/1`, E1, E5): `sha256`, `size`, `left_out`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PopularityState {
    /// The SHA-256 of its blob in the online store.
    sha256: String,
    /// Its size in bytes.
    #[serde(deserialize_with = "cjson::int53")]
    size: u64,
    /// How many versions the dump lists that the list leaves out, because
    /// their text cannot be a `.crate` URL's segment.
    #[serde(deserialize_with = "cjson::int53")]
    left_out: u64,
}

/// `cargo-names/1`, in its declared order (DESIGN §3.3): `agm`,
/// `repository`, `sha256`, `size`, `crates`, `read_at`, then `popularity`
/// when there is one.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NamesDocument {
    agm: String,
    repository: String,
    sha256: String,
    #[serde(deserialize_with = "cjson::int53")]
    size: u64,
    #[serde(deserialize_with = "cjson::int53")]
    crates: u64,
    read_at: String,
    #[serde(
        default,
        deserialize_with = "cjson::some",
        skip_serializing_if = "Option::is_none"
    )]
    popularity: Option<PopularityState>,
}

/// Read the crates.io database dump for the name list, when it is due,
/// and for the popularity list when a view has popularity roots or is
/// `mode = "full"` (E5, E7).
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
    // A replay takes what the fetch host derived from the dump (decision 69).
    if let Some(dump) = fetch.crates_dump() {
        return save_dump(online, repository, now, &dump, report);
    }
    let spec = FetchSpec {
        url: crate::db_dump::DUMP_URL.to_string(),
        etag: None,
        last_modified: None,
        expected_sha256: None,
        range_from: 0,
        if_range: None,
        github: None,
        lfs: None,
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
    let crates = u64::try_from(names.len()).unwrap_or(u64::MAX);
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
            Some((
                (hash, u64::try_from(bytes.len()).unwrap_or(u64::MAX)),
                left_out,
            ))
        }
        None => None,
    };
    let bytes = agm_src_cargo::names_bytes(&names);
    let hash = Hash::of(&bytes);
    online.store.insert(&hash, &bytes)?;
    let derived = CratesDump {
        names: (hash, u64::try_from(bytes.len()).unwrap_or(u64::MAX)),
        crates,
        popularity,
    };
    fetch.note_crates_dump(crate::db_dump::DUMP_URL, &derived);
    save_dump(online, repository, now, &derived, report)
}

/// Save the names document for what was derived from the dump, read at
/// `now` here or on the fetch host whose sync is replayed (J2).
///
/// # Errors
/// Returns an error when a derived list is not in the store, or the
/// document cannot be written.
fn save_dump(
    online: &Online,
    repository: &CargoRepository,
    now: jiff::Timestamp,
    dump: &CratesDump,
    report: &mut Report,
) -> Result<(), Error> {
    let blobs = std::iter::once(&dump.names).chain(dump.popularity.iter().map(|(list, _)| list));
    for (hash, size) in blobs {
        if online.store.size(hash)? != Some(*size) {
            return Err(Error::upstream(
                crate::db_dump::DUMP_URL,
                format!("the list {hash} derived from the dump is not held"),
            ));
        }
    }
    save_names_state(
        online,
        &NamesState {
            sha256: dump.names.0.to_hex(),
            size: dump.names.1,
            crates: dump.crates,
            read_at: now.to_string(),
            popularity: dump
                .popularity
                .map(|((hash, size), left_out)| PopularityState {
                    sha256: hash.to_hex(),
                    size,
                    left_out,
                }),
        },
        &repository.upstream,
    )?;
    report.names = true;
    report.notes.push(format!(
        "{}: {} names from the db dump",
        repository.id, dump.crates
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
    let document: NamesDocument = cjson::from_reader(text.as_bytes())
        .map_err(|error| Error::state(path.display().to_string(), error))?;
    if document.agm != NAMES_FORMAT {
        return Err(Error::state(
            path.display().to_string(),
            format!("not a {NAMES_FORMAT}"),
        ));
    }
    if document.repository != repository {
        return Err(Error::state(
            path.display().to_string(),
            "the names of another repository",
        ));
    }
    if let Some(popularity) = &document.popularity
        && Hash::from_hex(&popularity.sha256).is_err()
    {
        return Err(Error::state(
            path.display().to_string(),
            "popularity: sha256 is not a hash",
        ));
    }
    Ok(Some(NamesState {
        sha256: document.sha256,
        size: document.size,
        crates: document.crates,
        read_at: document.read_at,
        popularity: document.popularity,
    }))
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

/// The names document of `repository`, as CJSON.
fn names_text(state: &NamesState, repository: &str) -> Result<String, Error> {
    cjson::to_string(&NamesDocument {
        agm: NAMES_FORMAT.to_string(),
        repository: repository.to_string(),
        sha256: state.sha256.clone(),
        size: state.size,
        crates: state.crates,
        read_at: state.read_at.clone(),
        popularity: state.popularity.clone(),
    })
    .map_err(|error| Error::state(repository, error))
}

/// Write the names document of `repository`.
fn save_names_state(online: &Online, state: &NamesState, repository: &str) -> Result<(), Error> {
    let text = names_text(state, repository)?;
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
    /// Its age in each of the two plans (decision 40).
    pub ages: Ages,
}

/// The format tag of a selection document (E6: the ages of each plan, and
/// the crates whose index files the closure read).
pub(crate) const SELECTION_FORMAT: &str = "cargo-selection/1";

/// The format tag of an ages document (decision 40, E6).
pub(crate) const AGES_FORMAT: &str = "cargo-ages/1";

/// A version of a live snapshot, with its age: the number of new snapshots
/// since it was last chosen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Aged {
    /// The crate name.
    pub name: String,
    /// The exact version.
    pub version: String,
    /// New snapshots since it was last chosen.
    pub age: u32,
    /// Whether a lockfile named it: then it stays exactly, without a
    /// closure.
    pub locked: bool,
}

/// The ages of the live snapshot of `repository` (decision 40): empty when
/// none were recorded, or when they are of another snapshot than the live
/// one, which only a history rewritten by hand gives.
///
/// # Errors
/// Returns an error when the document or the history cannot be read.
pub(crate) fn live_ages(online: &Online, repository: &CargoRepository) -> Result<Vec<Aged>, Error> {
    let path = online.ages_path(&repository.id);
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(Error::io(format!("reading {}", path.display()), error)),
    };
    let (root, crates) = parse_ages(std::io::BufReader::new(file), &repository.id)
        .map_err(|error| Error::state(path.display().to_string(), error))?;
    let live = online
        .store
        .snapshots(&repository.id)?
        .and_then(|history| history.latest().map(|snapshot| snapshot.root.to_hex()));
    Ok(if live.as_deref() == Some(root.as_str()) {
        crates
    } else {
        Vec::new()
    })
}

/// A flag written only when true: `false` is refused, as the writer
/// leaves it out.
pub(crate) fn only_true<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<bool, D::Error> {
    if <bool as serde::Deserialize>::deserialize(deserializer)? {
        Ok(true)
    } else {
        Err(serde::de::Error::custom("locked is only ever true"))
    }
}

/// An ages document as its format declares it (`cargo-ages/1`, DESIGN
/// §3.5): the tag, the repository, the root, then the versions, sorted by
/// name and version.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AgesWire<C> {
    agm: String,
    repository: String,
    root: String,
    crates: C,
}

/// One version of an ages document, in its declared order: `locked` only
/// when true.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AgedWire<S> {
    name: S,
    version: S,
    age: u32,
    #[serde(
        default,
        deserialize_with = "only_true",
        skip_serializing_if = "std::ops::Not::not"
    )]
    locked: bool,
}

impl serde::Serialize for Aged {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        AgedWire {
            name: self.name.as_str(),
            version: self.version.as_str(),
            age: self.age,
            locked: self.locked,
        }
        .serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for Aged {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = AgedWire::<String>::deserialize(deserializer)?;
        Ok(Self {
            name: wire.name,
            version: wire.version,
            age: wire.age,
            locked: wire.locked,
        })
    }
}

/// An ages document, strictly, from a buffered reader: its root and its
/// versions.
fn parse_ages(reader: impl std::io::Read, repository: &str) -> Result<(String, Vec<Aged>), String> {
    let document: AgesWire<Vec<Aged>> =
        cjson::from_reader(reader).map_err(|error| error.to_string())?;
    if document.agm != AGES_FORMAT {
        return Err(format!("not a {AGES_FORMAT}"));
    }
    if document.repository != repository {
        return Err("the ages of another repository".to_string());
    }
    Hash::from_hex(&document.root).map_err(|_| "root is not a hash".to_string())?;
    Ok((document.root, document.crates))
}

/// An ages document into `out`, written as it goes (E12): `crates` sorted
/// by name and version.
fn write_ages(
    out: &mut dyn std::io::Write,
    repository: &str,
    root: Hash,
    crates: &[Aged],
) -> std::io::Result<()> {
    let mut sorted: Vec<&Aged> = crates.iter().collect();
    sorted.sort_by(|left, right| {
        (left.name.as_str(), left.version.as_str())
            .cmp(&(right.name.as_str(), right.version.as_str()))
    });
    let document = AgesWire {
        agm: AGES_FORMAT.to_string(),
        repository: repository.to_string(),
        root: root.to_hex(),
        crates: sorted,
    };
    cjson::to_writer(out, &document).map_err(std::io::Error::other)
}

/// Write the selection of `repository` for `agm plan` (A6).
///
/// The document is CJSON so it can be compared byte for byte: every
/// selected version sorted by name and version. The fetch index beside it
/// has the blobs.
fn save_selection(
    online: &Online,
    repository: &str,
    selected: &mut [Selected],
    index: &[String],
) -> Result<(), Error> {
    selected.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then_with(|| left.version.cmp(&right.version))
    });
    let path = online.selection_path(repository);
    agm_core::fsio::write_atomic_with(&path, |out| {
        write_selection(out, repository, selected, index)
    })
    .map_err(|error| Error::io(format!("writing {}", path.display()), error))
}

/// A selection document into `out`, as it goes: never built whole, as a
/// full view selects millions of versions (E11).
fn write_selection(
    out: &mut dyn std::io::Write,
    repository: &str,
    selected: &[Selected],
    index: &[String],
) -> std::io::Result<()> {
    #[derive(serde::Serialize)]
    struct Out<'a> {
        agm: &'a str,
        repository: &'a str,
        index: &'a [String],
        crates: &'a [Selected],
    }
    let document = Out {
        agm: SELECTION_FORMAT,
        repository,
        index,
        crates: selected,
    };
    cjson::to_writer(out, &document).map_err(std::io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A selection document's bytes (golden, decision 43): the tag, the
    /// repository, the index names, then the versions, each with its
    /// fields in the declared order and only those it has; read back as
    /// written.
    #[test]
    fn a_selection_is_written_in_its_declared_order() {
        let entry = |name: &str, version: &str, now, new, locked| Selected {
            name: name.to_string(),
            version: version.to_string(),
            cksum: "c".repeat(64),
            ages: Ages { now, new, locked },
        };
        let selected = vec![
            entry("a\"b", "1.0.0", Some(0), Some(1), false),
            entry("c", "0.1.0+x", None, Some(0), true),
            entry("d", "2.0.0", Some(3), None, false),
        ];
        let index = vec!["a\"b".to_string(), "c".to_string()];
        let mut out = Vec::new();
        write_selection(&mut out, "crates", &selected, &index).unwrap();
        let text = String::from_utf8(out).unwrap();
        let c = "c".repeat(64);
        assert_eq!(
            text,
            format!(
                "{{\"agm\":\"cargo-selection/1\",\"repository\":\"crates\",\"index\":[\"a\\\"b\",\"c\"],\"crates\":[\
                 {{\"name\":\"a\\\"b\",\"version\":\"1.0.0\",\"cksum\":\"{c}\",\"age\":0,\"new_age\":1}},\
                 {{\"name\":\"c\",\"version\":\"0.1.0+x\",\"cksum\":\"{c}\",\"new_age\":0,\"locked\":true}},\
                 {{\"name\":\"d\",\"version\":\"2.0.0\",\"cksum\":\"{c}\",\"age\":3}}]}}"
            )
        );
        let read = parse_selection(text.as_bytes(), "crates").unwrap();
        assert_eq!(read.selected, selected);
        assert_eq!(read.index, index);
    }

    /// A selection is read an entry at a time and checked against its
    /// format after (E12): an entry in neither plan is refused, and so is
    /// another format (decision 64); what
    /// is not CJSON's or the format's is refused by the parse.
    #[test]
    fn a_selection_entry_is_checked_against_its_format() {
        let cksum = Hash::of(b"a").to_hex();
        let neither = format!(
            "{{\"agm\":\"cargo-selection/1\",\"crates\":[{{\"cksum\":\"{cksum}\",\"name\":\"a\",\"version\":\"1.0.0\"}}],\"index\":[],\"repository\":\"r\"}}"
        );
        let parse = |text: &str| parse_selection(text.as_bytes(), "r");
        assert_eq!(parse(&neither).unwrap_err(), "crates[0] is in neither plan");
        let aged = neither.replace("{\"cksum\"", "{\"age\":1,\"cksum\"");
        assert_eq!(parse(&aged).unwrap().selected[0].ages.now, Some(1));
        assert_eq!(
            parse(&aged.replace("cargo-selection/1", "cargo-selection/2")).unwrap_err(),
            "not a cargo-selection/1"
        );
        for (from, to) in [
            ("{\"cksum\"", "{\"age\":-1,\"cksum\""),
            ("{\"cksum\"", "{\"age\":1.0,\"cksum\""),
            ("{\"cksum\"", "{\"age\":null,\"cksum\""),
            ("{\"cksum\"", "{\"age\":1,\"extra\":1,\"cksum\""),
            ("\"version\":\"1.0.0\"", "\"version\":1"),
            ("\"repository\":\"r\"", "\"repository\":\"r\",\"more\":0"),
            ("\"index\":[]", "\"index\":null"),
            ("{\"cksum\"", "{\"age\":1,\"locked\":false,\"cksum\""),
            ("{\"cksum\"", "{\"age\":1,\"age\":1,\"cksum\""),
        ] {
            let bad = neither.replace(from, to);
            assert_ne!(bad, neither, "{to}");
            assert!(parse(&bad).is_err(), "{to}");
        }
        assert!(parse(&format!("{neither} {{}}")).is_err());
        let error = parse(&aged.replace("\"index\":[],", "")).unwrap_err();
        assert!(error.contains("missing field `index`"), "{error}");
    }

    /// An ages document's bytes (golden, decision 43), written as it goes:
    /// the tag, the repository, the root, then the versions sorted; read
    /// back as written.
    /// A version the dump lacks has no size, not zero bytes.
    #[test]
    fn a_version_the_dump_lacks_has_no_size() {
        let list = Popularity::parse(
            b"agm cargo-popularity/1\ndump 2026-12-17T02:00:08Z\n\
              window 2026-09-19 2026-12-17\ncrate alpha 10 5\nversion 1.0.0 100 5\n",
        )
        .unwrap();
        assert_eq!(popularity_size(&list, "alpha", "1.0.0"), Some(100));
        assert_eq!(popularity_size(&list, "alpha", "2.0.0"), None);
        assert_eq!(popularity_size(&list, "beta", "1.0.0"), None);
    }

    /// `cargo-names/1`, in its declared order (DESIGN §3.3), with and
    /// without its popularity list.
    #[test]
    fn a_names_document_is_written_in_its_declared_order() {
        let hash = "ab".repeat(32);
        let mut state = NamesState {
            sha256: hash.clone(),
            size: 10,
            crates: 2,
            read_at: "2026-12-18T00:00:00Z".to_string(),
            popularity: None,
        };
        assert_eq!(
            names_text(&state, "crates-io").unwrap(),
            format!(
                concat!(
                    r#"{{"agm":"cargo-names/1","repository":"crates-io","sha256":"{h}","#,
                    r#""size":10,"crates":2,"read_at":"2026-12-18T00:00:00Z"}}"#
                ),
                h = hash
            )
        );
        state.popularity = Some(PopularityState {
            sha256: hash.clone(),
            size: 5,
            left_out: 1,
        });
        let text = names_text(&state, "crates-io").unwrap();
        assert!(
            text.ends_with(&format!(
                r#""read_at":"2026-12-18T00:00:00Z","popularity":{{"sha256":"{hash}","size":5,"left_out":1}}}}"#
            )),
            "{text}"
        );
    }

    /// An ages document's bytes (golden, decision 43), written as it goes:
    /// the tag, the repository, the root, then the versions sorted; read
    /// back as written.
    #[test]
    fn an_ages_document_is_written_in_its_declared_order() {
        let aged = |name: &str, age, locked| Aged {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            age,
            locked,
        };
        let crates = vec![aged("b\"", 2, true), aged("a", 0, false)];
        let root = Hash::of(b"root");
        let mut out = Vec::new();
        write_ages(&mut out, "crates", root, &crates).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text,
            format!(
                "{{\"agm\":\"cargo-ages/1\",\"repository\":\"crates\",\"root\":\"{root}\",\"crates\":[\
                 {{\"name\":\"a\",\"version\":\"1.0.0\",\"age\":0}},\
                 {{\"name\":\"b\\\"\",\"version\":\"1.0.0\",\"age\":2,\"locked\":true}}]}}",
                root = root.to_hex()
            )
        );
        let (read_root, read) = parse_ages(text.as_bytes(), "crates").unwrap();
        assert_eq!(read_root, root.to_hex());
        assert_eq!(read, vec![crates[1].clone(), crates[0].clone()]);
        for (from, to) in [
            ("\"age\":2", "\"age\":true"),
            ("\"age\":2", "\"age\":4294967296"),
            ("\"locked\":true", "\"locked\":null"),
            ("\"locked\":true", "\"locked\":false"),
            ("\"age\":0", "\"age\":0,\"new_age\":0"),
        ] {
            assert!(
                parse_ages(text.replace(from, to).as_bytes(), "crates").is_err(),
                "{to}"
            );
        }
        assert_eq!(
            parse_ages(text.as_bytes(), "other").unwrap_err(),
            "the ages of another repository"
        );
    }
}
