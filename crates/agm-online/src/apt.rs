//! `agm sync` for an `apt` upstream and its views (B4, B19; `docs/refs/apt.md`
//! §4; DESIGN §7.3; decision 38).
//!
//! For every suite of every archive of every view, in configuration order:
//!
//! 1. `dists/<suite>/InRelease`, verified against the upstream's keyring
//!    (`agm_sign::upstream`, `sqv`'s policy), then parsed;
//! 2. `Release` and `Release.gpg`, served beside it: `Release` must be the
//!    text `InRelease` signs, and `Release.gpg` must verify over it. An
//!    archive that has neither is fine; one that has them must agree;
//! 3. every index [`agm_src_apt::select_indexes`] chooses for the view's
//!    components, architectures and kinds: one variant each, the first
//!    listed one already in the store under the hash `Release` gives, or
//!    else the first upstream serves (the next one on a `404`), checked
//!    against that size and SHA-256.
//!
//! The views of one upstream share one run: a suite is verified once and a
//! URL asked once, however many views carry them.
//!
//! That is the metadata phase ([`metadata`], B23). It ends with each
//! view's `pool/` files: the closure of its pins in subset mode (B5), every
//! file its `Packages` indexes list in full mode. The data phase
//! ([`Pending::data`], B6), view by view, fetches the ones the store lacks,
//! many at once, each refused unless it hashes to the SHA-256 `Packages`
//! gives; they are found by that hash, so they stay out of the fetch index.
//!
//! Each view's selection is written to the online directory
//! (`selection/<id>.json`) for `agm plan` (B7) only when every one of its
//! suites synced and every one of its `pool/` files is in the store: a
//! failure leaves the previous selection as it was.
//! Nothing here reads a clock.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use agm_core::cjson;
use agm_core::store::Hash;
use agm_fetch::Engine;
use agm_src_apt::{IndexChoice, Kind, MAX_INDEX, parse_release, select_indexes};
use agm_src_http::{FetchIndex, Fetcher, IndexEntry};

use crate::config::{AptMode, AptRepository};
use crate::dir::Online;
use crate::error::{Error, FetchFailure};
use crate::kind::{Local, Missing, UpstreamSync};
use crate::sync::{Fetch, SyncReport, UrlJob, UrlResult, session};
use crate::upstream::{DistSet, Languages};

/// The format tag of an apt selection document.
pub(crate) const SELECTION_FORMAT: &str = "apt-selection/1";

/// What one sync of an apt upstream did: its fetches, once for all its
/// views, and one line per view.
#[derive(Debug, Default)]
pub struct Report {
    /// Files whose body was fetched.
    pub fetched: u64,
    /// Files the server said were unchanged.
    pub unchanged: u64,
    /// Indexes found in the store by the hash `Release` gives, not asked.
    pub known: u64,
    /// Listed variants upstream does not serve (`404`), passed over.
    pub missing_variants: u64,
    /// `pool/` files fetched (B6).
    pub pool_fetched: u64,
    /// Their bytes.
    pub pool_bytes: u64,
    /// `pool/` files the views list that the store already held.
    pub pool_known: u64,
    /// The views, in configuration order.
    pub views: Vec<ViewReport>,
    /// One message per suite or index that failed, each once.
    pub failed: Vec<String>,
}

/// What one sync gave one view.
#[derive(Debug, Default)]
pub struct ViewReport {
    /// The view.
    pub id: String,
    /// Suites synced.
    pub suites: u64,
    /// Indexes carried.
    pub indexes: u64,
    /// Whether the view is a subset (B5).
    pub subset: bool,
    /// The `pool/` files of the view: the packages the closure selects in
    /// subset mode, every one its `Packages` list in full mode.
    pub packages: u64,
    /// Their size in bytes.
    pub package_bytes: u64,
    /// With `sources`: the files of every source package its `Sources`
    /// indexes list in full mode (B26), of the source packages of the
    /// selected binaries and their `Built-Using` in subset mode (B22),
    /// once each.
    pub sources: u64,
    /// Their size in bytes.
    pub source_bytes: u64,
    /// In subset mode: relationships nothing in the dist set satisfies.
    pub unresolved: Vec<String>,
    /// In subset mode, with `sources`: source packages of selected
    /// binaries that no `Sources` of the dist set lists (B22).
    pub missing_sources: Vec<String>,
    /// In subset mode, with `sources`: `Built-Using` versions no `Sources`
    /// of the dist set lists any more (B22), reported, not fetched.
    pub missing_built_using: Vec<String>,
    /// Whether its selection was written: none of its suites failed.
    pub saved: bool,
    /// Notes for the operator, such as a wish dropped (I12).
    pub notes: Vec<String>,
}

impl Report {
    /// The upstream's line.
    #[must_use]
    pub fn summary(&self) -> String {
        let mut text = format!(
            "{} fetched, {} unchanged, {} already in the store",
            self.fetched, self.unchanged, self.known
        );
        if self.missing_variants > 0 {
            let _ = write!(
                text,
                ", {} listed variants not served upstream",
                self.missing_variants
            );
        }
        if self.pool_fetched + self.pool_known > 0 {
            let _ = write!(
                text,
                "; pool: {} fetched ({} bytes), {} already in the store",
                self.pool_fetched, self.pool_bytes, self.pool_known
            );
        }
        text
    }

    /// Note a failure, once: views that share a suite share its failures.
    fn fail(&mut self, message: String) {
        if !self.failed.contains(&message) {
            self.failed.push(message);
        }
    }
}

impl ViewReport {
    /// The view's line.
    #[must_use]
    pub fn summary(&self) -> String {
        let mut text = format!("{} suites, {} indexes", self.suites, self.indexes);
        if self.packages > 0 {
            let _ = write!(
                text,
                "; {}{} packages, {} bytes",
                if self.subset { "subset of " } else { "" },
                self.packages,
                self.package_bytes
            );
        }
        if self.sources > 0 {
            let _ = write!(
                text,
                "; {} source files, {} bytes",
                self.sources, self.source_bytes
            );
        }
        if !self.unresolved.is_empty() {
            let _ = write!(
                text,
                ", {} relationships unsatisfied in the dist set (first: {})",
                self.unresolved.len(),
                self.unresolved[0]
            );
        }
        for (missing, what) in [
            (&self.missing_sources, "source packages"),
            (&self.missing_built_using, "Built-Using versions"),
        ] {
            if let Some(first) = missing.first() {
                let _ = write!(
                    text,
                    ", {} {what} no Sources lists (first: {first})",
                    missing.len()
                );
            }
        }
        if !self.saved {
            text.push_str("; failed, its selection is unchanged");
        }
        text
    }
}

/// One file of a suite, as the selection records it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct File {
    /// The path below `dists/<suite>/`.
    path: String,
    /// Its SHA-256, lowercase hex.
    sha256: String,
    /// Its size in bytes.
    size: u64,
    /// The index kind, when it is an index: the closure reads `Packages`,
    /// a full view's `pool/` list reads `Packages` and `Sources` (B26).
    index: Option<Kind>,
}

/// One synced suite.
#[derive(Debug)]
struct Suite {
    /// The index of its dist set in the repository's.
    set: usize,
    archive: String,
    name: String,
    files: Vec<File>,
    /// In subset mode, the `pool/` files the closure selects from this
    /// suite's indexes (path: the `Filename` field), sorted.
    pool: Vec<File>,
}

/// A verified `InRelease`, with the `Release` and `Release.gpg` beside it.
#[derive(Clone)]
struct Verified {
    release: agm_src_apt::ReleaseFile,
    files: Vec<File>,
}

/// The state of one upstream's sync, shared by its views: every URL is
/// asked once, and every `InRelease` verified once.
struct Run<'a> {
    online: &'a Online,
    fetch: &'a Fetch<'a>,
    keyring: Vec<u8>,
    index: FetchIndex,
    /// What each URL asked gave: its hash and size, `None` for a `404`, or
    /// why it failed.
    asked: BTreeMap<String, Result<Option<(Hash, u64)>, Error>>,
    /// Each `dists/<suite>` verified, or why it failed.
    verified: BTreeMap<String, Result<Verified, Error>>,
    /// Each index carried, by its `dists/<suite>/<base>`: the variant
    /// taken, or why none was.
    carried: BTreeMap<String, Result<File, Error>>,
    /// The first failure of this machine: it ends the sync (R82).
    local: Option<Error>,
    report: Report,
}

/// Sync the apt upstream of `views` (B4, B19): both phases in a row, the
/// views in the order given. `agm sync` runs the phases itself, across
/// upstreams (B23).
///
/// # Errors
/// As [`metadata`] and [`Pending::data`].
pub fn sync(
    online: &Online,
    upstream: &str,
    views: &[&AptRepository],
    engine: &Engine<impl Fetcher>,
) -> Result<Report, Error> {
    session(online, engine, None, async |fetch| {
        let mut pending = read_metadata(online, upstream, views, fetch).await?;
        for view in views {
            pending.data(online, &view.id, fetch).await?;
        }
        Ok(pending.finish())
    })
}

/// The metadata phase of the apt upstream of `views` (B23): every suite
/// verified and every index carried, once for all the views (B19), then
/// each view's `pool/` files. A view whose suite or index failed, or whose
/// subset could not be closed, is a failure in the report and has no data
/// phase.
///
/// # Errors
/// Returns an error when the keyring, the fetch index or the
/// store cannot be read, or the fetch index written.
pub fn metadata(
    online: &Online,
    upstream: &str,
    views: &[&AptRepository],
    engine: &Engine<impl Fetcher>,
) -> Result<Pending, Error> {
    session(online, engine, None, async |fetch| {
        read_metadata(online, upstream, views, fetch).await
    })
}

/// [`metadata`], through the sync's [`Fetch`].
///
/// # Errors
/// As [`metadata`].
async fn read_metadata(
    online: &Online,
    upstream: &str,
    views: &[&AptRepository],
    fetch: &Fetch<'_>,
) -> Result<Pending, Error> {
    let Some(first) = views.first() else {
        return Ok(Pending::default());
    };
    // Every view takes the keyring of its upstream.
    let keyring = read_keyring(online, first)?;
    let keyring_file = File {
        path: agm_src_apt::KEYRING_LEAF.to_string(),
        sha256: Hash::of(&keyring).to_hex(),
        size: keyring.len() as u64,
        index: None,
    };
    let mut run = Run {
        online,
        fetch,
        keyring,
        index: online.fetch_index(upstream),
        asked: BTreeMap::new(),
        verified: BTreeMap::new(),
        carried: BTreeMap::new(),
        local: None,
        report: Report::default(),
    };
    run.prefetch(views).await;
    let mut synced = Vec::with_capacity(views.len());
    for view in views {
        synced.push(run.view(view).await);
    }
    online.save_fetch_index(&mut run.index)?;
    if let Some(error) = run.local {
        return Err(error);
    }
    let mut report = run.report;
    let mut closed = BTreeMap::new();
    for (view, (mut view_report, suites)) in views.iter().zip(synced) {
        if let Some(mut suites) = suites {
            let failures = report.failed.len();
            // An index that cannot be read fails this view only.
            let listed = match view.mode {
                AptMode::Subset => subset(online, view, &mut suites, &mut view_report, &mut report),
                AptMode::Full => full(online, &mut suites, &mut view_report, None),
                AptMode::Newest(versions) => full(
                    online,
                    &mut suites,
                    &mut view_report,
                    Some(usize::try_from(versions).unwrap_or(usize::MAX)),
                ),
            };
            if let Err(error) = listed {
                if error.is_local() {
                    return Err(error);
                }
                report.fail(format!("{}: {error}", view.id));
            }
            if report.failed.len() == failures {
                closed.insert(view.id.clone(), ((*view).clone(), suites));
            }
        }
        report.views.push(view_report);
    }
    Ok(Pending {
        report,
        views: closed,
        keyring: Some(keyring_file),
    })
}

/// The keyring of `repository`'s upstream, as configured: a path below the
/// online directory, or absolute; bounded.
fn read_keyring(online: &Online, repository: &AptRepository) -> Result<Vec<u8>, Error> {
    let path = if repository.keyring.is_absolute() {
        repository.keyring.clone()
    } else {
        online.dir.join(&repository.keyring)
    };
    agm_core::fsio::read_bounded(&path, agm_sign::upstream::MAX_KEYRING as u64)
        .map_err(|error| Error::Config(format!("keyring {}: {error}", path.display())))
}

/// An apt upstream between the phases (B23): the report so far, and each
/// view whose metadata is complete, with its suites and `pool/` files.
#[derive(Default)]
pub struct Pending {
    /// The report so far.
    report: Report,
    /// The views, by id.
    views: BTreeMap<String, (AptRepository, Vec<Suite>)>,
    /// The keyring the suites were verified against, which the selection
    /// records (B16); `None` when there was no view.
    keyring: Option<File>,
}

impl Pending {
    /// The report so far: what the metadata phase found.
    #[must_use]
    pub fn report(&self) -> &Report {
        &self.report
    }

