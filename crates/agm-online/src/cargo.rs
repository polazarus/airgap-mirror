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
    let popularity = views
        .iter()
        .any(|view| view.popularity.is_some() || view.full);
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
/// for the plan that makes a new snapshot (DESIGN §6, E6).
///
/// It plans again from what the last sync read: the index files its
/// selection names, from the store, the popularity list, the lockfiles and
/// the live snapshot's ages, so it is the sync's plan when nothing changed
/// in between.
///
/// # Errors
/// Returns an error when the selection, an index file, the popularity list
/// or the ages cannot be read, or the input cannot be built.
fn explain(
    online: &Online,
    repository: &CargoRepository,
    package: Option<&str>,
) -> Result<String, Error> {
    let Some(SelectionDocument { index, .. }) = read_selection(online, &repository.id)? else {
        return Ok("nothing synced yet; run `agm sync`\n".to_string());
    };
    let fetched = online.fetch_index(&repository.upstream)?;
    let mut entries = BTreeMap::new();
    for name in index {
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
    let unchanged = !selected.is_empty()
        && crate::release::is_live(
            online,
            "1970-01-01T00:00:00Z",
            &repository.id,
            plan_files(online, repository, &selected)?,
        )?;
    let (outcome, line) = if unchanged {
        view.input.new_snapshot = false;
        (now, "next plan: unchanged, nothing ages\n")
    } else {
        (new, "next plan: a new snapshot\n")
    };
    let text = match package {
        Some(package) => agm_plan::explain::explain(&view.input, &outcome, package),
        None => agm_plan::explain::report(&view.input, &outcome),
    };
    Ok(format!("{line}{text}"))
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
) -> Result<Closed, Error> {
    if repository.full {
        return full_view(online, repository, fetch, run, report).await;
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
                "its roots need the popularity list, and the db dump has not been read",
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
        let size = popularity.1.and(
            view.input
                .registry
                .get(&ver.name, &ver.version)
                .map(|info| info.size),
        );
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
                    previous: run.index.get(&url).cloned(),
                    url,
                    expected: Some(want.cksum),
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
                    Err(failure) => {
                        failed.get_or_insert_with(|| data_failure(&job.url, failure));
                    }
                }
            }
            jobs.clear();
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
            .get(&url)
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
/// names. A `cargo-selection/1` document, from before E6, has no ages: its
/// versions are read as chosen in both plans.
fn read_selection(online: &Online, repository: &str) -> Result<Option<SelectionDocument>, Error> {
    let path = online.selection_path(repository);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::io(format!("reading {}", path.display()), error)),
    };
    parse_selection(&text, repository)
        .map(Some)
        .map_err(|error| Error::state(path.display().to_string(), error))
}

/// [`read_selection`]'s parse.
fn parse_selection(text: &str, repository: &str) -> Result<SelectionDocument, String> {
    // The entries are converted as they are parsed, not kept as a tree: a
    // full view selects millions of versions (E12). Which format they are
    // in is known only after the parse, so each is read as the second's and
    // checked against the format then.
    let mut sink = Entries::new(selected_entry);
    let value = parse_with(text, &mut sink)?;
    let object = value.as_object().ok_or("not a selection")?;
    if let Some(key) = object
        .keys()
        .find(|key| !["agm", "repository", "crates", "index"].contains(&key.as_str()))
    {
        return Err(format!("unknown field {key:?}"));
    }
    let string = |field: &str| {
        object
            .get(field)
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("{field} is missing"))
    };
    let format = string("agm")?;
    if format != SELECTION_FORMAT && format != SELECTION_FORMAT_1 {
        return Err(format!("not a {SELECTION_FORMAT}"));
    }
    let second = format == SELECTION_FORMAT;
    if string("repository")? != repository {
        return Err("the selection of another repository".to_string());
    }
    if !object
        .get("crates")
        .is_some_and(serde_json::Value::is_array)
    {
        return Err("crates is missing".to_string());
    }
    let mut selected = Vec::with_capacity(sink.items.len());
    for (at, (mut entry, aged)) in sink.items.into_iter().enumerate() {
        if second {
            if entry.ages.now.is_none() && entry.ages.new.is_none() {
                return Err(format!("crates[{at}] is in neither plan"));
            }
        } else {
            if let Some(key) = aged {
                return Err(format!("crates[{at}] has an unknown field {key:?}"));
            }
            entry.ages = Ages {
                now: Some(0),
                new: Some(0),
                locked: false,
            };
        }
        selected.push(entry);
    }
    let index = match object.get("index") {
        None if !second => Vec::new(),
        None => return Err("index is missing".to_string()),
        Some(value) => value
            .as_array()
            .and_then(|names| {
                names
                    .iter()
                    .map(|name| name.as_str().map(ToString::to_string))
                    .collect::<Option<Vec<String>>>()
            })
            .ok_or("index is not a list of names")?,
    };
    Ok(SelectionDocument { selected, index })
}