    /// The `pool/` files the views list that the store lacks, each counted
    /// once by its SHA-256: their bytes and their number.
    ///
    /// # Errors
    /// Returns an error when the store cannot be read.
    pub fn missing(&self, online: &Online) -> Result<(u64, u64), Error> {
        let mut missing: BTreeMap<&str, u64> = BTreeMap::new();
        for (_, suites) in self.views.values() {
            for file in suites.iter().flat_map(|suite| &suite.pool) {
                if !missing.contains_key(file.sha256.as_str()) && !in_store(online, file)? {
                    missing.insert(&file.sha256, file.size);
                }
            }
        }
        Ok((
            missing.values().sum(),
            u64::try_from(missing.len()).unwrap_or(u64::MAX),
        ))
    }

    /// The data phase of the view `id` (B6): every `pool/` file it lists
    /// that the store lacks, one URL per SHA-256, many at once, each
    /// refused unless it hashes to the `Packages` SHA-256; then its
    /// selection, saved. A file that fails fails this view only, which
    /// keeps its previous selection: a `404` says upstream moved since its
    /// indexes were read.
    ///
    /// # Errors
    /// Returns an error when the store cannot be read or the
    /// selection written. A view that fails is in the report instead.
    pub(crate) async fn data(
        &mut self,
        online: &Online,
        id: &str,
        fetch: &Fetch<'_>,
    ) -> Result<(), Error> {
        let Some((view, suites)) = self.views.remove(id) else {
            return Ok(());
        };
        let mut jobs = Vec::new();
        let mut hashes = BTreeSet::new();
        for suite in &suites {
            for file in &suite.pool {
                if !hashes.insert(file.sha256.as_str()) {
                    continue;
                }
                if in_store(online, file)? {
                    self.report.pool_known += 1;
                    continue;
                }
                let expected = Hash::from_hex(&file.sha256)
                    .map_err(|error| Error::upstream(&file.path, error))?;
                jobs.push((
                    UrlJob {
                        url: format!("{}/{}", suite.archive, file.path),
                        previous: None,
                        expected: Some(expected),
                        expected_size: None,
                        signed: None,
                    },
                    file.size,
                ));
            }
        }
        let (jobs, sizes): (Vec<UrlJob>, Vec<u64>) = jobs.into_iter().unzip();
        let results = fetch.urls(&jobs).await;
        let mut failed = Vec::new();
        for ((job, size), result) in jobs.iter().zip(sizes).zip(results) {
            match result {
                Ok(_) => {
                    self.report.pool_fetched += 1;
                    self.report.pool_bytes += size;
                }
                Err(error) if error.is_local() => return Err(error),
                Err(Error::Fetch(FetchFailure {
                    status: Some(404), ..
                })) => failed.push(format!(
                    "{}: 404 Not Found: upstream moved since its indexes were read",
                    job.url
                )),
                Err(error) => failed.push(format!("{}: {error}", job.url)),
            }
        }
        let saved = failed.is_empty();
        if saved && let Some(keyring) = &self.keyring {
            save_selection(online, &view, &suites, keyring)?;
        } else {
            self.report.fail(format!(
                "{id}: {} pool files failed, the first {}; its previous selection stays",
                failed.len(),
                failed[0]
            ));
        }
        if let Some(view_report) = self.report.views.iter_mut().find(|view| view.id == id) {
            view_report.saved = saved;
        }
        Ok(())
    }

    /// The report, once every view had its data phase.
    #[must_use]
    pub fn finish(self) -> Report {
        self.report
    }
}

/// The [`UpstreamSync`] of an apt upstream and its views (R59).
pub(crate) struct Adapter<'a> {
    /// The upstream id.
    upstream: &'a str,
    /// Its views, in configuration order.
    views: Vec<&'a AptRepository>,
    /// What the metadata phase left for the data phase.
    pending: Pending,
}

impl<'a> Adapter<'a> {
    /// The adapter of the upstream `upstream`, whose views are `views`.
    pub(crate) fn new(upstream: &'a str, views: Vec<&'a AptRepository>) -> Self {
        Self {
            upstream,
            views,
            pending: Pending::default(),
        }
    }
}

impl UpstreamSync for Adapter<'_> {
    fn metadata<'a>(
        &'a mut self,
        online: &'a Online,
        fetch: &'a Fetch<'a>,
        _: jiff::Timestamp,
    ) -> Local<'a, Result<(), Error>> {
        Box::pin(async move {
            self.pending = read_metadata(online, self.upstream, &self.views, fetch).await?;
            Ok(())
        })
    }

    fn missing(&self, online: &Online) -> Result<Missing, Error> {
        let (bytes, _) = self.pending.missing(online)?;
        Ok(Missing { bytes, unknown: 0 })
    }

    fn data<'a>(
        &'a mut self,
        online: &'a Online,
        fetch: &'a Fetch<'a>,
        view: &'a str,
    ) -> Local<'a, Result<(), Error>> {
        Box::pin(self.pending.data(online, view, fetch))
    }

    fn finish(self: Box<Self>, report: &mut SyncReport) {
        let apt = self.pending.finish();
        report.fetched += apt.fetched + apt.pool_fetched;
        report.unchanged += apt.unchanged;
        report
            .notes
            .push(format!("upstream {}: {}", self.upstream, apt.summary()));
        for view in &apt.views {
            report
                .notes
                .push(format!("{}: {}", view.id, view.summary()));
            report
                .notes
                .extend(view.notes.iter().map(|note| format!("{}: {note}", view.id)));
        }
        report.failed.extend(apt.failed);
    }

    fn plan(&self, online: &Online, view: &str) -> Result<crate::release::Built, Error> {
        let repository = self
            .views
            .iter()
            .find(|repository| repository.id == view)
            .ok_or_else(|| Error::Config(format!("{view}: not a view of {}", self.upstream)))?;
        plan(online, repository)
    }
}

/// Whether the store holds `file` by its SHA-256, at its size.
fn in_store(online: &Online, file: &File) -> Result<bool, Error> {
    let hash = Hash::from_hex(&file.sha256).map_err(|error| Error::upstream(&file.path, error))?;
    Ok(online.store.size(&hash)? == Some(file.size))
}