/// One `crates` entry of a selection document; errors start with the
/// field, after the entry's place.
fn selected_entry(entry: &serde_json::Value) -> Result<(Selected, Option<&'static str>), String> {
    const KNOWN: [&str; 6] = ["name", "version", "cksum", "age", "new_age", "locked"];
    let object = entry.as_object().ok_or(" is not an object")?;
    if let Some(key) = object.keys().find(|key| !KNOWN.contains(&key.as_str())) {
        return Err(format!(" has an unknown field {key:?}"));
    }
    let field = |name: &str| {
        object
            .get(name)
            .and_then(serde_json::Value::as_str)
            .map(ToString::to_string)
            .ok_or_else(|| format!(".{name} is missing"))
    };
    let age = |name: &str| match object.get(name) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|age| u32::try_from(age).ok())
            .map(Some)
            .ok_or_else(|| format!(".{name} is not an age")),
    };
    let ages = Ages {
        now: age("age")?,
        new: age("new_age")?,
        locked: match object.get("locked") {
            None => false,
            Some(serde_json::Value::Bool(true)) => true,
            Some(_) => return Err(".locked is only ever true".to_string()),
        },
    };
    let second_only = KNOWN[3..]
        .iter()
        .copied()
        .find(|key| object.contains_key(*key));
    Ok((
        Selected {
            name: field("name")?,
            version: field("version")?,
            cksum: field("cksum")?,
            ages,
        },
        second_only,
    ))
}

/// The items of a document's `crates` array, each converted by `convert`
/// as it is parsed (E12), or why one was refused.
struct Entries<T, F> {
    /// The items so far.
    items: Vec<T>,
    /// Converts one item; its error follows the item's path.
    convert: F,
    /// Why an item was refused.
    error: Option<String>,
}

impl<T, F: FnMut(&serde_json::Value) -> Result<T, String>> Entries<T, F> {
    fn new(convert: F) -> Self {
        Self {
            items: Vec::new(),
            convert,
            error: None,
        }
    }
}

impl<T, F: FnMut(&serde_json::Value) -> Result<T, String>> cjson::ItemSink for Entries<T, F> {
    fn takes(&self, path: &[cjson::Step]) -> bool {
        matches!(path, [cjson::Step::Key(key)] if key == "crates")
    }

    fn item(&mut self, path: &[cjson::Step], value: serde_json::Value) -> bool {
        let at = match path.last() {
            Some(cjson::Step::Index(at)) => *at,
            _ => 0,
        };
        match (self.convert)(&value) {
            Ok(item) => {
                self.items.push(item);
                true
            }
            Err(error) => {
                self.error = Some(format!("crates[{at}]{error}"));
                false
            }
        }
    }
}

/// `text` parsed, the items of its `crates` array going to `sink`.
fn parse_with<T, F: FnMut(&serde_json::Value) -> Result<T, String>>(
    text: &str,
    sink: &mut Entries<T, F>,
) -> Result<serde_json::Value, String> {
    match cjson::from_cjson_with(text, sink) {
        Ok(value) => Ok(value),
        Err(cjson::Error::Rejected) => Err(sink
            .error
            .take()
            .unwrap_or_else(|| "an entry was refused".to_string())),
        Err(error) => Err(error.to_string()),
    }
}

/// Whether the `.crate` file at `url` is in the store under its index
/// `cksum` (B19): then it is not asked, and the fetch index gets an entry
/// for it if it had none, for `agm plan`.
fn in_store(online: &Online, index: &mut FetchIndex, url: &str, hash: Hash) -> Result<bool, Error> {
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
    /// Its age in each of the two plans (decision 40).
    pub ages: Ages,
}

/// The format tag of a selection document (E6: the ages of each plan, and
/// the crates whose index files the closure read).
pub(crate) const SELECTION_FORMAT: &str = "cargo-selection/2";

/// The selection format before E6: no ages, read as a selection whose
/// versions are all chosen.
const SELECTION_FORMAT_1: &str = "cargo-selection/1";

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
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(Error::io(format!("reading {}", path.display()), error)),
    };
    let (root, crates) = parse_ages(&text, &repository.id)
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