/// The `pool/` files of a full view: every file its suites' `Packages`
/// indexes list, once per suite (an `Architecture: all` package is in
/// every architecture's index), and every file of every source package its
/// `Sources` indexes list, when the view keeps `sources` (B26).
fn full(
    online: &Online,
    suites: &mut [Suite],
    view: &mut ViewReport,
    newest: Option<usize>,
) -> Result<(), Error> {
    for suite in suites.iter_mut() {
        let mut sources = Vec::new();
        for file in &suite.files {
            let where_ = format!("{}/dists/{}/{}", suite.archive, suite.name, file.path);
            match file.index {
                Some(Kind::Packages) => {
                    let mut entries = packages(online, file, &where_)?;
                    if let Some(versions) = newest {
                        entries = agm_src_apt::newest(
                            &entries,
                            versions,
                            |entry| entry.package.as_str(),
                            |entry| entry.version.as_str(),
                        )
                        .into_iter()
                        .cloned()
                        .collect();
                    }
                    for entry in entries {
                        suite.pool.push(File {
                            path: entry.filename,
                            sha256: entry.sha256,
                            size: entry.size,
                            index: None,
                        });
                    }
                }
                Some(Kind::Sources) => {
                    let mut entries = source_entries(online, file, &where_)?;
                    if let Some(versions) = newest {
                        entries = agm_src_apt::newest(
                            &entries,
                            versions,
                            |entry| entry.package.as_str(),
                            |entry| entry.version.as_str(),
                        )
                        .into_iter()
                        .cloned()
                        .collect();
                    }
                    for entry in entries {
                        for source in &entry.files {
                            sources.push(File {
                                path: entry.path(source),
                                sha256: source.sha256.clone(),
                                size: source.size,
                                index: None,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        suite.pool.sort_by(|left, right| left.path.cmp(&right.path));
        suite.pool.dedup();
        sources.sort_by(|left, right| left.path.cmp(&right.path));
        sources.dedup();
        view.packages += u64::try_from(suite.pool.len()).unwrap_or(u64::MAX);
        view.package_bytes += suite.pool.iter().map(|file| file.size).sum::<u64>();
        view.sources += u64::try_from(sources.len()).unwrap_or(u64::MAX);
        view.source_bytes += sources.iter().map(|file| file.size).sum::<u64>();
        suite.pool.extend(sources);
        suite.pool.sort_by(|left, right| left.path.cmp(&right.path));
    }
    Ok(())
}

/// The text of the index `file`, read from the store and decompressed.
fn index_text(online: &Online, file: &File, where_: &str) -> Result<String, Error> {
    let hash = Hash::from_hex(&file.sha256).map_err(|error| Error::upstream(&file.path, error))?;
    let text = agm_src_apt::decompress(&file.path, &blob(online, &hash)?, MAX_INDEX)
        .map_err(|error| Error::upstream(where_, error))?;
    String::from_utf8(text).map_err(|error| Error::upstream(where_, error))
}

/// The entries of the `Sources` index `file`, read from the store (B26).
fn source_entries(
    online: &Online,
    file: &File,
    where_: &str,
) -> Result<Vec<agm_src_apt::SourceEntry>, Error> {
    agm_src_apt::parse_sources(&index_text(online, file, where_)?)
        .map_err(|error| Error::upstream(where_, error))
}

/// The entries of the `Packages` index `file`, read from the store.
fn packages(
    online: &Online,
    file: &File,
    where_: &str,
) -> Result<Vec<agm_src_apt::PackageEntry>, Error> {
    agm_src_apt::parse_packages(&index_text(online, file, where_)?)
        .map_err(|error| Error::upstream(where_, error))
}

impl Run<'_> {
    /// The suites of `view`, from the run's state; `None` when one failed.
    async fn view(&mut self, view: &AptRepository) -> (ViewReport, Option<Vec<Suite>>) {
        let mut report = ViewReport {
            id: view.id.clone(),
            subset: view.mode == AptMode::Subset,
            ..ViewReport::default()
        };
        let mut suites = Vec::new();
        let mut complete = true;
        for (set, dist_set) in view.dist_sets.iter().enumerate() {
            for archive in &dist_set.archives {
                for suite in &archive.suites {
                    match self.suite(dist_set, &archive.url, suite).await {
                        Ok((files, indexes)) => {
                            report.suites += 1;
                            report.indexes += indexes;
                            suites.push(Suite {
                                set,
                                archive: archive.url.clone(),
                                name: suite.clone(),
                                files,
                                pool: Vec::new(),
                            });
                        }
                        Err(()) => complete = false,
                    }
                }
            }
        }
        (report, complete.then_some(suites))
    }

    /// Report that `what` failed with `error`, or keep the error for the end
    /// of the run when this machine is at fault.
    fn fail(&mut self, what: &str, error: Error) {
        if error.is_local() {
            self.local.get_or_insert(error);
        } else {
            self.report.fail(format!("{what}: {error}"));
        }
    }

    /// The files of one suite as `dist_set` carries it, and how many are
    /// indexes; `Err` when the suite or one of them failed, which the
    /// report says.
    async fn suite(
        &mut self,
        dist_set: &DistSet,
        archive: &str,
        suite: &str,
    ) -> Result<(Vec<File>, u64), ()> {
        let dists = format!("{archive}/dists/{suite}");
        let verified = match self.verify(&dists).await {
            Ok(verified) => verified,
            Err(error) => {
                self.fail(&format!("{archive} {suite}"), error);
                return Err(());
            }
        };
        let mut files = verified.files;
        let mut indexes = 0;
        let mut complete = true;
        for choice in select_indexes(
            &verified.release,
            &dist_set.components,
            &dist_set.arch,
            dist_set.indexes,
        ) {
            if choice.kind == Kind::Translation && !translated(&choice.base, &dist_set.languages) {
                continue;
            }
            let key = format!("{dists}/{}", choice.base);
            let carried = if let Some(carried) = self.carried.get(&key) {
                carried.clone()
            } else {
                let carried = self.index_file(&dists, &choice).await;
                self.carried.insert(key.clone(), carried.clone());
                carried
            };
            match carried {
                Ok(mut file) => {
                    file.index = Some(choice.kind);
                    indexes += 1;
                    files.push(file);
                }
                Err(error) => {
                    self.fail(&key, error);
                    complete = false;
                }
            }
        }
        files.sort_by(|left, right| left.path.cmp(&right.path));
        if complete {
            Ok((files, indexes))
        } else {
            Err(())
        }
    }

    /// `InRelease` of `dists`, verified against the keyring, and `Release`
    /// and `Release.gpg` when served: once per run.
    async fn verify(&mut self, dists: &str) -> Result<Verified, Error> {
        if let Some(verified) = self.verified.get(dists) {
            return verified.clone();
        }
        let verified = self.verify_now(dists).await;
        self.verified.insert(dists.to_string(), verified.clone());
        verified
    }

    async fn verify_now(&mut self, dists: &str) -> Result<Verified, Error> {
        let mut files = Vec::new();
        let in_release = self
            .fetch(&format!("{dists}/InRelease"))
            .await?
            .ok_or_else(|| Error::upstream(format!("{dists}/InRelease"), "not served"))?;
        let signed = blob(self.online, &in_release.0)?;
        let (text, _signers) = agm_sign::upstream::verify_cleartext(&signed, &self.keyring)
            .map_err(|error| Error::upstream("InRelease", error))?;
        let release = parse_release(&text).map_err(|error| Error::upstream("InRelease", error))?;
        files.push(file("InRelease", &in_release));

        // `Release` and `Release.gpg`, for clients that ask for them: the
        // same publication as `InRelease`, or the sync is retried.
        if let Some(plain) = self.fetch(&format!("{dists}/Release")).await? {
            if blob(self.online, &plain.0)? != text.as_bytes() {
                return Err(Error::upstream(
                    "Release",
                    "not the text InRelease signs: the archive changed during the sync; sync \
                     again",
                ));
            }
            files.push(file("Release", &plain));
            if let Some(signature) = self.fetch(&format!("{dists}/Release.gpg")).await? {
                agm_sign::upstream::verify_detached_upstream(
                    &blob(self.online, &signature.0)?,
                    text.as_bytes(),
                    &self.keyring,
                )
                .map_err(|error| Error::upstream("Release.gpg", error))?;
                files.push(file("Release.gpg", &signature));
            }
        }
        Ok(Verified { release, files })
    }

    /// The first variant of `choice` that is in the store or that upstream
    /// serves, checked against `Release`.
    async fn index_file(&mut self, dists: &str, choice: &IndexChoice) -> Result<File, Error> {
        for variant in &choice.variants {
            let listed = File {
                path: variant.path.clone(),
                sha256: variant.sha256.clone(),
                size: variant.size,
                index: None,
            };
            // Found by its published hash: nothing to ask (B19), unless it
            // was asked ahead in this run (B25).
            let url = format!("{dists}/{}", variant.path);
            let hash = Hash::from_hex(&variant.sha256)
                .map_err(|error| Error::upstream(&variant.path, error))?;
            if !self.asked.contains_key(&url)
                && self.online.store.size(&hash)? == Some(variant.size)
            {
                self.report.known += 1;
                return Ok(listed);
            }
            let Some((hash, size)) = self.fetch(&url).await? else {
                continue;
            };
            if hash.to_hex() != variant.sha256 || size != variant.size {
                return Err(Error::upstream(
                    &variant.path,
                    format!(
                        "not the file Release lists (size {size}, listed {})",
                        variant.size
                    ),
                ));
            }
            return Ok(listed);
        }
        Err(Error::upstream(
            &choice.base,
            "no variant Release lists is served",
        ))
    }

    /// Fetch `url` into the store, once per run: its hash and size, or
    /// `None` on a `404`.
    async fn fetch(&mut self, url: &str) -> Result<Option<(Hash, u64)>, Error> {
        if let Some(asked) = self.asked.get(url) {
            return asked.clone();
        }
        let asked = self.fetch_now(url).await;
        self.asked.insert(url.to_string(), asked.clone());
        asked
    }

    async fn fetch_now(&mut self, url: &str) -> Result<Option<(Hash, u64)>, Error> {
        let previous = self.index.get(url)?;
        let result = self.fetch.url_status(previous.as_ref(), url).await;
        self.record(url, previous, result)
    }

    /// Ask what the views will ask first, many at once (B25, DESIGN §3.5),
    /// into the run's cache, where [`Self::view`] then finds it: every
    /// suite's `InRelease` and `Release`, then `Release.gpg` beside each
    /// `Release` served, then the first variant of every index that is
    /// not in the store. A variant that is `404` is followed by the next
    /// one later, one at a time, as before; nothing is asked that the
    /// views would not ask.
    async fn prefetch(&mut self, views: &[&AptRepository]) {
        let mut suites: Vec<(&DistSet, String)> = Vec::new();
        for view in views {
            for dist_set in &view.dist_sets {
                for archive in &dist_set.archives {
                    for suite in &archive.suites {
                        suites.push((dist_set, format!("{}/dists/{suite}", archive.url)));
                    }
                }
            }
        }
        let mut dists: Vec<&str> = suites.iter().map(|(_, dists)| dists.as_str()).collect();
        dists.sort_unstable();
        dists.dedup();
        self.fetch_batch(
            dists
                .iter()
                .flat_map(|dists| [format!("{dists}/InRelease"), format!("{dists}/Release")])
                .collect(),
        )
        .await;
        self.fetch_batch(
            dists
                .iter()
                .filter(|dists| {
                    matches!(
                        self.asked.get(&format!("{dists}/Release")),
                        Some(Ok(Some(_)))
                    )
                })
                .map(|dists| format!("{dists}/Release.gpg"))
                .collect(),
        )
        .await;
        // One URL per published hash: the same index under another archive
        // is then found in the store, as without the batch (B19).
        let mut urls = Vec::new();
        let mut hashes = BTreeSet::new();
        for (dist_set, dists) in &suites {
            let Ok(verified) = self.verify(dists).await else {
                continue;
            };
            for choice in select_indexes(
                &verified.release,
                &dist_set.components,
                &dist_set.arch,
                dist_set.indexes,
            ) {
                if choice.kind == Kind::Translation
                    && !translated(&choice.base, &dist_set.languages)
                {
                    continue;
                }
                let Some(variant) = choice.variants.first() else {
                    continue;
                };
                let known = Hash::from_hex(&variant.sha256).is_ok_and(|hash| {
                    matches!(self.online.store.size(&hash), Ok(Some(size)) if size == variant.size)
                });
                if !known && hashes.insert(variant.sha256.clone()) {
                    urls.push(format!("{dists}/{}", variant.path));
                }
            }
        }
        self.fetch_batch(urls).await;
    }

    /// Fetch each of `urls` not asked yet, at once, into the run's cache.
    async fn fetch_batch(&mut self, mut urls: Vec<String>) {
        urls.sort_unstable();
        urls.dedup();
        urls.retain(|url| !self.asked.contains_key(url));
        let mut jobs = Vec::with_capacity(urls.len());
        for url in urls {
            match self.index.get(&url) {
                Ok(previous) => jobs.push(UrlJob {
                    previous,
                    url,
                    expected: None,
                    expected_size: None,
                    signed: None,
                }),
                // Recorded as the URL's answer, as a failed fetch is.
                Err(error) => {
                    self.asked.insert(url, Err(error.into()));
                }
            }
        }
        let results = self.fetch.urls(&jobs).await;
        for (job, result) in jobs.into_iter().zip(results) {
            let asked = self.record(&job.url, job.previous, result);
            self.asked.insert(job.url, asked);
        }
    }

    /// What one answer means for the run: counted, and indexed when new.
    fn record(
        &mut self,
        url: &str,
        previous: Option<IndexEntry>,
        result: UrlResult,
    ) -> Result<Option<(Hash, u64)>, Error> {
        match result {
            Ok(Some(entry)) => {
                self.report.fetched += 1;
                let found = (entry.sha256, entry.size);
                self.index.insert(entry);
                Ok(Some(found))
            }
            Ok(None) => {
                self.report.unchanged += 1;
                let entry =
                    previous.ok_or_else(|| Error::state(url, "unchanged, but never fetched"))?;
                Ok(Some((entry.sha256, entry.size)))
            }
            Err(Error::Fetch(FetchFailure {
                status: Some(404), ..
            })) => {
                self.report.missing_variants += 1;
                Ok(None)
            }
            Err(Error::Fetch(failure)) => Err(Error::Fetch(FetchFailure {
                message: format!("{url}: {}", failure.message),
                ..failure
            })),
            Err(error) => Err(error),
        }
    }
}

/// Select the subset (B5): in each dist set, the closure of the pins over
/// its suites' `Packages` indexes (`agm_src_apt::closure`). A pin a dist set
/// does not have fails the view; a relationship nothing satisfies is
/// reported.
fn subset(
    online: &Online,
    repository: &AptRepository,
    suites: &mut [Suite],
    view: &mut ViewReport,
    report: &mut Report,
) -> Result<(), Error> {
    for (set, dist_set) in repository.dist_sets.iter().enumerate() {
        let members: Vec<usize> = (0..suites.len())
            .filter(|&at| suites[at].set == set)
            .collect();
        let label = match &dist_set.release {
            Some(release) => format!("{} release {release}", repository.id),
            None => repository.id.clone(),
        };
        dist_set_subset(online, repository, &label, suites, &members, view, report)?;
    }
    for suite in suites.iter_mut() {
        suite.pool.sort_by(|left, right| left.path.cmp(&right.path));
        suite.pool.dedup();
    }
    Ok(())
}

/// The pins of this run over one dist set: the configured ones, then the
/// packages a site wished for (I12, protocol §10) that the dist set lists;
/// one it does not is a note, not a failure.
fn run_pins(
    online: &Online,
    repository: &AptRepository,
    label: &str,
    universe: &[Vec<agm_src_apt::PackageEntry>],
    view: &mut ViewReport,
) -> Vec<String> {
    let mut pins = repository.pins.clone();
    for name in online.asked.apt.get(&repository.id).into_iter().flatten() {
        if universe
            .iter()
            .flatten()
            .any(|entry| entry.package == *name)
        {
            pins.push(name.clone());
        } else {
            view.notes.push(format!(
                "the wish for {name} is dropped: {label} lists no package of that name"
            ));
        }
    }
    pins
}

/// The closure of the pins over one dist set: the suites at `members`.
fn dist_set_subset(
    online: &Online,
    repository: &AptRepository,
    label: &str,
    suites: &mut [Suite],
    members: &[usize],
    view: &mut ViewReport,
    report: &mut Report,
) -> Result<(), Error> {
    let mut universe = Vec::with_capacity(members.len());
    for suite in members.iter().map(|&at| &suites[at]) {
        let mut entries = Vec::new();
        for file in suite
            .files
            .iter()
            .filter(|file| file.index == Some(Kind::Packages))
        {
            let where_ = format!("{}/dists/{}/{}", suite.archive, suite.name, file.path);
            entries.extend(packages(online, file, &where_)?);
        }
        universe.push(entries);
    }
    let pins = run_pins(online, repository, label, &universe, view);
    let mut closure =
        agm_src_apt::closure(&universe, &pins).map_err(|error| Error::selection(label, error))?;
    let sources = members
        .first()
        .is_some_and(|&first| repository.dist_sets[suites[first].set].indexes.sources);
    if repository.build_deps && sources {
        closure = build_closure(
            online,
            (repository, &pins),
            label,
            suites,
            members,
            &universe,
            &closure,
        )?;
    }
    for pin in &closure.missing_pins {
        report.fail(format!(
            "{label}: pin {pin:?}: no package of the dist set has that name"
        ));
    }
    for &(suite, index) in &closure.selected {
        let entry = &universe[suite][index];
        view.packages += 1;
        view.package_bytes += entry.size;
        suites[members[suite]].pool.push(File {
            path: entry.filename.clone(),
            sha256: entry.sha256.clone(),
            size: entry.size,
            index: None,
        });
    }
    view.unresolved.extend(closure.unresolved);
    if sources {
        let binaries: Vec<&agm_src_apt::PackageEntry> = closure
            .selected
            .iter()
            .map(|&(suite, index)| &universe[suite][index])
            .collect();
        subset_sources(online, label, suites, members, &binaries, view)?;
    }
    Ok(())
}

/// The closure of a subset with `build_deps` (B29, DESIGN §7.3): the
/// pins' closure `runtime`, then the build dependencies of the source
/// packages of its binaries, for the dist set's architectures with no
/// build profile active, and `build-essential`, which `apt-get build-dep`
/// adds, closed together with the pins. One level: what building the
/// build dependencies needs is not carried.
fn build_closure(
    online: &Online,
    (repository, pins): (&AptRepository, &[String]),
    label: &str,
    suites: &[Suite],
    members: &[usize],
    universe: &[Vec<agm_src_apt::PackageEntry>],
    runtime: &agm_src_apt::Closure,
) -> Result<agm_src_apt::Closure, Error> {
    let sources = sources_of(online, suites, members)?;
    let binaries: Vec<&agm_src_apt::PackageEntry> = runtime
        .selected
        .iter()
        .map(|&(suite, index)| &universe[suite][index])
        .collect();
    let selection = agm_src_apt::select_sources(&binaries, &sources)
        .map_err(|error| Error::selection(label, error))?;
    let arch = &repository.dist_sets[suites[members[0]].set].arch;
    let mut groups = Vec::new();
    for &(suite, index) in &selection.selected {
        let entry = &sources[suite][index];
        for (text, names) in
            agm_src_apt::build_roots(entry, arch).map_err(|error| Error::selection(label, error))?
        {
            groups.push((
                format!("{} (source): Build-Depends {text}", entry.package),
                names,
            ));
        }
    }
    let mut pins = pins.to_vec();
    pins.push(BUILD_ESSENTIAL.to_string());
    let mut closure = agm_src_apt::closure_from(universe, &pins, &groups)
        .map_err(|error| Error::selection(label, error))?;
    // A dist set without `build-essential` (a vendor's) is reported, not
    // failed: the closure's pins are the configured ones.
    if closure
        .missing_pins
        .iter()
        .any(|pin| pin == BUILD_ESSENTIAL)
    {
        closure.missing_pins.retain(|pin| pin != BUILD_ESSENTIAL);
        closure
            .unresolved
            .push(format!("{BUILD_ESSENTIAL}: not in the dist set"));
        closure.unresolved.sort();
    }
    Ok(closure)
}

/// The package `apt-get build-dep` installs besides the build
/// dependencies (`APT::Build-Essential`, apt.conf(5)).
const BUILD_ESSENTIAL: &str = "build-essential";

/// The parsed `Sources` of each suite at `members`, every component.
fn sources_of(
    online: &Online,
    suites: &[Suite],
    members: &[usize],
) -> Result<Vec<Vec<agm_src_apt::SourceEntry>>, Error> {
    let mut sources = Vec::with_capacity(members.len());
    for suite in members.iter().map(|&at| &suites[at]) {
        let mut entries = Vec::new();
        for file in suite
            .files
            .iter()
            .filter(|file| file.index == Some(Kind::Sources))
        {
            let where_ = format!("{}/dists/{}/{}", suite.archive, suite.name, file.path);
            entries.extend(source_entries(online, file, &where_)?);
        }
        sources.push(entries);
    }
    Ok(sources)
}

/// The source packages of a subset's binaries `binaries` and of their
/// `Built-Using` (B22, DESIGN §7.3), looked up in the `Sources` indexes of
/// the dist set's suites at `members`, every component the view carries:
/// their files join the suite that lists them; what none lists is
/// reported.
fn subset_sources(
    online: &Online,
    label: &str,
    suites: &mut [Suite],
    members: &[usize],
    binaries: &[&agm_src_apt::PackageEntry],
    view: &mut ViewReport,
) -> Result<(), Error> {
    let sources = sources_of(online, suites, members)?;
    let selection = agm_src_apt::select_sources(binaries, &sources)
        .map_err(|error| Error::selection(label, error))?;
    let mut files = Vec::new();
    for &(suite, index) in &selection.selected {
        let entry = &sources[suite][index];
        for source in &entry.files {
            files.push((
                members[suite],
                File {
                    path: entry.path(source),
                    sha256: source.sha256.clone(),
                    size: source.size,
                    index: None,
                },
            ));
        }
    }
    // A file shared by two source versions (an `.orig.tar`) counts once.
    files.sort_by(|left, right| (left.0, &left.1.path).cmp(&(right.0, &right.1.path)));
    files.dedup();
    let mut counted = std::collections::BTreeSet::new();
    for (at, file) in files {
        if counted.insert(file.path.clone()) {
            view.sources += 1;
            view.source_bytes += file.size;
        }
        suites[at].pool.push(file);
    }
    view.missing_sources.extend(selection.missing);
    view.missing_built_using
        .extend(selection.missing_built_using);
    Ok(())
}

/// Whether the translation at `base`, `<component>/i18n/Translation-<lang>`,
/// is in `languages`.
fn translated(base: &str, languages: &Languages) -> bool {
    base.rsplit_once("/Translation-")
        .is_some_and(|(_, language)| languages.has(language))
}

/// A fetched file as the selection records it.
fn file(path: &str, fetched: &(Hash, u64)) -> File {
    File {
        path: path.to_string(),
        sha256: fetched.0.to_hex(),
        size: fetched.1,
        index: None,
    }
}

/// The bytes of a stored blob.
fn blob(online: &Online, hash: &Hash) -> Result<Vec<u8>, Error> {
    online
        .store
        .get(hash)?
        .ok_or_else(|| Error::state(format!("blob {hash}"), "not in the store"))
}

/// Write the selection of `repository` for `agm plan` (B7): its mode, and
/// every suite, sorted by archive and suite, with its files sorted by path
/// and its `pool/` files: the closure's in subset mode, all in full mode.
/// Fields in the order `apt-selection/1` declares (DESIGN §3.5, decision
/// 43).
fn save_selection(
    online: &Online,
    repository: &AptRepository,
    suites: &[Suite],
    keyring: &File,
) -> Result<(), Error> {
    #[derive(serde::Serialize)]
    struct Out<'a> {
        agm: &'a str,
        repository: &'a str,
        upstream: &'a str,
        mode: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        versions: Option<u32>,
        keyring: Signed<'a>,
        suites: Vec<SuiteOut<'a>>,
    }
    #[derive(serde::Serialize)]
    struct Signed<'a> {
        sha256: &'a str,
        size: u64,
    }
    #[derive(serde::Serialize)]
    struct SuiteOut<'a> {
        archive: &'a str,
        suite: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        release: Option<&'a str>,
        files: Vec<FileOut<'a>>,
        pool: Vec<FileOut<'a>>,
    }
    #[derive(serde::Serialize)]
    struct FileOut<'a> {
        path: &'a str,
        sha256: &'a str,
        size: u64,
    }
    fn files(files: &[File]) -> Vec<FileOut<'_>> {
        files
            .iter()
            .map(|file| FileOut {
                path: &file.path,
                sha256: &file.sha256,
                size: file.size,
            })
            .collect()
    }
    let mut sorted: Vec<&Suite> = suites.iter().collect();
    sorted.sort_by(|left, right| {
        (left.archive.as_str(), left.name.as_str())
            .cmp(&(right.archive.as_str(), right.name.as_str()))
    });
    let (mode, versions) = mode_fields(repository.mode);
    let document = Out {
        agm: SELECTION_FORMAT,
        repository: &repository.id,
        upstream: &repository.upstream,
        mode,
        versions,
        keyring: Signed {
            sha256: &keyring.sha256,
            size: keyring.size,
        },
        suites: sorted
            .into_iter()
            .map(|suite| SuiteOut {
                archive: &suite.archive,
                suite: &suite.name,
                release: repository.dist_sets[suite.set].release.as_deref(),
                files: files(&suite.files),
                pool: files(&suite.pool),
            })
            .collect(),
    };
    let path = online.selection_path(&repository.id);
    agm_core::fsio::write_atomic_with(&path, |out| {
        cjson::to_writer(out, &document).map_err(std::io::Error::other)
    })
    .map_err(|error| Error::io(format!("writing {}", path.display()), error))
}

/// The `mode` and `versions` a selection records for `mode`.
fn mode_fields(mode: AptMode) -> (&'static str, Option<u32>) {
    match mode {
        AptMode::Full => ("full", None),
        AptMode::Subset => ("subset", None),
        AptMode::Newest(versions) => ("newest", Some(versions)),
    }
}

/// `agm plan` for an apt view (B7): the snapshot of its selection, every
/// suite under its archive's base URL and every `also` name, with the
/// `by-hash` names of its indexes and its `pool/` files
/// (`agm_src_apt::plan_snapshot`); a root naming the upstream
/// and the suites served (protocol §3.1). The keyring travels with it at
/// each archive's base (`.agm-keyring`, B16): read from the configured
/// path, it must be the one the selection was verified against.
///
/// # Errors
/// Returns an error when the selection cannot be read or does
/// not match the configuration, or a file it names is not in the store.
pub(crate) fn plan(
    online: &Online,
    repository: &AptRepository,
) -> Result<crate::release::Built, Error> {
    use crate::release::{Built, Planned};
    let path = online.selection_path(&repository.id);
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Built::Skip(format!(
                "{}: nothing synced yet; run `agm sync`",
                repository.id
            )));
        }
        Err(error) => return Err(Error::io(format!("reading {}", path.display()), error)),
    };
    let where_ = path.display().to_string();
    // The upstream point is the hash of the selection's bytes, taken as
    // they are read.
    let mut hashing = Hashing {
        inner: file,
        hasher: Hash::hasher(),
    };
    let (suites, keyring) = read_selection(std::io::BufReader::new(&mut hashing), repository)
        .map_err(|error| Error::plan(&repository.id, format!("{where_}: {error}")))?;
    let (selection_hash, _) = hashing.hasher.finish();
    let bytes = read_keyring(online, repository)?;
    let hash = Hash::of(&bytes);
    if hash.to_hex() != keyring.sha256 {
        return Err(Error::plan(
            &repository.id,
            "the keyring changed since `agm sync` verified the suites; run `agm sync`",
        ));
    }
    online.store.insert(&hash, &bytes)?;
    let planned = agm_src_apt::plan_snapshot(&suites, Some(&keyring))
        .map_err(|error| Error::plan(&repository.id, error))?;
    let mut files = Vec::with_capacity(planned.len());
    for file in planned {
        let hash = Hash::from_hex(&file.sha256).map_err(|error| Error::state(&where_, error))?;
        let held = online.store.size(&hash)?;
        if held != Some(file.size) {
            return Err(Error::plan(
                &repository.id,
                format!(
                    "{} is not in the store; run `agm sync` before `agm plan`",
                    file.path
                ),
            ));
        }
        files.push(agm_core::build::SnapshotFile {
            path: file.path,
            hash,
            size: file.size,
        });
    }
    let pool: usize = suites.iter().map(|suite| suite.pool.len()).sum();
    Ok(Built::Go(Planned {
        upstream_point: selection_hash.to_hex(),
        note: format!(" ({} suites, {pool} pool files)", suites.len()),
        files,
        kind: agm_core::root::Kind::Apt,
        view: Some(agm_core::root::View {
            upstream: repository.upstream.clone(),
            suites: agm_src_apt::served_suites(&suites),
            repositories: Vec::new(),
        }),
        instead: None,
        recorded: None,
    }))
}