/// An ages document, strictly: its root and its versions.
fn parse_ages(text: &str, repository: &str) -> Result<(String, Vec<Aged>), String> {
    let mut sink = Entries::new(aged_entry);
    let value = parse_with(text, &mut sink)?;
    let object = value.as_object().ok_or("not an ages document")?;
    if let Some(key) = object
        .keys()
        .find(|key| !["agm", "repository", "root", "crates"].contains(&key.as_str()))
    {
        return Err(format!("unknown field {key:?}"));
    }
    let string = |field: &str| {
        object
            .get(field)
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("{field} is missing"))
    };
    if string("agm")? != AGES_FORMAT {
        return Err(format!("not a {AGES_FORMAT}"));
    }
    if string("repository")? != repository {
        return Err("the ages of another repository".to_string());
    }
    let root = string("root")?.to_string();
    Hash::from_hex(&root).map_err(|_| "root is not a hash".to_string())?;
    if !object
        .get("crates")
        .is_some_and(serde_json::Value::is_array)
    {
        return Err("crates is missing".to_string());
    }
    let crates = sink.items;
    Ok((root, crates))
}

/// One entry of an ages document.
fn aged_entry(entry: &serde_json::Value) -> Result<Aged, String> {
    let entry = entry.as_object().ok_or(" is not an object")?;
    if let Some(key) = entry
        .keys()
        .find(|key| !["name", "version", "age", "locked"].contains(&key.as_str()))
    {
        return Err(format!(" has an unknown field {key:?}"));
    }
    let text = |field: &str| {
        entry
            .get(field)
            .and_then(serde_json::Value::as_str)
            .map(ToString::to_string)
            .ok_or_else(|| format!(".{field} is missing"))
    };
    let age = entry
        .get("age")
        .and_then(serde_json::Value::as_u64)
        .and_then(|age| u32::try_from(age).ok())
        .ok_or(".age is missing or too large")?;
    let locked = match entry.get("locked") {
        None => false,
        Some(serde_json::Value::Bool(true)) => true,
        Some(_) => return Err(".locked is only ever true".to_string()),
    };
    Ok(Aged {
        name: text("name")?,
        version: text("version")?,
        age,
        locked,
    })
}

/// An ages document into `out`: `crates` sorted by name and version, and
/// `locked` only when true.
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
    // Written as it goes, in CJSON's key order (E12).
    let mut text = String::new();
    text.push_str("{\"agm\":");
    cjson::write_string(AGES_FORMAT, &mut text);
    text.push_str(",\"crates\":[");
    for (at, aged) in sorted.into_iter().enumerate() {
        if at > 0 {
            text.push(',');
        }
        // Writing to a `String` cannot fail.
        let _ = write!(text, "{{\"age\":{}", aged.age);
        if aged.locked {
            text.push_str(",\"locked\":true");
        }
        text.push_str(",\"name\":");
        cjson::write_string(&aged.name, &mut text);
        text.push_str(",\"version\":");
        cjson::write_string(&aged.version, &mut text);
        text.push('}');
        out.write_all(text.as_bytes())?;
        text.clear();
    }
    text.push_str("],\"repository\":");
    cjson::write_string(repository, &mut text);
    text.push_str(",\"root\":");
    cjson::write_string(&root.to_hex(), &mut text);
    text.push('}');
    out.write_all(text.as_bytes())
}

/// Write the selection of `repository` for `agm plan` (A6).
///
/// The document is CJSON so it can be compared byte for byte: the
/// repository, then every selected version sorted by name and version. The
/// fetch index beside it has the blobs.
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

/// A selection document into `out`, as it goes, in CJSON's key order: not
/// built as a tree, as a full view selects millions of versions (E11).
fn write_selection(
    out: &mut dyn std::io::Write,
    repository: &str,
    selected: &[Selected],
    index: &[String],
) -> std::io::Result<()> {
    let mut text = String::new();
    text.push_str("{\"agm\":");
    cjson::write_string(SELECTION_FORMAT, &mut text);
    text.push_str(",\"crates\":[");
    for (at, selected) in selected.iter().enumerate() {
        if at > 0 {
            text.push(',');
        }
        selected_text(selected, &mut text);
        out.write_all(text.as_bytes())?;
        text.clear();
    }
    text.push_str("],\"index\":[");
    for (at, name) in index.iter().enumerate() {
        if at > 0 {
            text.push(',');
        }
        cjson::write_string(name, &mut text);
    }
    text.push_str("],\"repository\":");
    cjson::write_string(repository, &mut text);
    text.push('}');
    out.write_all(text.as_bytes())
}

/// One entry of a selection document, in CJSON: its keys in order.
fn selected_text(selected: &Selected, text: &mut String) {
    text.push('{');
    if let Some(age) = selected.ages.now {
        // Writing to a `String` cannot fail.
        let _ = write!(text, "\"age\":{age},");
    }
    text.push_str("\"cksum\":");
    cjson::write_string(&selected.cksum, text);
    if selected.ages.locked {
        text.push_str(",\"locked\":true");
    }
    text.push_str(",\"name\":");
    cjson::write_string(&selected.name, text);
    if let Some(age) = selected.ages.new {
        let _ = write!(text, ",\"new_age\":{age}");
    }
    text.push_str(",\"version\":");
    cjson::write_string(&selected.version, text);
    text.push('}');
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The streamed selection document is the CJSON of its tree (E11), and
    /// reads back as written: every optional field, and a name to escape.
    #[test]
    fn a_selection_is_written_as_its_cjson() {
        let entry = |name: &str, version: &str, now, new, locked| Selected {
            name: name.to_string(),
            version: version.to_string(),
            cksum: Hash::of(name.as_bytes()).to_hex(),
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

        let tree = serde_json::json!({
            "agm": SELECTION_FORMAT,
            "repository": "crates",
            "index": index,
            "crates": selected.iter().map(|s| {
                let mut object = serde_json::Map::new();
                object.insert("name".into(), s.name.clone().into());
                object.insert("version".into(), s.version.clone().into());
                object.insert("cksum".into(), s.cksum.clone().into());
                if let Some(age) = s.ages.now {
                    object.insert("age".into(), age.into());
                }
                if let Some(age) = s.ages.new {
                    object.insert("new_age".into(), age.into());
                }
                if s.ages.locked {
                    object.insert("locked".into(), true.into());
                }
                serde_json::Value::Object(object)
            }).collect::<Vec<_>>(),
        });
        assert_eq!(text, cjson::to_cjson(&tree).unwrap());
        let read = parse_selection(&text, "crates").unwrap();
        assert_eq!(read.selected, selected);
        assert_eq!(read.index, index);
    }

    /// A selection is read an entry at a time and checked against its
    /// format after (E12): a `cargo-selection/1` entry has no ages and is
    /// in both plans; one with an age is refused, as is a second-format
    /// entry in neither plan, and a malformed entry names its place.
    #[test]
    fn a_selection_entry_is_checked_against_its_format() {
        let cksum = Hash::of(b"a").to_hex();
        let first = format!(
            "{{\"agm\":\"cargo-selection/1\",\"crates\":[{{\"cksum\":\"{cksum}\",\"name\":\"a\",\"version\":\"1.0.0\"}}],\"repository\":\"r\"}}"
        );
        let read = parse_selection(&first, "r").unwrap();
        assert_eq!(
            read.selected[0].ages,
            Ages {
                now: Some(0),
                new: Some(0),
                locked: false
            }
        );
        assert_eq!(read.index, Vec::<String>::new());
        let aged = first.replace("{\"cksum\"", "{\"age\":1,\"cksum\"");
        assert_eq!(
            parse_selection(&aged, "r").unwrap_err(),
            "crates[0] has an unknown field \"age\""
        );
        let neither = first
            .replace("cargo-selection/1", "cargo-selection/2")
            .replace("\"repository\"", "\"index\":[],\"repository\"");
        assert_eq!(
            parse_selection(&neither, "r").unwrap_err(),
            "crates[0] is in neither plan"
        );
        let bad = neither.replace("{\"cksum\"", "{\"age\":-1,\"cksum\"");
        assert!(parse_selection(&bad, "r").is_err());
        let unknown = neither.replace(
            "{\"cksum\"",
            "{\"cksum\":\"x\",\"extra\":1,\"x\":0,\"cksum2\"",
        );
        assert!(parse_selection(&unknown, "r").is_err());
        let wrong = neither.replace("\"version\":\"1.0.0\"", "\"version\":1");
        assert_eq!(
            parse_selection(&wrong, "r").unwrap_err(),
            "crates[0].version is missing"
        );
    }

    /// The streamed ages document is the CJSON of its tree (E12), and
    /// reads back sorted.
    #[test]
    fn an_ages_document_is_written_as_its_cjson() {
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
        let tree = serde_json::json!({
            "agm": AGES_FORMAT,
            "repository": "crates",
            "root": root.to_hex(),
            "crates": [
                {"name": "a", "version": "1.0.0", "age": 0},
                {"name": "b\"", "version": "1.0.0", "age": 2, "locked": true},
            ],
        });
        assert_eq!(text, cjson::to_cjson(&tree).unwrap());
        let (read_root, read) = parse_ages(&text, "crates").unwrap();
        assert_eq!(read_root, root.to_hex());
        assert_eq!(read, vec![crates[1].clone(), crates[0].clone()]);
        let bad = text.replace("\"age\":2", "\"age\":true");
        assert_eq!(
            parse_ages(&bad, "crates").unwrap_err(),
            "crates[1].age is missing or too large"
        );
    }
}