/// A reader that hashes what it reads.
struct Hashing<R> {
    inner: R,
    hasher: agm_core::store::Hasher,
}

impl<R: std::io::Read> std::io::Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.hasher.update(&buf[..read]);
        Ok(read)
    }
}

/// An `apt-selection/1` document, as read: strict, any field order.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectionIn {
    agm: String,
    repository: String,
    upstream: String,
    mode: String,
    #[serde(default, deserialize_with = "cjson::some")]
    versions: Option<u32>,
    keyring: SignedIn,
    suites: Vec<SuiteIn>,
}

/// The keyring a selection was verified against (B16).
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SignedIn {
    sha256: String,
    size: cjson::Int53,
}

/// One suite of a selection.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SuiteIn {
    archive: String,
    suite: String,
    #[serde(default, deserialize_with = "cjson::some")]
    #[allow(
        dead_code,
        reason = "read for strictness; the configuration has the release"
    )]
    release: Option<String>,
    files: Vec<FileIn>,
    pool: Vec<FileIn>,
}

/// One file of a suite.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FileIn {
    path: String,
    sha256: String,
    size: cjson::Int53,
}

impl From<FileIn> for agm_src_apt::PlanFile {
    fn from(file: FileIn) -> Self {
        Self {
            path: file.path,
            sha256: file.sha256,
            size: file.size.get(),
        }
    }
}

/// The suites of a selection document (`apt-selection/1`, written by
/// [`save_selection`]), each with every name its archive is served under,
/// from the configuration, and the keyring, once the mode is checked
/// against `repository`'s (B16). Strict: every field known, the repository
/// and upstream the configured ones, every archive a configured one.
fn read_selection(
    reader: impl std::io::Read,
    repository: &AptRepository,
) -> Result<(Vec<agm_src_apt::SyncedSuite>, agm_src_apt::PlanFile), String> {
    let document: SelectionIn = cjson::from_reader(reader).map_err(|error| error.to_string())?;
    if document.agm != SELECTION_FORMAT {
        return Err(format!("not an {SELECTION_FORMAT}; run `agm sync`"));
    }
    let (mode, versions) = mode_fields(repository.mode);
    if document.mode != mode || document.versions != versions {
        return Err("written for another mode; run `agm sync`".to_string());
    }
    if document.repository != repository.id || document.upstream != repository.upstream {
        return Err("written for another repository or upstream".to_string());
    }
    let keyring = agm_src_apt::PlanFile {
        path: agm_src_apt::KEYRING_LEAF.to_string(),
        sha256: document.keyring.sha256,
        size: document.keyring.size.get(),
    };
    let mut suites = Vec::with_capacity(document.suites.len());
    for suite in document.suites {
        let configured = repository
            .dist_sets
            .iter()
            .flat_map(|set| &set.archives)
            .find(|candidate| {
                candidate.url == suite.archive && candidate.suites.contains(&suite.suite)
            })
            .ok_or_else(|| {
                format!(
                    "{} {}: not in the configuration; run `agm sync`",
                    suite.archive, suite.suite
                )
            })?;
        let mut archives = vec![suite.archive];
        archives.extend(configured.also.iter().cloned());
        suites.push(agm_src_apt::SyncedSuite {
            archives,
            suite: suite.suite,
            files: suite.files.into_iter().map(Into::into).collect(),
            pool: suite.pool.into_iter().map(Into::into).collect(),
        });
    }
    Ok((suites, keyring))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    use agm_src_http::{BoxBody, FetchError, FetchSpec, Headers, ReadBody};

    use super::*;

    /// A server answering from a map of URLs, `404` for the rest, that
    /// keeps the URLs asked: in `log` while an engine has it, in `asked`
    /// after ([`with_engine`]).
    #[derive(Default)]
    struct Archive {
        files: BTreeMap<String, Vec<u8>>,
        asked: Vec<String>,
        log: std::cell::RefCell<Vec<String>>,
    }

    impl Fetcher for Archive {
        fn get(
            &self,
            spec: &FetchSpec,
        ) -> impl Future<Output = Result<(Headers, BoxBody<'_>), FetchError>> {
            self.log.borrow_mut().push(spec.url.clone());
            let body = self.files.get(&spec.url).cloned();
            let headers = Headers {
                etag: None,
                last_modified: None,
                content_length: body.as_ref().map(|body| body.len() as u64),
                range_start: None,
                status: if body.is_some() { 200 } else { 404 },
                extra: BTreeMap::default(),
            };
            std::future::ready(Ok((
                headers,
                Box::pin(ReadBody(io::Cursor::new(body.unwrap_or_default()))) as BoxBody<'_>,
            )))
        }
    }

    /// Run `run` with an engine over `archive`, then keep what it was asked.
    fn with_engine<T>(archive: &mut Archive, run: impl FnOnce(&Engine<&Archive>) -> T) -> T {
        let result = run(&Engine::new(&*archive).unwrap());
        let log = archive.log.take();
        archive.asked.extend(log);
        result
    }

    const BASE: &str = "https://archive.example.org/debian";

    /// Every leaf below the tree `tree`, as `(path, hash)`.
    fn leaves(store: &agm_core::store::Store, tree: Hash) -> Vec<(String, Hash)> {
        use agm_core::tree::{EntryKind, Node};
        let mut out = Vec::new();
        let mut stack = vec![(tree, String::new())];
        while let Some((hash, prefix)) = stack.pop() {
            match Node::decode(&store.get(&hash).unwrap().unwrap()).unwrap() {
                Node::Directory(entries) => {
                    for entry in entries {
                        let path = if prefix.is_empty() {
                            entry.name.clone()
                        } else {
                            format!("{prefix}/{}", entry.name)
                        };
                        match entry.kind {
                            EntryKind::Tree => stack.push((entry.hash, path)),
                            EntryKind::File => out.push((path, entry.hash)),
                        }
                    }
                }
                Node::Bucket { children, .. } => {
                    stack.extend(
                        children
                            .into_iter()
                            .map(|child| (child.hash, prefix.clone())),
                    );
                }
            }
        }
        out
    }

    /// An online directory with one apt repository of `main` for amd64.
    fn open(tag: &str, extra: &str) -> (agm_testutil::TestDir, Online) {
        let dir = agm_testutil::TestDir::new(&format!("apt-sync-{tag}"));
        fs::write(
            dir.join(crate::config::CONFIG_FILE),
            format!(
                "[repository.deb]\nkind = \"apt\"\nmode = \"full\"\n\
                 archives = [{{ url = \"{BASE}/\", suites = [\"stable\"] }}]\n\
                 components = [\"main\"]\narch = [\"amd64\"]\nkeyring = \"keyring.asc\"\n{extra}"
            ),
        )
        .unwrap();
        let online = Online::open(&dir).unwrap();
        (dir, online)
    }

    /// A synthetic suite signed by a new key, written as the archive
    /// serves it: `(path below dists/stable/, body, served)`.
    fn suite(dir: &Path, files: &[(&str, &[u8], bool)]) -> Archive {
        let key = agm_sign::SigningKey::generate("Test archive <test@example.org>").unwrap();
        fs::write(dir.join("keyring.asc"), key.certificate_armored().unwrap()).unwrap();
        let mut text = String::from(
            "Origin: Test\nSuite: stable\nCodename: test\nDate: Mon, 14 Dec 2026 00:00:00 UTC\n\
             Architectures: amd64 arm64 all\nComponents: main contrib\nSHA256:\n",
        );
        for (path, body, _) in files {
            let _ = writeln!(text, " {} {} {path}", Hash::of(body).to_hex(), body.len());
        }
        let mut archive = Archive::default();
        let dists = format!("{BASE}/dists/stable");
        archive.files.insert(
            format!("{dists}/InRelease"),
            key.sign_cleartext(&text).unwrap().into_bytes(),
        );
        archive
            .files
            .insert(format!("{dists}/Release"), text.clone().into_bytes());
        archive.files.insert(
            format!("{dists}/Release.gpg"),
            key.sign_detached(text.as_bytes()).unwrap(),
        );
        for (path, body, served) in files {
            if *served {
                archive
                    .files
                    .insert(format!("{dists}/{path}"), body.to_vec());
            }
        }
        archive
    }

    /// Every kind of path the selection meets.
    const FILES: &[(&str, &[u8], bool)] = &[
        ("main/binary-amd64/Packages.xz", b"packages xz", true),
        ("main/binary-amd64/Packages.gz", b"packages gz", true),
        ("main/binary-amd64/Packages", b"packages", false),
        ("main/binary-all/Packages.xz", b"all xz", true),
        ("main/binary-arm64/Packages.xz", b"arm64", true),
        ("main/binary-amd64/Packages.diff/Index", b"pdiff", true),
        ("contrib/binary-amd64/Packages.xz", b"contrib", true),
        ("main/i18n/Translation-en.xz", b"en xz", false),
        ("main/i18n/Translation-en.gz", b"en gz", true),
        ("main/i18n/Translation-de.bz2", b"de bz2", true),
        ("main/dep11/Components-amd64.yml.gz", b"dep11", true),
        ("main/cnf/Commands-amd64", b"cnf", true),
        ("main/Contents-amd64.gz", b"contents", true),
        ("main/source/Sources.xz", b"sources", true),
    ];

    /// [`FILES`], with every `Packages` body a valid empty index of its
    /// compression, each different (a comment names its path): a full
    /// view parses them for its `pool/` files (B6).
    fn files() -> Vec<(&'static str, Vec<u8>, bool)> {
        FILES
            .iter()
            .map(|&(path, body, served)| {
                let text = format!("# {path}\n").into_bytes();
                let body = if path == "main/source/Sources.xz" {
                    xz(sources_text().as_bytes())
                } else if !path.contains("/Packages") || path.contains(".diff/") {
                    body.to_vec()
                } else {
                    match path.rsplit_once('.').map(|(_, extension)| extension) {
                        Some("xz") => xz(&text),
                        Some("gz") => gz(&text),
                        _ => text,
                    }
                };
                (path, body, served)
            })
            .collect()
    }

    /// The files of the one source package of [`FILES`]' `Sources`.
    const SOURCE_FILES: [(&str, &[u8]); 2] = [
        ("hello_2.10-3.dsc", b"hello dsc"),
        ("hello_2.10.orig.tar.gz", b"hello orig"),
    ];

    /// A `Sources` index of one real-shaped stanza listing
    /// [`SOURCE_FILES`] in `pool/main/h/hello` (B26).
    fn sources_text() -> String {
        let mut text = String::from(
            "Package: hello\nBinary: hello\nVersion: 2.10-3\nFormat: 3.0 (quilt)\nFiles:\n              00000000000000000000000000000000 9 hello_2.10-3.dsc\nChecksums-Sha256:\n",
        );
        for (name, body) in SOURCE_FILES {
            let _ = writeln!(text, " {} {} {name}", Hash::of(body).to_hex(), body.len());
        }
        text.push_str("Directory: pool/main/h/hello\nPriority: source\nSection: devel\n");
        text
    }

    /// The archive of [`files`].
    fn fixture(dir: &Path) -> Archive {
        let owned = files();
        let files: Vec<(&str, &[u8], bool)> = owned
            .iter()
            .map(|(path, body, served)| (*path, body.as_slice(), *served))
            .collect();
        suite(dir, &files)
    }

    fn xz(text: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        let mut writer =
            lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::default()).unwrap();
        writer.write_all(text).unwrap();
        writer.finish().unwrap()
    }

    fn gz(text: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(text).unwrap();
        encoder.finish().unwrap()
    }

    /// Sync the upstream of `repository` for it alone.
    fn sync_one(online: &Online, repository: &AptRepository, archive: &mut Archive) -> Report {
        with_engine(archive, |engine| {
            sync(online, &repository.upstream, &[repository], engine).unwrap()
        })
    }

    fn asked(archive: &Archive) -> Vec<&str> {
        archive
            .asked
            .iter()
            .map(|url| url.trim_start_matches(&format!("{BASE}/dists/stable/")))
            .collect()
    }

    /// `text` with every 64-character lower-case hex string as `H`.
    fn blank_hashes(text: &str) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = rest.find('"') {
            out.push_str(&rest[..=at]);
            rest = &rest[at + 1..];
            let hex = rest.len() > 64
                && rest.as_bytes()[64] == b'"'
                && rest[..64]
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            if hex {
                out.push('H');
                rest = &rest[64..];
            }
        }
        out.push_str(rest);
        out
    }

    #[test]
    fn a_sync_fetches_exactly_the_indexes_of_the_study() {
        let (dir, online) = open("exact", "");
        let mut archive = fixture(&dir);
        let repository = online.config.repositories["deb"].apt().unwrap().clone();
        let report = sync_one(&online, &repository, &mut archive);
        assert_eq!(report.failed, Vec::<String>::new());
        assert_eq!(
            asked(&archive),
            [
                "InRelease",
                "Release",
                "Release.gpg",
                "main/binary-all/Packages.xz",
                "main/binary-amd64/Packages.xz",
                "main/cnf/Commands-amd64",
                "main/dep11/Components-amd64.yml.gz",
                "main/i18n/Translation-de.bz2",
                "main/i18n/Translation-en.xz",
                "main/i18n/Translation-en.gz",
            ]
        );
        assert_eq!(
            (
                report.views[0].suites,
                report.views[0].indexes,
                report.missing_variants
            ),
            (1, 6, 1)
        );
        let selection = fs::read_to_string(online.selection_path("deb")).unwrap();
        // Golden, the hashes blanked (decision 43): the fields in the order
        // `apt-selection/1` declares, the suites' files sorted by path.
        assert_eq!(
            blank_hashes(&selection),
            "{\"agm\":\"apt-selection/1\",\"repository\":\"deb\",\"upstream\":\"deb\",\
             \"mode\":\"full\",\"keyring\":{\"sha256\":\"H\",\"size\":12190},\
             \"suites\":[{\"archive\":\"https://archive.example.org/debian\",\"suite\":\"stable\",\
             \"files\":[{\"path\":\"InRelease\",\"sha256\":\"H\",\"size\":6297},\
             {\"path\":\"Release\",\"sha256\":\"H\",\"size\":1508},\
             {\"path\":\"Release.gpg\",\"sha256\":\"H\",\"size\":3448},\
             {\"path\":\"main/binary-all/Packages.xz\",\"sha256\":\"H\",\"size\":88},\
             {\"path\":\"main/binary-amd64/Packages.xz\",\"sha256\":\"H\",\"size\":88},\
             {\"path\":\"main/cnf/Commands-amd64\",\"sha256\":\"H\",\"size\":3},\
             {\"path\":\"main/dep11/Components-amd64.yml.gz\",\"sha256\":\"H\",\"size\":5},\
             {\"path\":\"main/i18n/Translation-de.bz2\",\"sha256\":\"H\",\"size\":6},\
             {\"path\":\"main/i18n/Translation-en.gz\",\"sha256\":\"H\",\"size\":5}],\
             \"pool\":[]}]}"
        );
        let configured = online.config.repositories["deb"].apt().unwrap();
        let (suites, keyring) = read_selection(selection.as_bytes(), configured).unwrap();
        assert_eq!(
            (suites.len(), suites[0].files.len(), keyring.size),
            (1, 9, 12190)
        );
        for (from, to) in [
            ("\"mode\":\"full\"", "\"mode\":\"full\",\"versions\":null"),
            ("\"size\":12190", "\"size\":9007199254740992"),
            ("\"pool\":[]", "\"pool\":[],\"release\":null"),
            ("\"pool\":[]", "\"pool\":[],\"extra\":1"),
            ("\"mode\":\"full\"", "\"mode\":\"subset\""),
        ] {
            let bad = selection.replacen(from, to, 1);
            assert!(read_selection(bad.as_bytes(), configured).is_err(), "{to}");
        }
        assert!(
            selection.contains("\"main/i18n/Translation-en.gz\""),
            "{selection}"
        );
        assert!(!selection.contains("Translation-en.xz"), "{selection}");

        // A second sync asks for InRelease, Release and Release.gpg again,
        // and for the listed variant upstream did not serve, in case it
        // came; it finds every index in the store by its hash, and changes
        // nothing.
        let asked_before = archive.asked.len();
        let again = sync_one(&online, &repository, &mut archive);
        assert_eq!(again.failed, Vec::<String>::new());
        assert_eq!(
            &asked(&archive)[asked_before..],
            [
                "InRelease",
                "Release",
                "Release.gpg",
                "main/i18n/Translation-en.xz"
            ]
        );
        // This server sends no validators, so the three are fetched again.
        assert_eq!((again.known, again.fetched, again.unchanged), (6, 3, 0));
        assert_eq!(
            fs::read_to_string(online.selection_path("deb")).unwrap(),
            selection
        );
    }

    #[test]
    fn a_view_narrows_languages_and_shares_its_upstream_fetch_index() {
        let (dir, online) = open(
            "view",
            "[repository.deb-en]\nfrom = \"deb\"\nlanguages = [\"en\"]\n",
        );
        let mut archive = fixture(&dir);
        let view = online.config.repositories["deb-en"].apt().unwrap().clone();
        let report = sync_one(&online, &view, &mut archive);
        assert_eq!(report.failed, Vec::<String>::new());
        let asked = asked(&archive);
        assert!(asked.contains(&"main/i18n/Translation-en.gz"), "{asked:?}");
        assert!(
            !asked.contains(&"main/i18n/Translation-de.bz2"),
            "{asked:?}"
        );
        assert_eq!(report.views[0].indexes, 5);
        // The fetch index is the upstream's, the selection the view's.
        let lines = |upstream: &str| {
            let mut out = Vec::new();
            online.fetch_index(upstream).write_lines(&mut out).unwrap();
            out.len()
        };
        assert!(lines("deb") > 0);
        assert_eq!(lines("deb-en"), 0);
        let selection = fs::read_to_string(online.selection_path("deb-en")).unwrap();
        assert!(
            selection.contains("\"repository\":\"deb-en\"")
                && selection.contains("\"upstream\":\"deb\""),
            "{selection}"
        );
        assert!(!online.selection_path("deb").exists());
        assert!(translated("main/i18n/Translation-en", &Languages::All));
        assert!(!translated(
            "main/i18n/Translation-de",
            &Languages::Only(vec!["en".to_string()])
        ));
    }

    #[test]
    fn optional_kinds_are_fetched_when_named() {
        let (dir, online) = open("optional", "indexes = [\"contents\", \"sources\"]\n");
        let mut archive = fixture(&dir);
        for (name, body) in SOURCE_FILES {
            archive
                .files
                .insert(format!("{BASE}/pool/main/h/hello/{name}"), body.to_vec());
        }
        let repository = online.config.repositories["deb"].apt().unwrap().clone();
        let report = sync_one(&online, &repository, &mut archive);
        assert_eq!(report.failed, Vec::<String>::new());
        let asked = asked(&archive);
        assert!(asked.contains(&"main/Contents-amd64.gz"), "{asked:?}");
        assert!(asked.contains(&"main/source/Sources.xz"), "{asked:?}");
        assert_eq!(report.views[0].indexes, 8);
        // B26: a full view with `sources` lists and fetches every file
        // its `Sources` names, below the entry's `Directory`.
        let bytes: u64 = SOURCE_FILES.iter().map(|(_, body)| body.len() as u64).sum();
        assert_eq!(
            (report.views[0].sources, report.views[0].source_bytes),
            (2, bytes)
        );
        assert!(
            report.views[0]
                .summary()
                .ends_with(&format!("; 2 source files, {bytes} bytes"))
        );
        let pool = selected_pool(&online, "deb");
        for (name, body) in SOURCE_FILES {
            assert!(
                archive
                    .asked
                    .contains(&format!("{BASE}/pool/main/h/hello/{name}")),
                "{name}"
            );
            assert!(online.store.contains(&Hash::of(body)).unwrap(), "{name}");
            assert!(
                pool.contains(&format!("pool/main/h/hello/{name}")),
                "{pool:?}"
            );
        }
    }

    #[test]
    fn a_wrong_index_a_forged_inrelease_or_a_newer_release_fail() {
        // An index that is not the listed one.
        let (dir, online) = open("wrong", "");
        let mut archive = fixture(&dir);
        archive.files.insert(
            format!("{BASE}/dists/stable/main/cnf/Commands-amd64"),
            b"cnf, changed".to_vec(),
        );
        let repository = online.config.repositories["deb"].apt().unwrap().clone();
        let report = sync_one(&online, &repository, &mut archive);
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        assert!(report.failed[0].contains("not the file Release lists"));
        assert!(!online.selection_path("deb").exists());

        // An InRelease signed by another key.
        let (dir, online) = open("forged", "");
        let mut archive = fixture(&dir);
        let forger = agm_sign::SigningKey::generate("Forger <f@example.org>").unwrap();
        let url = format!("{BASE}/dists/stable/InRelease");
        let text =
            String::from_utf8(archive.files[&format!("{BASE}/dists/stable/Release")].clone())
                .unwrap();
        archive
            .files
            .insert(url, forger.sign_cleartext(&text).unwrap().into_bytes());
        let report = sync_one(&online, &repository, &mut archive);
        assert!(
            report.failed[0].contains("InRelease"),
            "{:?}",
            report.failed
        );
        assert!(!online.selection_path("deb").exists());

        // A Release from another publication than InRelease.
        let (dir, online) = open("raced", "");
        let mut archive = fixture(&dir);
        archive.files.insert(
            format!("{BASE}/dists/stable/Release"),
            b"Origin: Test\nSuite: stable\n".to_vec(),
        );
        let report = sync_one(&online, &repository, &mut archive);
        assert!(
            report.failed[0].contains("sync again"),
            "{:?}",
            report.failed
        );
    }

    /// A `Packages` index of four packages, gzip-compressed.
    /// The packages of [`packages_gz`].
    const PACKAGES: [&str; 4] = ["curl", "libc6", "base-files", "unrelated"];

    /// Serve the `pool/` file of each of `names`, as [`packages_gz`] lists
    /// it.
    fn serve_pool(archive: &mut Archive, names: &[&str]) {
        for name in names {
            archive.files.insert(
                format!("{BASE}/pool/main/{name}_1.0-1_amd64.deb"),
                format!("{name}.deb").into_bytes(),
            );
        }
    }

    fn packages_gz() -> Vec<u8> {
        use std::io::Write as _;
        let mut text = String::new();
        for (name, extra) in [
            ("curl", "Depends: libc6 (>= 2.34), libgone | libc6\n"),
            ("libc6", ""),
            ("base-files", "Essential: yes\n"),
            ("unrelated", ""),
        ] {
            let body = format!("{name}.deb");
            let _ = write!(
                text,
                "Package: {name}\nVersion: 1.0-1\nArchitecture: amd64\n{extra}\
                 Filename: pool/main/{name}_1.0-1_amd64.deb\nSize: {}\nSHA256: {}\n\n",
                body.len(),
                Hash::of(body.as_bytes()).to_hex()
            );
        }
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(text.as_bytes()).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn a_subset_selects_the_closure_of_its_pins() {
        let (dir, online) = open("subset", "");
        let config = fs::read_to_string(dir.join(crate::config::CONFIG_FILE)).unwrap();
        let config = config.replace("mode = \"full\"", "mode = \"subset\"\npins = [\"curl\"]");
        fs::write(dir.join(crate::config::CONFIG_FILE), &config).unwrap();
        drop(online);
        let online = Online::open(&dir).unwrap();
        let packages = packages_gz();
        let mut archive = suite(&dir, &[("main/binary-amd64/Packages.gz", &packages, true)]);
        serve_pool(&mut archive, &PACKAGES);
        let repository = online.config.repositories["deb"].apt().unwrap().clone();
        let report = sync_one(&online, &repository, &mut archive);
        assert_eq!(report.failed, Vec::<String>::new());
        assert_eq!(report.views[0].packages, 3, "{}", report.views[0].summary());
        let selection = fs::read_to_string(online.selection_path("deb")).unwrap();
        assert!(selection.contains("\"mode\":\"subset\""), "{selection}");
        for name in ["curl", "libc6", "base-files"] {
            assert!(
                selection.contains(&format!("pool/main/{name}_1.0-1_amd64.deb")),
                "{name}"
            );
        }
        assert!(!selection.contains("unrelated"), "{selection}");

        // A pin the dist set does not have fails, and keeps the selection.
        fs::write(
            dir.join(crate::config::CONFIG_FILE),
            config.replace("[\"curl\"]", "[\"curl\", \"wget\"]"),
        )
        .unwrap();
        drop(online);
        let online = Online::open(&dir).unwrap();
        let repository = online.config.repositories["deb"].apt().unwrap().clone();
        let report = sync_one(&online, &repository, &mut archive);
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        assert!(report.failed[0].contains("\"wget\""), "{:?}", report.failed);
        assert_eq!(
            fs::read_to_string(online.selection_path("deb")).unwrap(),
            selection
        );
    }

    /// I12: a package a site wished for is a pin of this run, with its
    /// closure; one the dist set does not list is a note, not a failure.
    #[test]
    fn a_wished_package_is_a_pin_of_the_run() {
        let (dir, online) = open("subset-wish", "");
        let config = fs::read_to_string(dir.join(crate::config::CONFIG_FILE)).unwrap();
        let config = config.replace(
            "mode = \"full\"",
            "mode = \"subset\"\npins = [\"base-files\"]",
        );
        fs::write(dir.join(crate::config::CONFIG_FILE), &config).unwrap();
        drop(online);
        let mut online = Online::open(&dir).unwrap();
        online.asked.apt.insert(
            "deb".to_string(),
            ["curl".to_string(), "wget".to_string()].into(),
        );
        let packages = packages_gz();
        let mut archive = suite(&dir, &[("main/binary-amd64/Packages.gz", &packages, true)]);
        serve_pool(&mut archive, &PACKAGES);
        let repository = online.config.repositories["deb"].apt().unwrap().clone();
        let report = sync_one(&online, &repository, &mut archive);
        assert_eq!(report.failed, Vec::<String>::new());
        assert_eq!(
            report.views[0].notes,
            ["the wish for wget is dropped: deb lists no package of that name"]
        );
        let selection = fs::read_to_string(online.selection_path("deb")).unwrap();
        for name in ["curl", "libc6", "base-files"] {
            assert!(
                selection.contains(&format!("pool/main/{name}_1.0-1_amd64.deb")),
                "{name}"
            );
        }
        assert!(!selection.contains("unrelated"), "{selection}");
    }

    /// B22: with `sources`, a subset carries the source package of each
    /// selected binary and of its `Built-Using`, by the `Source` field or
    /// the binary's own name and version; what no `Sources` lists is
    /// reported, never fetched.
    #[test]
    fn a_subset_with_sources_carries_the_source_of_each_binary() {
        use std::io::Write as _;
        let (dir, online) = open("subset-sources", "");
        let config = fs::read_to_string(dir.join(crate::config::CONFIG_FILE)).unwrap();
        let config = config.replace(
            "mode = \"full\"",
            "mode = \"subset\"\npins = [\"curl\"]\nindexes = [\"sources\"]",
        );
        fs::write(dir.join(crate::config::CONFIG_FILE), &config).unwrap();
        drop(online);
        let online = Online::open(&dir).unwrap();
        let mut text = String::new();
        for (name, extra) in [
            (
                "curl",
                "Source: hello (2.10-3)\nDepends: libc6\n\
                 Built-Using: hello (= 2.10-3), gcc-14 (= 14.2.0-19)\n",
            ),
            ("libc6", ""),
            ("unrelated", "Source: hello (2.10-3)\n"),
        ] {
            let body = format!("{name}.deb");
            let _ = write!(
                text,
                "Package: {name}\nVersion: 1.0-1\nArchitecture: amd64\n{extra}\
                 Filename: pool/main/{name}_1.0-1_amd64.deb\nSize: {}\nSHA256: {}\n\n",
                body.len(),
                Hash::of(body.as_bytes()).to_hex()
            );
        }
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(text.as_bytes()).unwrap();
        let packages = encoder.finish().unwrap();
        let sources = xz(sources_text().as_bytes());
        let mut archive = suite(
            &dir,
            &[
                ("main/binary-amd64/Packages.gz", &packages, true),
                ("main/source/Sources.xz", &sources, true),
            ],
        );
        serve_pool(&mut archive, &["curl", "libc6"]);
        for (name, body) in SOURCE_FILES {
            archive
                .files
                .insert(format!("{BASE}/pool/main/h/hello/{name}"), body.to_vec());
        }
        let repository = online.config.repositories["deb"].apt().unwrap().clone();
        let report = sync_one(&online, &repository, &mut archive);
        assert_eq!(report.failed, Vec::<String>::new());
        let view = &report.views[0];
        assert_eq!((view.packages, view.sources), (2, 2), "{}", view.summary());
        assert_eq!(view.missing_sources, ["libc6 1.0-1 (source of libc6)"]);
        assert_eq!(
            view.missing_built_using,
            ["gcc-14 14.2.0-19 (built into curl)"]
        );
        assert!(
            view.summary().contains(
                "1 Built-Using versions no Sources lists (first: gcc-14 14.2.0-19 (built into curl))"
            ),
            "{}",
            view.summary()
        );
        assert_eq!(
            selected_pool(&online, "deb"),
            [
                "pool/main/curl_1.0-1_amd64.deb",
                "pool/main/h/hello/hello_2.10-3.dsc",
                "pool/main/h/hello/hello_2.10.orig.tar.gz",
                "pool/main/libc6_1.0-1_amd64.deb",
            ]
        );
        assert!(
            archive
                .asked
                .iter()
                .any(|url| url.ends_with("/pool/main/h/hello/hello_2.10-3.dsc"))
        );
    }

    /// B29: with `build_deps`, a subset also carries `build-essential` and
    /// the build dependencies of its sources, with their closure, as
    /// restricted for a native build with no profile; one nothing
    /// satisfies is reported.
    #[test]
    fn a_subset_with_build_deps_carries_what_building_needs() {
        use std::io::Write as _;
        let (dir, online) = open("subset-build-deps", "");
        let config = fs::read_to_string(dir.join(crate::config::CONFIG_FILE)).unwrap();
        let config = config.replace(
            "mode = \"full\"",
            "mode = \"subset\"\npins = [\"curl\"]\nindexes = [\"sources\"]\nbuild_deps = true",
        );
        fs::write(dir.join(crate::config::CONFIG_FILE), &config).unwrap();
        drop(online);
        let online = Online::open(&dir).unwrap();
        let names = [
            ("curl", "Source: hello (2.10-3)\n"),
            ("debhelper", "Depends: dh-strip\n"),
            ("dh-strip", ""),
            ("build-essential", ""),
            ("stage-only", ""),
            ("i386-only", ""),
        ];
        let mut text = String::new();
        for (name, extra) in names {
            let body = format!("{name}.deb");
            let _ = write!(
                text,
                "Package: {name}\nVersion: 1.0-1\nArchitecture: amd64\n{extra}\
                 Filename: pool/main/{name}_1.0-1_amd64.deb\nSize: {}\nSHA256: {}\n\n",
                body.len(),
                Hash::of(body.as_bytes()).to_hex()
            );
        }
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(text.as_bytes()).unwrap();
        let packages = encoder.finish().unwrap();
        let sources = sources_text().replace(
            "Directory:",
            "Build-Depends: debhelper (>= 13), stage-only <stage1>,\n i386-only [i386], missing-dev\n\
             Build-Depends-Indep: dh-strip <!nocheck>\nDirectory:",
        );
        let sources = xz(sources.as_bytes());
        let mut archive = suite(
            &dir,
            &[
                ("main/binary-amd64/Packages.gz", &packages, true),
                ("main/source/Sources.xz", &sources, true),
            ],
        );
        serve_pool(&mut archive, &names.map(|(name, _)| name));
        for (name, body) in SOURCE_FILES {
            archive
                .files
                .insert(format!("{BASE}/pool/main/h/hello/{name}"), body.to_vec());
        }
        let repository = online.config.repositories["deb"].apt().unwrap().clone();
        let report = sync_one(&online, &repository, &mut archive);
        assert_eq!(report.failed, Vec::<String>::new());
        assert_eq!(
            report.views[0].unresolved,
            ["hello (source): Build-Depends missing-dev"]
        );
        assert_eq!(
            selected_pool(&online, "deb"),
            [
                "pool/main/build-essential_1.0-1_amd64.deb",
                "pool/main/curl_1.0-1_amd64.deb",
                "pool/main/debhelper_1.0-1_amd64.deb",
                "pool/main/dh-strip_1.0-1_amd64.deb",
                "pool/main/h/hello/hello_2.10-3.dsc",
                "pool/main/h/hello/hello_2.10.orig.tar.gz",
            ]
        );
    }

    /// The `files` of each suite of a selection, by archive and suite.
    fn selected_files(online: &Online, view: &str) -> Vec<serde_json::Value> {
        let text = fs::read_to_string(online.selection_path(view)).unwrap();
        let selection: serde_json::Value = serde_json::from_str(&text).unwrap();
        selection["suites"]
            .as_array()
            .unwrap()
            .iter()
            .map(|suite| serde_json::json!([suite["archive"], suite["suite"], suite["files"]]))
            .collect()
    }

    /// The `pool/` paths of the selection of `view`, every suite's.
    fn selected_pool(online: &Online, view: &str) -> Vec<String> {
        let text = fs::read_to_string(online.selection_path(view)).unwrap();
        let selection: serde_json::Value = serde_json::from_str(&text).unwrap();
        selection["suites"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|suite| suite["pool"].as_array().unwrap().clone())
            .map(|file| file["path"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn a_recorded_sync_replays_with_the_signature_checked_again() {
        let (fetch_dir, fetch_host) = open("replay-a", "");
        let (sign_dir, sign_host) = open("replay-b", "");
        let packages = packages_gz();
        let mut files = FILES.to_vec();
        files.retain(|(path, _, _)| !path.contains("/Packages"));
        files.push(("main/binary-amd64/Packages.gz", &packages, true));
        let mut archive = suite(&fetch_dir, &files);
        serve_pool(&mut archive, &PACKAGES);
        // The sign host has its own copy of the archive's keyring.
        fs::copy(fetch_dir.join("keyring.asc"), sign_dir.join("keyring.asc")).unwrap();
        let record = with_engine(&mut archive, |engine| {
            crate::testing::assert_replays(
                &fetch_host,
                &sign_host,
                engine,
                "2026-12-15T00:00:00Z".parse().unwrap(),
            )
        });
        assert!(
            record
                .requests()
                .contains_key(&format!("{BASE}/dists/stable/InRelease"))
        );
        // Another keyring: the replayed InRelease no longer verifies.
        let (other_dir, other) = open("replay-c", "");
        let _ = suite(&other_dir, &files);
        crate::testing::carry(&record, &fetch_host, &other);
        let report =
            crate::sync::sync_replay(&other, "2026-12-15T00:00:00Z".parse().unwrap(), &record)
                .unwrap();
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
    }

    #[test]
    fn two_views_of_one_upstream_sync_once_and_select_the_same_files() {
        let (dir, online) = open(
            "views",
            "[repository.deb-curl]\nfrom = \"deb\"\nmode = \"subset\"\npins = [\"curl\"]\n",
        );
        let packages = packages_gz();
        let mut files = FILES.to_vec();
        files.retain(|(path, _, _)| !path.contains("/Packages"));
        files.push(("main/binary-amd64/Packages.gz", &packages, true));
        let mut archive = suite(&dir, &files);
        serve_pool(&mut archive, &PACKAGES);
        let report = with_engine(&mut archive, |engine| {
            crate::sync::sync(&online, "2026-12-15T00:00:00Z".parse().unwrap(), engine)
        })
        .unwrap();
        assert_eq!(report.failed, Vec::<String>::new());
        // One upstream line, then one line per view.
        assert!(
            report.notes[0].starts_with("upstream deb: ")
                && report.notes[1].starts_with("deb: ")
                && report.notes[2].starts_with("deb-curl: 1 suites, 5 indexes; subset of 3"),
            "{:?}",
            report.notes
        );
        // Every URL asked once, for both views: 9 of `dists/`, and the 4
        // `pool/` files, the subset's 3 first (B23).
        let mut asked = archive.asked.clone();
        asked.sort();
        let all = asked.len();
        asked.dedup();
        assert_eq!(asked.len(), all, "{:?}", archive.asked);
        assert_eq!(all, 9 + 4, "{:?}", archive.asked);
        assert!(
            archive.asked[9 + 3].ends_with("/unrelated_1.0-1_amd64.deb"),
            "{:?}",
            archive.asked
        );
        // The same `dists/` files for both, from the one synced state.
        assert_eq!(
            selected_files(&online, "deb"),
            selected_files(&online, "deb-curl")
        );
        let subset = fs::read_to_string(online.selection_path("deb-curl")).unwrap();
        assert!(
            subset.contains("pool/main/curl_1.0-1_amd64.deb"),
            "{subset}"
        );
    }

    /// A full view `deb` and its subset `deb-curl` over [`packages_gz`],
    /// with the `pool/` files of `served` served.
    fn full_and_subset(tag: &str, served: &[&str]) -> (agm_testutil::TestDir, Online, Archive) {
        let (dir, online) = open(
            tag,
            "[repository.deb-curl]\nfrom = \"deb\"\nmode = \"subset\"\npins = [\"curl\"]\n",
        );
        let packages = packages_gz();
        let mut archive = suite(&dir, &[("main/binary-amd64/Packages.gz", &packages, true)]);
        serve_pool(&mut archive, served);
        (dir, online, archive)
    }

    fn sync_all(online: &Online, archive: &mut Archive) -> Result<crate::sync::SyncReport, Error> {
        with_engine(archive, |engine| {
            crate::sync::sync(online, "2026-12-15T00:00:00Z".parse().unwrap(), engine)
        })
    }

    /// [`sync_all`] with a store that has `free` bytes free.
    fn sync_with_free(
        online: &Online,
        archive: &mut Archive,
        free: u64,
    ) -> Result<crate::sync::SyncReport, Error> {
        with_engine(archive, |engine| {
            crate::sync::sync_within(
                online,
                "2026-12-15T00:00:00Z".parse().unwrap(),
                engine,
                |_| Ok(free),
            )
        })
    }

    /// B7: a synced view plans a root naming its upstream and
    /// suites, whose tree serves `dists/` as synced, each index under its
    /// `by-hash` name, and the `pool/` files; the metadata travels
    /// structural, the `.deb` files as payload; a second plan is unchanged.
    /// A suite like VS Code's for B16, as its archive serves it: 301
    /// versions of `code` and 2 of `code-insiders` in one `Packages.gz`,
    /// with their `.deb` files; and that `Packages.gz`.
    fn vendor_suite(dir: &Path) -> (Archive, Vec<u8>) {
        let mut debs = Vec::new();
        // `1.0.0` to `1.299.0`, newest first, and a `~rc` that sorts
        // between `1.298.0` and `1.299.0`, so it is among the newest 3.
        for minor in (0..300).rev() {
            debs.push(("code".to_string(), format!("1.{minor}.0-1")));
        }
        debs.push(("code".to_string(), "1.299.0~rc1-1".to_string()));
        debs.push(("code-insiders".to_string(), "1.0-1".to_string()));
        debs.push(("code-insiders".to_string(), "1.1-1".to_string()));
        let mut text = String::new();
        let mut pool = BTreeMap::new();
        for (name, version) in &debs {
            let filename = format!("pool/main/c/{name}/{name}_{version}_amd64.deb");
            let body = format!("{name} {version}").into_bytes();
            let _ = write!(
                text,
                "Package: {name}\nVersion: {version}\nArchitecture: amd64\n\
                 Filename: {filename}\nSize: {}\nSHA256: {}\n\n",
                body.len(),
                Hash::of(&body).to_hex()
            );
            pool.insert(format!("{BASE}/{filename}"), body);
        }
        let packages = gz(text.as_bytes());
        let mut archive = suite(
            dir,
            &[("main/binary-amd64/Packages.gz", packages.as_slice(), true)],
        );
        archive.files.extend(pool);
        (archive, packages)
    }

    /// B16: a vendor suite like VS Code's, which lists every version it
    /// ever published (`docs/refs/apt.md` §6): 300 versions of `code` and
    /// 2 of `code-insiders`. `mode = "newest"` with `versions = 3` fetches
    /// and plans the newest 3 of each, by Debian version order, serves the
    /// `Packages` unchanged, and carries the keyring at the archive's base,
    /// structural.
    #[test]
    fn a_newest_view_plans_the_newest_versions_and_its_keyring() {
        let dir = agm_testutil::TestDir::new("apt-sync-newest");
        fs::write(
            dir.join(crate::config::CONFIG_FILE),
            format!(
                "[repository.deb]\nkind = \"apt\"\nmode = \"newest\"\nversions = 3\n\
                 archives = [{{ url = \"{BASE}/\", suites = [\"stable\"] }}]\n\
                 components = [\"main\"]\narch = [\"amd64\"]\nkeyring = \"keyring.asc\"\n"
            ),
        )
        .unwrap();
        let online = Online::open(&dir).unwrap();
        let (mut archive, packages) = vendor_suite(&dir);
        let repository = online.config.repositories["deb"].apt().unwrap().clone();
        let report = sync_one(&online, &repository, &mut archive);
        assert_eq!(report.failed, Vec::<String>::new());
        let fetched: Vec<&str> = archive
            .asked
            .iter()
            .filter_map(|url| url.strip_prefix(&format!("{BASE}/pool/main/c/")))
            .collect();
        assert_eq!(
            fetched.len(),
            5,
            "the newest 3 of code and both of code-insiders: {fetched:?}"
        );
        let lines = crate::release::plan(&online, "2026-12-16T00:00:00Z").unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("(1 suites, 5 pool files)")),
            "{lines:?}"
        );
        let root = online
            .store
            .snapshots("deb")
            .unwrap()
            .unwrap()
            .latest()
            .unwrap()
            .root;
        let structural = agm_export::declared_structural(&online.store, root).unwrap();
        let text = String::from_utf8(online.store.get(&root).unwrap().unwrap()).unwrap();
        let document = agm_core::root::Root::from_cjson(&text).unwrap();
        let leaves = leaves(&online.store, document.tree);
        let host = BASE.trim_start_matches("https://");
        let mut planned: Vec<&str> = leaves
            .iter()
            .filter_map(|(path, _)| path.strip_prefix(&format!("{host}/pool/main/c/")))
            .collect();
        planned.sort_unstable();
        assert_eq!(
            planned,
            [
                "code-insiders/code-insiders_1.0-1_amd64.deb",
                "code-insiders/code-insiders_1.1-1_amd64.deb",
                "code/code_1.298.0-1_amd64.deb",
                "code/code_1.299.0-1_amd64.deb",
                "code/code_1.299.0~rc1-1_amd64.deb",
            ]
        );
        // The index is upstream's, listing all 303.
        let index = leaves
            .iter()
            .find(|(path, _)| path.ends_with("/dists/stable/main/binary-amd64/Packages.gz"))
            .unwrap();
        assert_eq!(index.1, Hash::of(&packages));
        let keyring = fs::read(dir.join("keyring.asc")).unwrap();
        let leaf = leaves
            .iter()
            .find(|(path, _)| *path == format!("{host}/.agm-keyring"))
            .unwrap_or_else(|| panic!("no keyring in {leaves:?}"));
        assert_eq!(leaf.1, Hash::of(&keyring));
        assert!(structural.contains(&leaf.1), "the keyring is structural");
        // A keyring changed since the sync is refused at plan time.
        fs::write(dir.join("keyring.asc"), b"another keyring").unwrap();
        let error = crate::release::plan(&online, "2026-12-17T00:00:00Z").unwrap_err();
        assert!(
            matches!(&error, crate::Error::Plan { repository, message }
                if repository == "deb" && message.contains("keyring changed")),
            "{error:?}"
        );
    }

    #[test]
    fn a_synced_view_plans_a_snapshot_that_serves_its_suite() {
        use agm_serve::{Response, TreeView};
        let (_dir, online, mut archive) =
            full_and_subset("plan", &["curl", "libc6", "base-files", "unrelated"]);
        let report = sync_all(&online, &mut archive).unwrap();
        assert_eq!(report.failed, Vec::<String>::new());
        let lines = crate::release::plan(&online, "2026-12-15T00:00:00Z").unwrap();
        assert!(
            lines.iter().any(|line| line.starts_with("deb: #1 ")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("(1 suites, 4 pool files)")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("(1 suites, 3 pool files)")),
            "{lines:?}"
        );
        let root = online
            .store
            .snapshots("deb")
            .unwrap()
            .unwrap()
            .latest()
            .unwrap()
            .root;
        let text = String::from_utf8(online.store.get(&root).unwrap().unwrap()).unwrap();
        let document = agm_core::root::Root::from_cjson(&text).unwrap();
        assert_eq!(document.kind, agm_core::root::Kind::Apt);
        assert_eq!(
            document.view,
            Some(agm_core::root::View {
                upstream: "deb".to_string(),
                suites: vec![format!("{BASE}/dists/stable")],
                repositories: Vec::new(),
            })
        );
        let structural = agm_export::declared_structural(&online.store, root).unwrap();
        // Nothing changed upstream: nothing to record.
        let again = crate::release::plan(&online, "2026-12-16T00:00:00Z").unwrap();
        assert!(
            again.contains(&"deb: unchanged at #1 (1 suites, 4 pool files)".to_string()),
            "{again:?}"
        );
        // Served from the store, as a site would.
        let store_dir = online.dir.join("store");
        drop(online);
        let store = std::sync::Arc::new(agm_core::store::Store::open(&store_dir).unwrap());
        let view = TreeView::open(store, root).unwrap();
        let packages = packages_gz();
        let host = "archive.example.org";
        let served = |path: &str| -> (Hash, bool) {
            match view.lookup(host, path).unwrap() {
                Response::File { hash, .. } => (hash, structural.contains(&hash)),
                other => panic!("{path}: {other:?}"),
            }
        };
        let inrelease = served("/debian/dists/stable/InRelease");
        assert!(inrelease.1, "InRelease travels structural");
        let index = served("/debian/dists/stable/main/binary-amd64/Packages.gz");
        assert_eq!(index, (Hash::of(&packages), true));
        let by_hash = served(&format!(
            "/debian/dists/stable/main/binary-amd64/by-hash/SHA256/{}",
            Hash::of(&packages).to_hex()
        ));
        assert_eq!(by_hash, index);
        let deb = served("/debian/pool/main/curl_1.0-1_amd64.deb");
        assert_eq!(deb, (Hash::of(b"curl.deb"), false));
    }

    #[test]
    fn a_pool_file_gone_fails_its_view_only() {
        // `unrelated` is in the full view only: its 404 fails `deb`, and
        // the subset, fetched first, is saved.
        let (_dir, online, mut archive) = full_and_subset("gone", &["curl", "libc6", "base-files"]);
        let report = sync_all(&online, &mut archive).unwrap();
        assert_eq!(
            report.failed,
            [format!(
                "deb: 1 pool files failed, the first {BASE}/pool/main/unrelated_1.0-1_amd64.deb: \
                 404 Not Found: upstream moved since its indexes were read; its previous \
                 selection stays"
            )]
        );
        assert!(online.selection_path("deb-curl").exists());
        assert!(!online.selection_path("deb").exists());
        let pool: Vec<&String> = archive
            .asked
            .iter()
            .filter(|url| url.contains("/pool/"))
            .collect();
        assert_eq!(pool.len(), 4, "{pool:?}");
        assert!(pool[3].ends_with("/unrelated_1.0-1_amd64.deb"), "{pool:?}");
        // The next sync asks only what is missing.
        archive.asked.clear();
        serve_pool(&mut archive, &["unrelated"]);
        let report = sync_all(&online, &mut archive).unwrap();
        assert_eq!(report.failed, Vec::<String>::new());
        let pool: Vec<&String> = archive
            .asked
            .iter()
            .filter(|url| url.contains("/pool/"))
            .collect();
        assert_eq!(pool.len(), 1, "{pool:?}");
        let selection = fs::read_to_string(online.selection_path("deb")).unwrap();
        assert!(selection.contains("\"mode\":\"full\""), "{selection}");
        assert!(
            selection.contains("pool/main/unrelated_1.0-1_amd64.deb"),
            "{selection}"
        );
    }

    #[test]
    fn a_pool_file_that_is_not_the_listed_one_is_never_stored() {
        let (_dir, online, mut archive) = full_and_subset("forged", &PACKAGES);
        let forged = b"not curl".to_vec();
        archive.files.insert(
            format!("{BASE}/pool/main/curl_1.0-1_amd64.deb"),
            forged.clone(),
        );
        let report = sync_all(&online, &mut archive).unwrap();
        assert_eq!(report.failed.len(), 2, "{:?}", report.failed);
        assert!(
            report
                .failed
                .iter()
                .all(|failure| failure.contains("curl_1.0-1_amd64.deb"))
        );
        assert!(!online.store.contains(&Hash::of(&forged)).unwrap());
        assert!(online.store.contains(&Hash::of(b"libc6.deb")).unwrap());
    }

    #[test]
    fn a_store_too_small_is_refused_before_any_pool_file() {
        let (_dir, online, mut archive) = full_and_subset("small", &PACKAGES);
        // The four `pool/` files: 8 + 9 + 14 + 13 bytes, once each.
        let needed = ["curl", "libc6", "base-files", "unrelated"]
            .iter()
            .map(|name| format!("{name}.deb").len() as u64)
            .sum::<u64>();
        let error = sync_with_free(&online, &mut archive, needed - 1).unwrap_err();
        assert!(
            matches!(error, crate::Error::NoSpace { needed: n, free } if n == needed && free == needed - 1),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            format!(
                "the data phase needs {needed} bytes and the store has {} free; nothing was \
                 downloaded past the metadata: free space or narrow the views",
                needed - 1
            )
        );
        assert!(!archive.asked.iter().any(|url| url.contains("/pool/")));
        assert!(!online.selection_path("deb-curl").exists());
        // With just enough room, it goes through.
        let report = sync_with_free(&online, &mut archive, needed).unwrap();
        assert_eq!(report.failed, Vec::<String>::new());
    }

    #[test]
    fn the_same_suite_on_two_archives_downloads_each_index_once() {
        // Ubuntu serves `noble-security` from archive.ubuntu.com and from
        // security.ubuntu.com, byte for byte (`docs/refs/apt.md` §4.7).
        const OTHER: &str = "https://security.example.org/debian";
        let (dir, online) = open("twice", "");
        let config = fs::read_to_string(dir.join(crate::config::CONFIG_FILE)).unwrap();
        let config = config.replace(
            "suites = [\"stable\"] }]",
            &format!("suites = [\"stable\"] }}, {{ url = \"{OTHER}/\", suites = [\"stable\"] }}]"),
        );
        fs::write(dir.join(crate::config::CONFIG_FILE), config).unwrap();
        drop(online);
        let online = Online::open(&dir).unwrap();
        let mut archive = fixture(&dir);
        let mirrored: Vec<(String, Vec<u8>)> = archive
            .files
            .iter()
            .map(|(url, body)| (url.replace(BASE, OTHER), body.clone()))
            .collect();
        archive.files.extend(mirrored);
        let repository = online.config.repositories["deb"].apt().unwrap().clone();
        let report = sync_one(&online, &repository, &mut archive);
        assert_eq!(report.failed, Vec::<String>::new());
        let other: Vec<&str> = archive
            .asked
            .iter()
            .filter_map(|url| url.strip_prefix(&format!("{OTHER}/dists/stable/")))
            .collect();
        // The listed variant the first archive did not serve is asked of
        // the second too; nothing is downloaded twice.
        assert_eq!(
            other,
            [
                "InRelease",
                "Release",
                "Release.gpg",
                "main/i18n/Translation-en.xz"
            ]
        );
        assert_eq!(report.views[0].indexes, 12);
        assert_eq!(report.known, 6, "{}", report.summary());
    }

    /// The real suites of `AGM_APT_FIXTURES` (B3), served under their
    /// archives' names, with every kind: every index selected is fetched
    /// and matches `InRelease`, against the real keyrings; in subset mode,
    /// the closure of `curl` is read from the fetched `Packages` (B5).
    #[test]
    fn the_real_suites_sync() {
        let Some(cache) = std::env::var_os("AGM_APT_FIXTURES") else {
            eprintln!("skipped: AGM_APT_FIXTURES names no cache");
            return;
        };
        let cache = PathBuf::from(cache);
        let keyrings =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../agm-sign/tests/fixtures/upstream");
        for (name, archives, keyring) in [
            (
                "debian",
                vec![
                    ("https://deb.debian.org/debian", "debian", "trixie"),
                    (
                        "https://deb.debian.org/debian-security",
                        "debian-security",
                        "trixie-security",
                    ),
                ],
                "debian-archive-keyring.pgp",
            ),
            (
                "ubuntu",
                vec![
                    ("https://archive.ubuntu.com/ubuntu", "ubuntu", "resolute"),
                    (
                        "https://security.ubuntu.com/ubuntu",
                        "ubuntu",
                        "resolute-security",
                    ),
                ],
                "ubuntu-archive-keyring.gpg",
            ),
        ] {
            let dir = agm_testutil::TestDir::new(&format!("apt-sync-real-{name}"));
            let mut config = String::from(
                "[repository.full]\nfrom = \"real\"\n\n\
                 [repository.real]\nkind = \"apt\"\nmode = \"subset\"\npins = [\"curl\"]\narchives = [\n",
            );
            let mut archive = Archive::default();
            for (url, local, suite) in &archives {
                let _ = writeln!(config, "  {{ url = \"{url}\", suites = [\"{suite}\"] }},");
                let root = cache.join(local).join("dists").join(suite);
                for path in walk(&root) {
                    let relative = path
                        .strip_prefix(&root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    archive.files.insert(
                        format!("{url}/dists/{suite}/{relative}"),
                        fs::read(&path).unwrap(),
                    );
                }
            }
            // The cache leaves out Debian's `Contents-source`, 95 MB, which
            // `contents` with `sources` selects (B21, `fetch.sh`): Debian
            // runs without `contents`, Ubuntu, which lists none, with it.
            let indexes = if name == "debian" {
                "\"sources\", \"icons\", \"installer\""
            } else {
                "\"sources\", \"contents\", \"icons\", \"installer\""
            };
            let _ = write!(
                config,
                "]\ncomponents = [\"main\"]\narch = [\"amd64\"]\n\
                 indexes = [{indexes}]\n\
                 keyring = \"{}\"\n",
                keyrings.join(keyring).display()
            );
            fs::write(dir.join(crate::config::CONFIG_FILE), config).unwrap();
            let online = Online::open(&dir).unwrap();
            let subset = online.config.repositories["real"].apt().unwrap().clone();
            let full = online.config.repositories["full"].apt().unwrap().clone();
            // The metadata phase only: no `pool/` file is asked (B6), and a
            // full view's size is read from its `Packages`.
            let pending = with_engine(&mut archive, |engine| {
                metadata(&online, "real", &[&subset, &full], engine).unwrap()
            });
            let report = &pending.report;
            assert_eq!(report.failed, Vec::<String>::new(), "{name}");
            assert_eq!(report.views[0].suites, 2, "{name}");
            assert!(
                report.views[0].packages > 100,
                "{name}: {}",
                report.views[0].summary()
            );
            assert!(report.views[1].packages > 10 * report.views[0].packages);
            // B26: with `sources`, the full view lists every source file.
            assert!(report.views[1].sources > 1000, "{name}");
            curl_subset_has_its_sources(name, &pending);
            let (bytes, missing) = pending.missing(&online).unwrap();
            assert!(missing >= report.views[1].packages / 2 && bytes > 0);
            assert!(!archive.asked.iter().any(|url| url.contains("/pool/")));
            for view in &report.views {
                eprintln!("{name} {}: {}", view.id, view.summary());
            }
            eprintln!("{name}: the data phase would fetch {missing} files, {bytes} bytes");
        }
    }

    /// B22: the subset of `curl` of the real suites carries what `apt-get
    /// source` asks for each binary of the closure, nothing missing: every
    /// file of `curl`'s source package among them.
    fn curl_subset_has_its_sources(name: &str, pending: &Pending) {
        let subset = &pending.report.views[0];
        assert!(subset.sources > 10, "{name}: {}", subset.summary());
        assert_eq!(subset.missing_sources, Vec::<String>::new(), "{name}");
        let has = |path: &Path, extension: &str| path.extension().is_some_and(|e| e == extension);
        let curl_source: Vec<&Path> = pending.views["real"]
            .1
            .iter()
            .flat_map(|suite| suite.pool.iter().map(|file| Path::new(&file.path)))
            .filter(|path| {
                path.to_str()
                    .is_some_and(|text| text.contains("/c/curl/curl_"))
                    && !has(path, "deb")
            })
            .collect();
        assert!(
            curl_source.iter().any(|path| has(path, "dsc"))
                && curl_source.iter().any(|path| path
                    .to_str()
                    .is_some_and(|text| text.contains(".orig.tar."))),
            "{name}: {curl_source:?}"
        );
        eprintln!(
            "{name}: the curl subset's sources: {} files, {} bytes; missing Built-Using: {:?}",
            subset.sources, subset.source_bytes, subset.missing_built_using
        );
    }

    /// Every file below `dir`.
    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    files.push(path);
                }
            }
        }
        files
    }
}
