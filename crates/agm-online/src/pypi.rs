//! `agm sync` for a `pypi` repository (H4, DESIGN §7.3, decision 30): the
//! operator's exact inputs, for a target matrix.
//!
//! The metadata phase reads the `uv.lock`, `pylock.toml` and hashed
//! requirement files that `requirements` names (`agm_src_pypi`), then asks
//!
//! 1. the root of the simple API, every project with its serial: an
//!    online input, never a snapshot leaf;
//! 2. the simple page of each project an input names, as PEP 691 JSON
//!    (`?format=`, `docs/refs/pypi.md` §2), unless the previous selection
//!    holds it at the serial the root gives: an unchanged project is not
//!    asked at all;
//! 3. the JSON API page of each version wanted (decision 60), on the same
//!    rule.
//!
//! The data phase fetches the files each input names that fit a target,
//! each version's sdist, and each wheel's `.metadata`, every one checked
//! against the SHA-256 its page gives on arrival; one the store holds by
//! that hash is not asked. A lockfile's file must be on its project's page
//! with the same hash.
//!
//! The selection, `pypi-selection/1`, is written last and whole, after the
//! fetch index: a sync that fails keeps the previous one (as rustup's and
//! git's). It is online-only state, never a gap-crossing format. It holds
//! both plans of decision 40 (H16, `crate::pypi_plan`): every version with
//! its age in each, and the leaves only one of them serves.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read as _;
use std::path::Path;

use agm_core::build::SnapshotFile;
use agm_core::cjson;
use agm_core::root::Kind;
use agm_core::store::Hash;
use agm_src_http::{FetchIndex, IndexEntry};
use agm_src_pypi::{
    Closed, Closure, CoreMetadata, NeededMetadata, NeededSdist, Outcome, PopularRoot, Requirement,
    SdistRead, Version, Yanked, fitting_files, parse_core_metadata, parse_top_list,
    read_sdist_passes, root_requirements, sdist_files,
};
use agm_src_pypi::{
    Inputs, MetadataFile, SimpleFile, SimplePage, Target, Wanted, WantedFiles, file_version, fits,
    is_sdist, is_wheel, names_bytes, normalize_name, parse_hashed_requirements, parse_pylock,
    parse_release_json, parse_root_json, parse_simple_json, parse_uv_lock, release_url,
};
use serde::{Deserialize, Serialize};

use crate::config::{PypiPopularity, PypiRepository};
use crate::dir::Online;
use crate::error::Error;
use crate::kind::{Local, Missing, UpstreamSync};
use crate::pypi_plan::{
    Aged, CutRoot, OnePlan, PlanFrom, PlannedVersion, Plans, exactly, live_ages, plan_one,
    planned_versions, write_ages,
};
use crate::release::{Built, Planned};
use crate::rustup::{OnlineInput, SelectedLeaf};
use crate::sync::{Fetch, SyncReport, UrlJob};

/// The format of the selection document.
pub(crate) const SELECTION_FORMAT: &str = "pypi-selection/1";

/// The base of `PyPI`'s pages.
const BASE: &str = "https://pypi.org";

/// What makes `pypi.org` answer a simple page in JSON, whatever the
/// `Accept` (`docs/refs/pypi.md` §2): a literal `+`, as `%2B` gives HTML.
const JSON_QUERY: &str = "?format=application/vnd.pypi.simple.v1+json";

/// The hosts a leaf may be on (protocol §3.3).
const HOSTS: [&str; 2] = ["pypi.org", "files.pythonhosted.org"];

const MAX_ROOT: u64 = 256 * 1024 * 1024;
const MAX_PAGE: u64 = 64 * 1024 * 1024;
const MAX_RELEASE: u64 = 16 * 1024 * 1024;
const MAX_METADATA: u64 = 16 * 1024 * 1024;
/// The largest sdist read for its declarations (H15).
const MAX_SDIST: u64 = 1024 * 1024 * 1024;
const MAX_INPUT: u64 = 64 * 1024 * 1024;
const MAX_SELECTION: u64 = 64 * 1024 * 1024;
const MAX_LEAVES: usize = 1_000_000;
/// The path of the public name list (protocol §3.3).
const NAMES_PATH: &str = "pypi.org/.agm-names";
/// The most rounds of pages and metadata a closure takes.
const MAX_ROUNDS: usize = 1000;
/// The popularity list (H10, `docs/refs/pypi.md` §2).
pub(crate) const TOP_LIST_URL: &str =
    "https://hugovk.dev/top-pypi-packages/top-pypi-packages.min.json";
/// The largest popularity list read: the real one is 787,638 bytes.
const MAX_TOP_LIST: u64 = 16 * 1024 * 1024;

/// The URL of the root, in JSON.
fn root_url() -> String {
    format!("{BASE}/simple/{JSON_QUERY}")
}

/// The URL a project's simple page is asked at, in JSON.
fn page_url(project: &str) -> String {
    format!("{BASE}/simple/{project}/{JSON_QUERY}")
}

/// The snapshot path of a leaf's URL: a simple page's without its query.
fn leaf_path(url: &str) -> Result<String, String> {
    let url = url.strip_suffix(JSON_QUERY).unwrap_or(url);
    let path = agm_core::url::served_path(url).map_err(|error| error.to_string())?;
    let host = path.split_once('/').map_or(path, |(host, _)| host);
    if !HOSTS.contains(&host) {
        return Err(format!("{url}: not on a PyPI host"));
    }
    if path.split('/').any(|segment| segment.starts_with(".agm-")) {
        return Err(format!("{url}: a hidden name"));
    }
    Ok(path.to_string())
}

// ---------------------------------------------------------------------------
// the selection document
// ---------------------------------------------------------------------------

/// One project of a selection and its serial when its page was read.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Project {
    name: String,
    #[serde(deserialize_with = "cjson::int53")]
    serial: u64,
}

/// A complete `pypi-selection/1`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selection {
    agm: String,
    repository: String,
    upstream_point: String,
    conflicts: Vec<String>,
    cut: Vec<CutRoot>,
    new_cut: Vec<CutRoot>,
    projects: Vec<Project>,
    versions: Vec<PlannedVersion>,
    now_only: Vec<String>,
    new_only: Vec<String>,
    leaves: Vec<SelectedLeaf>,
    online_inputs: Vec<OnlineInput>,
}

impl Selection {
    fn new(
        repository: &str,
        projects: BTreeMap<String, u64>,
        leaves: BTreeMap<String, SelectedLeaf>,
        (root, list): (OnlineInput, Option<OnlineInput>),
        plans: Plans,
    ) -> Self {
        let leaves: Vec<SelectedLeaf> = leaves.into_values().collect();
        let mut online_inputs = vec![root];
        online_inputs.extend(list);
        Self {
            agm: SELECTION_FORMAT.to_string(),
            repository: repository.to_string(),
            upstream_point: point(&leaves, &online_inputs),
            conflicts: plans.conflicts,
            cut: plans.cut,
            new_cut: plans.new_cut,
            projects: projects
                .into_iter()
                .map(|(name, serial)| Project { name, serial })
                .collect(),
            versions: plans.versions,
            now_only: plans.now_only,
            new_only: plans.new_only,
            leaves,
            online_inputs,
        }
    }

    /// What it records of its two plans.
    pub(crate) fn plans(&self) -> Plans {
        Plans {
            versions: self.versions.clone(),
            cut: self.cut.clone(),
            new_cut: self.new_cut.clone(),
            conflicts: self.conflicts.clone(),
            now_only: self.now_only.clone(),
            new_only: self.new_only.clone(),
        }
    }

    /// Every leaf, sorted by path.
    pub(crate) fn leaves(&self) -> &[SelectedLeaf] {
        &self.leaves
    }

    /// The root this selection read, and the popularity list when it
    /// read one.
    pub(crate) fn online_inputs(&self) -> &[OnlineInput] {
        &self.online_inputs
    }

    fn validate(&self, repository: &str) -> Result<(), String> {
        if self.agm != SELECTION_FORMAT {
            return Err(format!("expected {SELECTION_FORMAT}, found {:?}", self.agm));
        }
        if self.repository != repository {
            return Err(format!("selection is for {:?}", self.repository));
        }
        if self.leaves.len() > MAX_LEAVES || self.projects.len() > MAX_LEAVES {
            return Err(format!("more than {MAX_LEAVES} leaves or projects"));
        }
        if self
            .projects
            .windows(2)
            .any(|pair| pair[0].name >= pair[1].name)
            || self
                .projects
                .iter()
                .any(|project| normalize_name(&project.name).ok().as_ref() != Some(&project.name))
        {
            return Err("projects are not sorted unique normalized names".to_string());
        }
        if self
            .leaves
            .windows(2)
            .any(|pair| pair[0].path >= pair[1].path)
        {
            return Err("leaves are not sorted by unique path".to_string());
        }
        for leaf in &self.leaves {
            if leaf_path(&leaf.url)? != leaf.path {
                return Err(format!("{}: not the path of its URL", leaf.url));
            }
        }
        let root = root_url();
        match self.online_inputs.as_slice() {
            [first] if first.url == root => {}
            [first, list] if first.url == root && list.url == TOP_LIST_URL => {}
            _ => {
                return Err(
                    "the online inputs are not the root and, for roots, the popularity list"
                        .to_string(),
                );
            }
        }
        if self.upstream_point != point(&self.leaves, &self.online_inputs) {
            return Err("upstream_point does not match the selection".to_string());
        }
        self.plans().check(&self.leaves)
    }
}

impl Plans {
    /// Each list sorted and unique, every version in some plan with its
    /// age and why together, and each path of one plan only a leaf the
    /// other plan does not serve.
    fn check(&self, leaves: &[SelectedLeaf]) -> Result<(), String> {
        let sorted = |list: &[String]| list.windows(2).all(|pair| pair[0] < pair[1]);
        if !sorted(&self.now_only) || !sorted(&self.new_only) || !sorted(&self.conflicts) {
            return Err("a list of the plans is not sorted and unique".to_string());
        }
        if self.cut.windows(2).any(|pair| pair[0] >= pair[1])
            || self.new_cut.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err("cut roots are not sorted and unique".to_string());
        }
        if self
            .versions
            .windows(2)
            .any(|pair| (&pair[0].name, &pair[0].version) >= (&pair[1].name, &pair[1].version))
        {
            return Err("versions are not sorted by name and version".to_string());
        }
        if let Some(version) = self.versions.iter().find(|version| {
            version.age.is_some() != version.why.is_some()
                || version.new_age.is_some() != version.new_why.is_some()
                || (version.age.is_none() && version.new_age.is_none())
        }) {
            return Err(format!(
                "{} {}: not in a plan with its age and why",
                version.name, version.version
            ));
        }
        let paths: BTreeSet<&str> = leaves.iter().map(|leaf| leaf.path.as_str()).collect();
        for path in self.now_only.iter().chain(&self.new_only) {
            if !paths.contains(path.as_str()) {
                return Err(format!("{path}: a plan's path that is not a leaf"));
            }
        }
        if self
            .now_only
            .iter()
            .any(|path| self.new_only.binary_search(path).is_ok())
        {
            return Err("a path is in both plans' own lists".to_string());
        }
        Ok(())
    }
}

/// `pypi <hex>` over the resolved records, NUL between fields.
fn point(leaves: &[SelectedLeaf], online_inputs: &[OnlineInput]) -> String {
    let mut hasher = Hash::hasher();
    for leaf in leaves {
        for part in [
            "L",
            &leaf.url,
            &leaf.path,
            &leaf.sha256.to_hex(),
            &leaf.size.to_string(),
        ] {
            hasher.update(part.as_bytes());
            hasher.update(&[0]);
        }
    }
    for input in online_inputs {
        for part in [
            "I",
            &input.url,
            &input.sha256.to_hex(),
            &input.size.to_string(),
        ] {
            hasher.update(part.as_bytes());
            hasher.update(&[0]);
        }
    }
    format!("pypi {}", hasher.finish().0.to_hex())
}

/// The selection of `repository`, if there is one.
///
/// # Errors
/// Returns an error when it cannot be read or is not a valid selection.
pub(crate) fn read_selection(
    online: &Online,
    repository: &PypiRepository,
) -> Result<Option<Selection>, Error> {
    let path = online.selection_path(&repository.id);
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::io(format!("reading {}", path.display()), error)),
    };
    let selection: Selection =
        cjson::from_reader(agm_core::fsio::Bounded::new(file, MAX_SELECTION))
            .map_err(|error| Error::state(path.display().to_string(), error))?;
    selection
        .validate(&repository.id)
        .map_err(|error| Error::state(path.display().to_string(), error))?;
    Ok(Some(selection))
}

/// Replace the selection, atomically.
fn write_selection(online: &Online, selection: &Selection) -> Result<(), Error> {
    selection
        .validate(&selection.repository)
        .map_err(|error| Error::selection(&selection.repository, error))?;
    let path = online.selection_path(&selection.repository);
    agm_core::fsio::write_atomic_with(&path, |out| {
        cjson::to_writer(out, selection).map_err(std::io::Error::other)
    })
    .map_err(|error| Error::io(format!("writing {}", path.display()), error))
}

// ---------------------------------------------------------------------------
// the adapter
// ---------------------------------------------------------------------------

/// One file of the data phase, its hash known from its page.
#[derive(Clone, Debug)]
struct DataFile {
    url: String,
    path: String,
    expected: Option<Hash>,
    size: Option<u64>,
}

/// What the metadata phase leaves for the data phase.
struct Pending {
    index: FetchIndex,
    projects: BTreeMap<String, u64>,
    leaves: BTreeMap<String, SelectedLeaf>,
    root: OnlineInput,
    list: Option<OnlineInput>,
    data: Vec<DataFile>,
    plans: Plans,
}

/// The adapter of the one `pypi` repository.
pub(crate) struct Adapter<'a> {
    repository: &'a PypiRepository,
    pending: Option<Pending>,
    fetched: u64,
    unchanged: u64,
    notes: Vec<String>,
    failed: Vec<String>,
}

impl<'a> Adapter<'a> {
    pub(crate) fn new(repository: &'a PypiRepository) -> Self {
        Self {
            repository,
            pending: None,
            fetched: 0,
            unchanged: 0,
            notes: Vec::new(),
            failed: Vec::new(),
        }
    }
}

/// A view's failure, which keeps its previous selection.
fn view_message(error: &Error) -> String {
    format!("{error}; previous selection stays")
}

impl UpstreamSync for Adapter<'_> {
    fn metadata<'a>(
        &'a mut self,
        online: &'a Online,
        fetch: &'a Fetch<'a>,
        _now: jiff::Timestamp,
    ) -> Local<'a, Result<(), Error>> {
        Box::pin(async move {
            let mut run = Run::new(online, fetch, self.repository);
            let result = run.metadata().await;
            self.fetched += run.fetched;
            self.unchanged += run.unchanged;
            self.notes.append(&mut run.notes);
            match result {
                Ok(pending) => {
                    self.pending = Some(pending);
                    Ok(())
                }
                Err(error) if error.is_view() => {
                    Err(Error::selection(&self.repository.id, view_message(&error)))
                }
                Err(error) => Err(error),
            }
        })
    }

    fn missing(&self, online: &Online) -> Result<Missing, Error> {
        let mut missing = Missing::default();
        for file in self.pending.iter().flat_map(|pending| &pending.data) {
            if let Some(hash) = file.expected
                && online.store.contains(&hash)?
            {
                continue;
            }
            match file.size {
                Some(size) => missing.bytes = missing.bytes.saturating_add(size),
                None => missing.unknown += 1,
            }
        }
        Ok(missing)
    }

    fn data<'a>(
        &'a mut self,
        online: &'a Online,
        fetch: &'a Fetch<'a>,
        view: &'a str,
    ) -> Local<'a, Result<(), Error>> {
        Box::pin(async move {
            if view != self.repository.id {
                return Err(Error::Config(format!("{view}: not the pypi repository")));
            }
            let Some(pending) = self.pending.take() else {
                return Ok(());
            };
            let mut run = Run::new(online, fetch, self.repository);
            let result = run.data(pending).await;
            self.fetched += run.fetched;
            self.unchanged += run.unchanged;
            match result {
                Ok(selection) => self.notes.push(format!(
                    "{view}: {} projects, {} files and pages selected, {} already in the store",
                    selection.projects.len(),
                    selection.leaves.len(),
                    run.known
                )),
                Err(error) if error.is_view() => self.failed.push(view_message(&error)),
                Err(error) => return Err(error),
            }
            Ok(())
        })
    }

    fn finish(self: Box<Self>, report: &mut SyncReport) {
        report.fetched += self.fetched;
        report.unchanged += self.unchanged;
        report.notes.extend(self.notes);
        report.failed.extend(self.failed);
    }

    fn plan(&self, online: &Online, view: &str) -> Result<Built, Error> {
        plan_selection(online, self.repository, view)
    }

    fn explain(
        &self,
        online: &Online,
        view: &str,
        package: Option<&str>,
    ) -> Result<Option<String>, Error> {
        if view != self.repository.id {
            return Err(Error::Config(format!("{view}: not the pypi repository")));
        }
        explain(online, self.repository, package).map(Some)
    }
}

/// The snapshot of the selection (H6, protocol §3.3): the leaves of a
/// plan, as the store holds them, and `pypi.org/.agm-names`, the name of
/// every project of the root it names. Of its two plans (H16, decision
/// 40), the one that makes no new snapshot, and instead the one that does,
/// which records its ages.
fn plan_selection(
    online: &Online,
    repository: &PypiRepository,
    view: &str,
) -> Result<Built, Error> {
    if view != repository.id {
        return Err(Error::Config(format!("{view}: not the pypi repository")));
    }
    let Some(selection) = read_selection(online, repository)? else {
        return Ok(Built::Skip(format!(
            "{view}: nothing synced yet; run `agm sync`"
        )));
    };
    let plans = selection.plans();
    let names = names_leaf(online, view, &selection)?;
    let planned = |other_only: &[String]| -> Result<Planned, Error> {
        let mut files = Vec::with_capacity(selection.leaves.len() + 1);
        for leaf in &selection.leaves {
            if other_only.binary_search(&leaf.path).is_ok() {
                continue;
            }
            let size = online.store.size(&leaf.sha256)?;
            if size != Some(leaf.size) {
                return Err(Error::plan(
                    view,
                    format!("{} is missing or damaged; run `agm sync`", leaf.path),
                ));
            }
            files.push(SnapshotFile {
                path: leaf.path.clone(),
                hash: leaf.sha256,
                size: leaf.size,
            });
        }
        let count = files.len();
        files.push(names.clone());
        Ok(Planned {
            files,
            upstream_point: selection.upstream_point.clone(),
            note: format!(" ({} projects, {count} leaves)", selection.projects.len()),
            kind: Kind::Pypi,
            view: None,
            instead: None,
            recorded: None,
        })
    };
    let mut with_ages = planned(&plans.now_only)?;
    let aged: Vec<Aged> = plans
        .versions
        .iter()
        .filter_map(|version| {
            Some(Aged {
                name: version.name.clone(),
                version: version.version.clone(),
                age: version.new_age?,
                locked: version.locked,
            })
        })
        .collect();
    let path = online.ages_path(view);
    let id = view.to_string();
    with_ages.recorded = Some(Box::new(move |_seq, root| {
        write_ages(&path, &id, root, aged)
    }));
    // Both plans serving the same leaves make the same snapshot, and only
    // the ages differ: the one that ages is recorded only when it is not
    // the live snapshot, as cargo's (decision 40).
    if plans.now_only.is_empty() && plans.new_only.is_empty() {
        return Ok(Built::Go(with_ages));
    }
    let mut as_is = planned(&plans.new_only)?;
    as_is.instead = Some(Box::new(with_ages));
    Ok(Built::Go(as_is))
}

/// The report of `agm plan --dry-run`, or why `package` is in or out
/// (`--explain`), for the plan `agm plan` would record (H16, DESIGN §6),
/// from the two plans the sync recorded, without planning again. When
/// either is the live snapshot, which it is once `agm plan` recorded one,
/// the next plan is unchanged and ages nothing: that plan is reported,
/// with the live ages. Otherwise the next plan is a new snapshot, the
/// second plan.
fn explain(
    online: &Online,
    repository: &PypiRepository,
    package: Option<&str>,
) -> Result<String, Error> {
    let Some(selection) = read_selection(online, repository)? else {
        return Ok("nothing synced yet; run `agm sync`\n".to_string());
    };
    let Built::Go(mut planned) = plan_selection(online, repository, &repository.id)? else {
        return Ok("nothing synced yet; run `agm sync`\n".to_string());
    };
    let instead = planned.instead.take();
    planned.recorded = None;
    let is_live = |planned: Planned| {
        crate::release::is_live(online, "1970-01-01T00:00:00Z", &repository.id, planned)
    };
    // Which plan is live, if one is: the first, or the second.
    let live = if is_live(planned)? {
        Some(false)
    } else if let Some(mut instead) = instead {
        instead.recorded = None;
        is_live(*instead)?.then_some(true)
    } else {
        None
    };
    let plans = selection.plans();
    let text = if let Some(second) = live {
        let ages: BTreeMap<(String, String), u32> = live_ages(online, &repository.id)?
            .into_iter()
            .map(|aged| ((aged.name, aged.version), aged.age))
            .collect();
        let report =
            crate::pypi_plan::report(&plans, &repository.drop, second, Some(&ages), package);
        format!("next plan: unchanged, nothing ages\n{report}")
    } else {
        let report = crate::pypi_plan::report(&plans, &repository.drop, true, None, package);
        format!("next plan: a new snapshot\n{report}")
    };
    Ok(text)
}

/// `pypi.org/.agm-names` (protocol §3.3): every project of the root the
/// selection read, by its normalized name, sorted by bytes; written to
/// the store.
fn names_leaf(online: &Online, view: &str, selection: &Selection) -> Result<SnapshotFile, Error> {
    let root_url = root_url();
    let Some(root) = selection
        .online_inputs
        .iter()
        .find(|input| input.url == root_url)
    else {
        return Err(Error::plan(view, "the selection names no root"));
    };
    let bytes = online
        .store
        .get(&root.sha256)?
        .ok_or_else(|| Error::plan(view, "the root is not in the store; run `agm sync`"))?;
    let text = String::from_utf8(bytes).map_err(|_| Error::plan(view, "the root is not UTF-8"))?;
    let root =
        parse_root_json(&text).map_err(|error| Error::plan(view, format!("the root: {error}")))?;
    drop(text);
    let names: Vec<String> = root
        .projects
        .iter()
        .filter_map(|project| normalize_name(&project.name).ok())
        .collect();
    let bytes = names_bytes(names);
    let hash = Hash::of(&bytes);
    online.store.insert(&hash, &bytes)?;
    Ok(SnapshotFile {
        path: NAMES_PATH.to_string(),
        hash,
        size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
    })
}

// ---------------------------------------------------------------------------
// one sync
// ---------------------------------------------------------------------------

/// One phase of one sync.
struct Run<'a> {
    online: &'a Online,
    fetch: &'a Fetch<'a>,
    repository: &'a PypiRepository,
    fetched: u64,
    unchanged: u64,
    /// Files the store held by their hash, not asked.
    known: u64,
    notes: Vec<String>,
}

/// `page` without every version one of whose files is in `unavailable`
/// (I13): none of its files and not in `versions`, so the closure picks
/// another version on every target, as if upstream had none. Returns the
/// versions left out.
fn without_named(
    mut page: SimplePage,
    project: &str,
    unavailable: &BTreeSet<Hash>,
) -> (SimplePage, BTreeSet<agm_src_pypi::Version>) {
    let gone: BTreeSet<agm_src_pypi::Version> = page
        .files
        .iter()
        .filter(|file| {
            file.sha256
                .as_deref()
                .and_then(|hex| Hash::from_hex(hex).ok())
                .is_some_and(|hash| unavailable.contains(&hash))
        })
        .filter_map(|file| file_version(&file.filename, project))
        .collect();
    if !gone.is_empty() {
        page.files.retain(|file| {
            file_version(&file.filename, project).is_none_or(|version| !gone.contains(&version))
        });
        page.versions.retain(|version| {
            version
                .parse::<agm_src_pypi::Version>()
                .map_or(true, |version| !gone.contains(&version))
        });
    }
    (page, gone)
}

/// The pages read, by project.
#[derive(Default)]
struct Pages {
    pages: BTreeMap<String, SimplePage>,
    /// The projects whose page was kept by its serial.
    kept: BTreeSet<String>,
}

/// What the metadata phase reads and builds.
struct State {
    index: FetchIndex,
    /// Every project of the root and its serial, sorted by name.
    serials: Vec<(String, u64)>,
    previous: Option<Selection>,
    /// Every page and metadata file read, by path: the selection's leaves
    /// are those a plan serves (H17).
    read: BTreeMap<String, SelectedLeaf>,
    pages: Pages,
}

impl State {
    /// The root's serial of `project`; `None` when it is not on `PyPI`.
    fn serial(&self, project: &str) -> Option<u64> {
        self.serials
            .binary_search_by(|(name, _)| name.as_str().cmp(project))
            .ok()
            .map(|at| self.serials[at].1)
    }
}

impl<'a> Run<'a> {
    fn new(online: &'a Online, fetch: &'a Fetch<'a>, repository: &'a PypiRepository) -> Self {
        Self {
            online,
            fetch,
            repository,
            fetched: 0,
            unchanged: 0,
            known: 0,
            notes: Vec::new(),
        }
    }

    fn fail(&self, message: impl std::fmt::Display) -> Error {
        Error::selection(&self.repository.id, message)
    }

    /// The metadata phase.
    async fn metadata(&mut self) -> Result<Pending, Error> {
        let mut inputs = self.inputs()?;
        let mut state = State {
            index: self.online.fetch_index(&self.repository.id),
            serials: Vec::new(),
            previous: read_selection(self.online, self.repository)?,
            read: BTreeMap::new(),
            pages: Pages::default(),
        };
        let root = self.root(&mut state).await?;
        // What a site wished for, first: pins of this run only (I11).
        let mut pins = self.wished(&mut state).await?;
        pins.extend(self.repository.pins.iter().cloned());
        pins.append(&mut inputs.pins);
        let conflicts = self.drop_from(&mut inputs.wanted, &mut pins);
        let locked: BTreeSet<String> = inputs
            .wanted
            .iter()
            .map(|wanted| wanted.project.clone())
            .collect();
        if let Some(missing) = locked.iter().find(|name| state.serial(name).is_none()) {
            return Err(self.fail(format!("{missing} is not a project of PyPI")));
        }
        self.pages(&mut state, &locked).await?;
        let previous = self.live_versions(&mut state).await?;
        let (list, roots) = match &self.repository.popularity {
            Some(view) => {
                let (list, roots) = self.popular_roots(&mut state, view).await?;
                (Some(list), roots)
            }
            None => (None, Vec::new()),
        };
        // Every root, pin and sticky version closed together, so each
        // one's closure is read before the budget decides (H10).
        let requirements = self.requirements(&state, &pins, &roots, &previous)?;
        let (closure, closed) = self.close(&mut state, &requirements).await?;
        inputs.notes.extend(closed.notes);
        let pinned = if pins.is_empty() {
            Vec::new()
        } else {
            let Outcome::Done(closed) = closure.run(&pins) else {
                return Err(self.fail("the pins' closure is not complete"));
            };
            pinned_versions(&closed)
        };
        let repository = self.repository;
        let from = PlanFrom {
            repository: &repository.id,
            closure: &closure,
            targets: &repository.targets,
            locked: &inputs.wanted,
            pinned: &pinned,
            previous: &previous,
            stick: repository.stick,
            popular: repository
                .popularity
                .as_ref()
                .map(|view| (roots.as_slice(), view.versions, repository.budget)),
        };
        let mut files = |wanted: &[Wanted]| -> Result<Vec<(String, u64)>, Error> {
            Ok(self
                .wanted_data(&state, wanted)?
                .into_values()
                .map(|file| (file.url, file.size.unwrap_or(0)))
                .collect())
        };
        let now = plan_one(&from, false, &mut files)?;
        let new = plan_one(&from, true, &mut files)?;
        inputs.notes.extend(now.note.clone());
        inputs.notes.extend(
            conflicts
                .iter()
                .map(|conflict| format!("`drop` wins over {conflict}")),
        );
        self.notes.extend(
            inputs
                .notes
                .iter()
                .map(|note| format!("{}: {note}", self.repository.id)),
        );
        let (data, leaves, plans) = self.both_plans(&mut state, now, new, conflicts).await?;
        // A file noted once per plan is one note.
        let mut seen = BTreeSet::new();
        self.notes.retain(|note| seen.insert(note.clone()));
        let projects = state
            .pages
            .pages
            .iter()
            .map(|(name, page)| (name.clone(), page.last_serial.unwrap_or(0)))
            .collect();
        Ok(Pending {
            index: state.index,
            projects,
            leaves,
            root,
            list,
            data: data.into_values().collect(),
            plans,
        })
    }

    /// The projects this run's wishes and scan ask of the repository (I11,
    /// protocol §10), as pins: a project the index does not list, or a
    /// version its page does not, is dropped with a note instead of
    /// failing the view.
    async fn wished(&mut self, state: &mut State) -> Result<Vec<Requirement>, Error> {
        let Some(asked) = self.online.asked.pypi.get(&self.repository.id) else {
            return Ok(Vec::new());
        };
        let mut kept = Vec::new();
        for (project, version) in asked {
            if state.serial(project).is_some() {
                kept.push((project.clone(), version.clone()));
            } else {
                self.notes.push(format!(
                    "{}: the wish for {project} is dropped: not a project of PyPI",
                    self.repository.id
                ));
            }
        }
        let projects: BTreeSet<String> = kept
            .iter()
            .filter(|(_, version)| version.is_some())
            .map(|(project, _)| project.clone())
            .collect();
        self.pages(state, &projects).await?;
        let mut pins = Vec::new();
        for (project, version) in kept {
            let text = match &version {
                Some(version) => {
                    let page = &state.pages.pages[&project];
                    let listed = page.versions.iter().any(|listed| listed == version)
                        || page.files.iter().any(|file| {
                            file_version(&file.filename, &project)
                                .is_some_and(|found| found.to_string() == *version)
                        });
                    if !listed {
                        self.notes.push(format!(
                            "{}: the wish for {project} {version} is dropped: no such version",
                            self.repository.id
                        ));
                        continue;
                    }
                    format!("{project}=={version}")
                }
                None => project.clone(),
            };
            match text.parse::<Requirement>() {
                Ok(pin) => pins.push(pin),
                Err(error) => self.notes.push(format!(
                    "{}: the wish for {text} is dropped: {error}",
                    self.repository.id
                )),
            }
        }
        Ok(pins)
    }

    /// The live snapshot's versions, which may stay (H16), with their
    /// pages: those of a project `drop` names or `PyPI` lacks are gone.
    async fn live_versions(&mut self, state: &mut State) -> Result<Vec<Aged>, Error> {
        let previous: Vec<Aged> = live_ages(self.online, &self.repository.id)?
            .into_iter()
            .filter(|aged| {
                !self.repository.drop.contains(&aged.name) && state.serial(&aged.name).is_some()
            })
            .collect();
        let projects: BTreeSet<String> = previous.iter().map(|aged| aged.name.clone()).collect();
        self.pages(state, &projects).await?;
        Ok(previous)
    }

    /// What the selection records of both plans, and the files of both:
    /// the JSON API pages of their versions read, the leaves read that a
    /// plan serves, and those only one serves. What was read only to plan,
    /// a cut root's page or the metadata of a version not chosen, is no
    /// leaf: the fetch index and the store keep it for the next sync (H17).
    async fn both_plans(
        &mut self,
        state: &mut State,
        first: OnePlan,
        second: OnePlan,
        conflicts: Vec<String>,
    ) -> Result<
        (
            BTreeMap<String, DataFile>,
            BTreeMap<String, SelectedLeaf>,
            Plans,
        ),
        Error,
    > {
        let (as_is, aging) = (first.wanted(), second.wanted());
        let mut wanted = as_is.clone();
        wanted.extend(aging.iter().cloned());
        self.releases(state, &wanted).await?;
        let data = self.wanted_data(state, &wanted)?;
        let first_paths = self.plan_paths(state, &as_is)?;
        let second_paths = self.plan_paths(state, &aging)?;
        let only = |one: &BTreeSet<String>, other: &BTreeSet<String>| -> Vec<String> {
            one.difference(other).cloned().collect()
        };
        let leaves = state
            .read
            .iter()
            .filter(|(path, _)| first_paths.contains(*path) || second_paths.contains(*path))
            .map(|(path, leaf)| (path.clone(), leaf.clone()))
            .collect();
        let plans = Plans {
            versions: planned_versions(&first, &second, &self.version_bytes(state, &wanted)?),
            now_only: only(&first_paths, &second_paths),
            new_only: only(&second_paths, &first_paths),
            cut: first.cut,
            new_cut: second.cut,
            conflicts,
        };
        Ok((data, leaves, plans))
    }

    /// Take out of the inputs and pins what `drop` names (DESIGN §6.3):
    /// each a conflict, `drop` winning.
    fn drop_from(&self, wanted: &mut Vec<Wanted>, pins: &mut Vec<Requirement>) -> Vec<String> {
        let drop = &self.repository.drop;
        let mut conflicts = BTreeSet::new();
        wanted.retain(|wanted| {
            let dropped = drop.contains(&wanted.project);
            if dropped {
                conflicts.insert(format!("{} {}", wanted.project, wanted.version));
            }
            !dropped
        });
        pins.retain(|pin| {
            let dropped = normalize_name(&pin.name).is_ok_and(|name| drop.contains(&name));
            if dropped {
                conflicts.insert(pin.to_string());
            }
            !dropped
        });
        conflicts.into_iter().collect()
    }

    /// What the closure reads for: the pins, each root's versions, and
    /// each sticky version but those an input locked, as a pin of itself,
    /// when its page still has a file of it that fits.
    fn requirements(
        &self,
        state: &State,
        pins: &[Requirement],
        roots: &[PopularRoot],
        previous: &[Aged],
    ) -> Result<Vec<Requirement>, Error> {
        let targets = &self.repository.targets;
        let mut requirements = pins.to_vec();
        if let Some(view) = &self.repository.popularity {
            for root in roots {
                let page = &state.pages.pages[&root.project];
                requirements.extend(
                    root_requirements(page, &root.project, targets, view.versions)
                        .map_err(|error| self.fail(error))?,
                );
            }
        }
        for aged in previous.iter().filter(|aged| !aged.locked) {
            let (Ok(version), Some(page)) = (
                aged.version.parse::<Version>(),
                state.pages.pages.get(&aged.name),
            ) else {
                continue;
            };
            let fits = fitting_files(page, &aged.name, &version, targets, true)
                .is_ok_and(|files| !files.is_empty());
            if fits && let Some(requirement) = exactly(&aged.name, &version) {
                requirements.push(requirement);
            }
        }
        Ok(requirements)
    }

    /// The leaf paths a plan's versions serve: their files, the JSON API
    /// page of each and the page of its project.
    fn plan_paths(&mut self, state: &State, wanted: &[Wanted]) -> Result<BTreeSet<String>, Error> {
        let mut paths: BTreeSet<String> = self.wanted_data(state, wanted)?.into_keys().collect();
        for wanted in wanted {
            let url = release_of(&state.pages.pages[&wanted.project], wanted);
            paths.insert(leaf_path(&url).map_err(|error| self.fail(error))?);
            paths.insert(leaf_path(&page_url(&wanted.project)).map_err(|error| self.fail(error))?);
        }
        Ok(paths)
    }

    /// The bytes of each version's files, by its page's sizes.
    fn version_bytes(
        &mut self,
        state: &State,
        wanted: &[Wanted],
    ) -> Result<BTreeMap<(String, Version), u64>, Error> {
        let mut files: BTreeMap<(String, Version), BTreeMap<String, u64>> = BTreeMap::new();
        for wanted in wanted {
            let page = &state.pages.pages[&wanted.project];
            let key = (wanted.project.clone(), wanted.version.clone());
            for file in self.files_of(page, wanted)? {
                if let Some(size) = file.size {
                    files.entry(key.clone()).or_default().insert(file.url, size);
                }
            }
        }
        Ok(files
            .into_iter()
            .map(|(key, sizes)| (key, sizes.values().sum()))
            .collect())
    }

    /// The files of `wanted`, each once.
    fn wanted_data(
        &mut self,
        state: &State,
        wanted: &[Wanted],
    ) -> Result<BTreeMap<String, DataFile>, Error> {
        let mut data = BTreeMap::new();
        for wanted in wanted {
            let page = &state.pages.pages[&wanted.project];
            for file in self.files_of(page, wanted)? {
                add_data(&mut data, file).map_err(|error| self.fail(error))?;
            }
        }
        Ok(data)
    }

    /// The popularity list, and the roots of `view` from it (H10): its top
    /// N, less those `exclude` matches and those `PyPI`'s root does not
    /// list, each worth its downloads plus one; their pages read.
    async fn popular_roots(
        &mut self,
        state: &mut State,
        view: &PypiPopularity,
    ) -> Result<(OnlineInput, Vec<PopularRoot>), Error> {
        let previous = state.index.get(TOP_LIST_URL)?;
        let entry = self
            .fetch_one(
                &mut state.index,
                UrlJob::plain(TOP_LIST_URL, previous),
                MAX_TOP_LIST,
            )
            .await?;
        let text = self.read_text(&entry.url, entry.sha256, entry.size, MAX_TOP_LIST)?;
        let list =
            parse_top_list(&text).map_err(|error| self.fail(format!("{TOP_LIST_URL}: {error}")))?;
        drop(text);
        let (mut excluded, mut absent) = (0, 0);
        let mut roots = Vec::new();
        for row in list
            .rows
            .iter()
            .take(usize::try_from(view.top).unwrap_or(usize::MAX))
        {
            if self.repository.drop.contains(&row.project)
                || view
                    .exclude
                    .iter()
                    .any(|pattern| crate::glob::matches(pattern, &row.project))
            {
                excluded += 1;
            } else if state.serial(&row.project).is_none() {
                absent += 1;
            } else {
                roots.push(PopularRoot {
                    project: row.project.clone(),
                    score: row.downloads.saturating_add(1),
                });
            }
        }
        self.notes.push(format!(
            "{}: the popularity list of {}: {} roots, {excluded} excluded, {absent} not on PyPI",
            self.repository.id,
            list.last_update,
            roots.len()
        ));
        let projects: BTreeSet<String> = roots.iter().map(|root| root.project.clone()).collect();
        self.pages(state, &projects).await?;
        Ok((
            OnlineInput {
                url: TOP_LIST_URL.to_string(),
                sha256: entry.sha256,
                size: entry.size,
            },
            roots,
        ))
    }

    /// The inputs `requirements` names, each read by its name.
    fn inputs(&self) -> Result<Inputs, Error> {
        let mut inputs = Inputs::default();
        for pattern in &self.repository.requirements {
            for path in crate::cargo::expand(&self.online.dir, pattern)? {
                let read = read_input(&path, &self.repository.targets)
                    .map_err(|error| self.fail(format!("{}: {error}", path.display())))?;
                inputs.wanted.extend(read.wanted);
                inputs.pins.extend(read.pins);
                inputs.notes.extend(read.notes);
            }
        }
        Ok(inputs)
    }

    /// The root, and every project's serial into `state`.
    async fn root(&mut self, state: &mut State) -> Result<OnlineInput, Error> {
        let url = root_url();
        let previous = state.index.get(&url)?;
        let entry = self
            .fetch_one(&mut state.index, UrlJob::plain(&url, previous), MAX_ROOT)
            .await?;
        let bytes = self.read(&entry, MAX_ROOT)?;
        let text = String::from_utf8(bytes).map_err(|_| self.fail("the root is not UTF-8"))?;
        let root =
            parse_root_json(&text).map_err(|error| self.fail(format!("the root: {error}")))?;
        drop(text);
        state.serials = root
            .projects
            .into_iter()
            .filter_map(|project| {
                let name = normalize_name(&project.name).ok()?;
                Some((name, project.last_serial.unwrap_or(0)))
            })
            .collect();
        state.serials.sort();
        state.serials.dedup_by(|right, left| right.0 == left.0);
        Ok(OnlineInput {
            url,
            sha256: entry.sha256,
            size: entry.size,
        })
    }

    /// The pages of `projects` not read yet: kept when the previous
    /// selection read them at the root's serial, asked otherwise.
    async fn pages(&mut self, state: &mut State, projects: &BTreeSet<String>) -> Result<(), Error> {
        let mut jobs = Vec::new();
        let mut new = Vec::new();
        for project in projects {
            if state.pages.pages.contains_key(project) {
                continue;
            }
            let serial = state.serial(project).unwrap_or(0);
            let url = page_url(project);
            new.push(project.clone());
            let known = state.index.get(&url)?;
            if let Some(leaf) = self.kept(state.previous.as_ref(), project, serial, &url, known)? {
                state.pages.kept.insert(project.clone());
                state.read.insert(leaf.path.clone(), leaf);
            } else {
                jobs.push(UrlJob::plain(&url, state.index.get(&url)?));
            }
        }
        for entry in self.fetch_all(&mut state.index, jobs, MAX_PAGE).await? {
            let leaf = self.leaf(&entry)?;
            state.read.insert(leaf.path.clone(), leaf);
        }
        for project in new {
            let path = leaf_path(&page_url(&project)).map_err(|error| self.fail(error))?;
            let leaf = &state.read[&path];
            let text = self.read_text(&leaf.url, leaf.sha256, leaf.size, MAX_PAGE)?;
            let page = parse_simple_json(&text)
                .map_err(|error| self.fail(format!("{}: {error}", leaf.url)))?;
            if page.name.as_deref().is_some_and(|name| name != project) {
                return Err(self.fail(format!("{}: the page of another project", leaf.url)));
            }
            let page = self.available(&project, page);
            state.pages.pages.insert(project, page);
        }
        Ok(())
    }

    /// `page` without the versions an alternatives repair named a file of
    /// (I13), with a note when there are some.
    fn available(&mut self, project: &str, page: SimplePage) -> SimplePage {
        let Some(unavailable) = self.online.asked.unavailable.get(&self.repository.id) else {
            return page;
        };
        let (page, gone) = without_named(page, project, unavailable);
        if !gone.is_empty() {
            self.notes.push(format!(
                "{}: {project} {} left out for this run, a file named for alternatives",
                self.repository.id,
                gone.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        page
    }

    /// The closure of `roots` (H5): rounds of pages and metadata files
    /// until it has what it needs.
    async fn close(
        &mut self,
        state: &mut State,
        roots: &[Requirement],
    ) -> Result<(Closure, Closed), Error> {
        let mut closure = Closure::new(&self.repository.targets, self.repository.extras.clone());
        for project in &self.repository.drop {
            closure.add_dropped(project);
        }
        let mut added = BTreeSet::new();
        for _ in 0..MAX_ROUNDS {
            for (project, page) in &state.pages.pages {
                if added.insert(project.clone()) {
                    closure.add_page(project, page.clone());
                }
            }
            match closure.run(roots) {
                Outcome::Done(closed) => return Ok((closure, closed)),
                Outcome::Need {
                    pages,
                    metadata,
                    sdists,
                } => {
                    let mut fetch = BTreeSet::new();
                    for project in pages {
                        if state.serial(&project).is_some() {
                            fetch.insert(project);
                        } else {
                            closure.add_absent(&project);
                        }
                    }
                    self.pages(state, &fetch).await?;
                    for (url, metadata) in self.metadata_files(state, metadata).await? {
                        closure.add_metadata(&url, metadata);
                    }
                    for (url, read) in self.sdist_reads(state, sdists).await? {
                        closure.add_sdist(&url, read);
                    }
                }
            }
        }
        Err(self.fail(format!("the closure did not end in {MAX_ROUNDS} rounds")))
    }

    /// Metadata files, from the store by their hash or fetched; each a
    /// leaf.
    async fn metadata_files(
        &mut self,
        state: &mut State,
        needed: BTreeSet<NeededMetadata>,
    ) -> Result<Vec<(String, CoreMetadata)>, Error> {
        let mut found = Vec::new();
        let mut jobs = Vec::new();
        for needed in needed {
            let expected = needed
                .sha256
                .as_deref()
                .map(Hash::from_hex)
                .transpose()
                .map_err(|error| self.fail(error))?;
            if let Some(hash) = expected
                && let Some(size) = self.online.store.size(&hash)?
            {
                found.push((needed.url, hash, size));
                continue;
            }
            jobs.push(UrlJob {
                previous: state.index.get(&needed.url)?,
                url: needed.url,
                expected,
                expected_size: None,
                signed: None,
            });
        }
        for entry in self.fetch_all(&mut state.index, jobs, MAX_METADATA).await? {
            found.push((entry.url, entry.sha256, entry.size));
        }
        let mut read = Vec::with_capacity(found.len());
        for (url, sha256, size) in found {
            let text = self.read_text(&url, sha256, size, MAX_METADATA)?;
            let metadata =
                parse_core_metadata(&text).map_err(|error| self.fail(format!("{url}: {error}")))?;
            let path = leaf_path(&url).map_err(|error| self.fail(error))?;
            state.read.insert(
                path.clone(),
                SelectedLeaf {
                    url: url.clone(),
                    path,
                    sha256,
                    size,
                },
            );
            read.push((url, metadata));
        }
        Ok(read)
    }

    /// What sdists declare (H15), each from the store by its hash or
    /// fetched, then read as a stream. An sdist is a file the closure
    /// selects, so the data phase finds it in the store. One that cannot
    /// be unpacked is a note, not a failure.
    async fn sdist_reads(
        &mut self,
        state: &mut State,
        needed: BTreeSet<NeededSdist>,
    ) -> Result<Vec<(String, SdistRead)>, Error> {
        let mut found = Vec::new();
        let mut jobs = Vec::new();
        let mut names = BTreeMap::new();
        for needed in needed {
            let expected = needed
                .sha256
                .as_deref()
                .map(Hash::from_hex)
                .transpose()
                .map_err(|error| self.fail(error))?;
            names.insert(needed.url.clone(), needed.filename.clone());
            if let Some(hash) = expected
                && let Some(size) = self.online.store.size(&hash)?
            {
                found.push((needed.url, hash, size));
                continue;
            }
            jobs.push(UrlJob {
                previous: state.index.get(&needed.url)?,
                url: needed.url,
                expected,
                expected_size: needed.size,
                signed: None,
            });
        }
        for entry in self.fetch_all(&mut state.index, jobs, MAX_SDIST).await? {
            found.push((entry.url, entry.sha256, entry.size));
        }
        let mut reads = Vec::with_capacity(found.len());
        for (url, sha256, size) in found {
            let filename = names.get(&url).cloned().unwrap_or_default();
            // Each pass streams the stored body again, its hash checked.
            let read = read_sdist_passes(&filename, |wanted| {
                self.read_sdist_blob(&url, &filename, sha256, size, wanted)
            })?;
            reads.push((url, read));
        }
        Ok(reads)
    }

    /// Stream a stored sdist into its files, those `wanted` kept, checking
    /// its hash and size as it is read: the outer error is the store's, the
    /// inner one the archive's.
    fn read_sdist_blob(
        &self,
        url: &str,
        filename: &str,
        sha256: Hash,
        size: u64,
        wanted: &BTreeSet<String>,
    ) -> Result<Result<agm_src_pypi::SdistFiles, agm_src_pypi::Error>, Error> {
        struct Hashing<R> {
            inner: R,
            hasher: agm_core::store::Hasher,
        }
        impl<R: std::io::Read> std::io::Read for Hashing<R> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let count = self.inner.read(buffer)?;
                self.hasher.update(&buffer[..count]);
                Ok(count)
            }
        }
        if size > MAX_SDIST {
            return Err(self.fail(format!("{url}: larger than {MAX_SDIST} bytes")));
        }
        let blob = self
            .online
            .store
            .open_blob(&sha256)?
            .ok_or_else(|| Error::state(url, "not in the store"))?;
        let mut reader = Hashing {
            inner: blob.take(size.saturating_add(1)),
            hasher: Hash::hasher(),
        };
        let files = sdist_files(filename, &mut reader, wanted);
        std::io::copy(&mut reader, &mut std::io::sink())
            .map_err(|error| Error::io(format!("reading {url}"), error))?;
        if reader.hasher.finish() != (sha256, size) {
            return Err(Error::state(url, "the stored body is not the one recorded"));
        }
        Ok(files)
    }

    /// What `url` was when its project's serial is still `serial`, the
    /// previous sync having read the project there, and the store still
    /// has it: the previous leaf, or for a page read only to plan, the
    /// fetch index's entry, `known` (H17).
    fn kept(
        &self,
        previous: Option<&Selection>,
        project: &str,
        serial: u64,
        url: &str,
        known: Option<IndexEntry>,
    ) -> Result<Option<SelectedLeaf>, Error> {
        let Some(previous) = previous else {
            return Ok(None);
        };
        let same = previous
            .projects
            .iter()
            .any(|known| known.name == project && known.serial == serial && serial != 0);
        if !same {
            return Ok(None);
        }
        let leaf = match previous.leaves.iter().find(|leaf| leaf.url == url) {
            Some(leaf) => leaf.clone(),
            None => match known {
                Some(entry) => self.leaf(&entry)?,
                None => return Ok(None),
            },
        };
        Ok(self.online.store.contains(&leaf.sha256)?.then_some(leaf))
    }

    /// The JSON API page of each version wanted, kept as its project's page
    /// is.
    async fn releases(&mut self, state: &mut State, wanted: &[Wanted]) -> Result<(), Error> {
        let State {
            index,
            previous,
            read,
            pages,
            ..
        } = state;
        let previous = previous.as_ref();
        let mut jobs = Vec::new();
        let mut asked = BTreeSet::new();
        for wanted in wanted {
            let page = &pages.pages[&wanted.project];
            let url = release_of(page, wanted);
            if !asked.insert(url.clone()) {
                continue;
            }
            let serial = page.last_serial.unwrap_or(0);
            let kept = if pages.kept.contains(&wanted.project) {
                self.kept(previous, &wanted.project, serial, &url, index.get(&url)?)?
            } else {
                None
            };
            match kept {
                Some(leaf) => {
                    read.insert(leaf.path.clone(), leaf);
                }
                None => jobs.push(UrlJob::plain(&url, index.get(&url)?)),
            }
        }
        for entry in self.fetch_all(index, jobs, MAX_RELEASE).await? {
            let text = self.read_text(&entry.url, entry.sha256, entry.size, MAX_RELEASE)?;
            parse_release_json(&text)
                .map_err(|error| self.fail(format!("{}: {error}", entry.url)))?;
            let leaf = self.leaf(&entry)?;
            read.insert(leaf.path.clone(), leaf);
        }
        Ok(())
    }

    /// The files of a wanted version: those its input names that fit a
    /// target, found on its page, its sdists, and each wheel's metadata.
    fn files_of(&mut self, page: &SimplePage, wanted: &Wanted) -> Result<Vec<DataFile>, Error> {
        let project = &wanted.project;
        let of_version = |file: &&SimpleFile| {
            file_version(&file.filename, project).as_ref() == Some(&wanted.version)
        };
        let mut chosen: BTreeMap<&str, &SimpleFile> = BTreeMap::new();
        match &wanted.files {
            WantedFiles::Locked(files) => {
                for locked in files {
                    let file = page
                        .files
                        .iter()
                        .find(|file| file.url == locked.url)
                        .ok_or_else(|| {
                            self.fail(format!("{}: not on the page of {project}", locked.url))
                        })?;
                    if file.sha256.as_deref() != Some(locked.sha256.as_str())
                        || locked
                            .size
                            .is_some_and(|size| file.size.is_some_and(|other| other != size))
                    {
                        return Err(self.fail(format!(
                            "{}: the lockfile's hash or size is not the page's",
                            locked.url
                        )));
                    }
                    chosen.insert(&file.url, file);
                }
            }
            WantedFiles::Fitting { yanked } => {
                for file in fitting_files(
                    page,
                    project,
                    &wanted.version,
                    &self.repository.targets,
                    *yanked,
                )
                .map_err(|error| self.fail(error))?
                {
                    chosen.insert(&file.url, file);
                }
            }
            WantedFiles::Hashes(hashes) => {
                for file in page.files.iter().filter(of_version) {
                    if file
                        .sha256
                        .as_ref()
                        .is_some_and(|hash| hashes.contains(hash))
                        && fits(&file.filename, &self.repository.targets)
                            .map_err(|error| self.fail(error))?
                    {
                        chosen.insert(&file.url, file);
                    }
                }
            }
        }
        let yanked_too = !matches!(wanted.files, WantedFiles::Fitting { yanked: false });
        for file in page.files.iter().filter(of_version) {
            if is_sdist(&file.filename) && (yanked_too || file.yanked == Yanked::No) {
                chosen.insert(&file.url, file);
            }
        }
        if chosen.is_empty() {
            self.notes.push(format!(
                "{}: no file of {project} {} fits a target",
                self.repository.id, wanted.version
            ));
        }
        let mut data = Vec::new();
        for file in chosen.into_values() {
            data.extend(self.data_files(file)?);
        }
        Ok(data)
    }

    /// A file of a page and its metadata file, as data.
    fn data_files(&self, file: &SimpleFile) -> Result<Vec<DataFile>, Error> {
        let hash = |text: &str| Hash::from_hex(text).map_err(|error| self.fail(error));
        let sha256 = file
            .sha256
            .as_deref()
            .ok_or_else(|| self.fail(format!("{}: the page gives no SHA-256", file.url)))?;
        let path = leaf_path(&file.url).map_err(|error| self.fail(error))?;
        let mut data = vec![DataFile {
            url: file.url.clone(),
            path: path.clone(),
            expected: Some(hash(sha256)?),
            size: file.size,
        }];
        if is_wheel(&file.filename)
            && let MetadataFile::Present(metadata) = &file.metadata
        {
            data.push(DataFile {
                url: format!("{}.metadata", file.url),
                path: format!("{path}.metadata"),
                expected: metadata.as_deref().map(hash).transpose()?,
                size: None,
            });
        }
        Ok(data)
    }

    /// The data phase: every file the store lacks, then the selection.
    async fn data(&mut self, pending: Pending) -> Result<Selection, Error> {
        let Pending {
            mut index,
            projects,
            mut leaves,
            root,
            list,
            data,
            plans,
        } = pending;
        let mut files = Vec::new();
        let mut metadata = Vec::new();
        for file in &data {
            if let Some(hash) = file.expected
                && let Some(size) = self.online.store.size(&hash)?
            {
                if file.size.is_some_and(|expected| expected != size) {
                    return Err(
                        self.fail(format!("{}: the store's size is not the page's", file.url))
                    );
                }
                self.known += 1;
                leaves.insert(
                    file.path.clone(),
                    SelectedLeaf {
                        url: file.url.clone(),
                        path: file.path.clone(),
                        sha256: hash,
                        size,
                    },
                );
                continue;
            }
            let job = UrlJob {
                url: file.url.clone(),
                previous: index.get(&file.url)?,
                expected: file.expected,
                expected_size: file.size,
                signed: None,
            };
            if file.size.is_some() {
                files.push(job);
            } else {
                metadata.push(job);
            }
        }
        let mut entries = self.fetch_all(&mut index, files, u64::MAX).await?;
        entries.extend(self.fetch_all(&mut index, metadata, MAX_METADATA).await?);
        for entry in entries {
            let leaf = self.leaf(&entry)?;
            leaves.insert(leaf.path.clone(), leaf);
        }
        let selection = Selection::new(&self.repository.id, projects, leaves, (root, list), plans);
        self.online.save_fetch_index(&mut index)?;
        write_selection(self.online, &selection)?;
        Ok(selection)
    }

    /// Fetch one URL into `index`.
    async fn fetch_one(
        &mut self,
        index: &mut FetchIndex,
        job: UrlJob,
        max_size: u64,
    ) -> Result<IndexEntry, Error> {
        let mut entries = self.fetch_all(index, vec![job], max_size).await?;
        entries.pop().ok_or_else(|| self.fail("nothing fetched"))
    }

    /// Fetch `jobs` into `index`, each within `max_size`: their entries, in
    /// order; a failure of any fails the phase, after all were asked.
    async fn fetch_all(
        &mut self,
        index: &mut FetchIndex,
        jobs: Vec<UrlJob>,
        max_size: u64,
    ) -> Result<Vec<IndexEntry>, Error> {
        let results = if max_size == u64::MAX {
            self.fetch.urls(&jobs).await
        } else {
            self.fetch.urls_within(&jobs, max_size).await
        };
        let mut entries = Vec::with_capacity(jobs.len());
        let mut failed = Vec::new();
        for (job, result) in jobs.into_iter().zip(results) {
            match result {
                Ok(Some(entry)) => {
                    self.fetched += 1;
                    index.insert(entry.clone());
                    entries.push(entry);
                }
                Ok(None) => {
                    let entry = job
                        .previous
                        .ok_or_else(|| Error::state(&job.url, "304 without a validator"))?;
                    self.unchanged += 1;
                    entries.push(entry);
                }
                Err(error) if error.is_view() => failed.push(error.to_string()),
                Err(error) => return Err(error),
            }
        }
        if let Some(first) = failed.first() {
            return Err(self.fail(format!("{} failed: {first}", failed.len())));
        }
        Ok(entries)
    }

    /// The leaf of a fetched entry.
    fn leaf(&self, entry: &IndexEntry) -> Result<SelectedLeaf, Error> {
        Ok(SelectedLeaf {
            url: entry.url.clone(),
            path: leaf_path(&entry.url).map_err(|error| self.fail(error))?,
            sha256: entry.sha256,
            size: entry.size,
        })
    }

    /// A stored body, its size and hash checked.
    fn read(&self, entry: &IndexEntry, max_size: u64) -> Result<Vec<u8>, Error> {
        read_blob(self.online, &entry.url, entry.sha256, entry.size, max_size)
    }

    /// A stored body as UTF-8.
    fn read_text(
        &self,
        url: &str,
        sha256: Hash,
        size: u64,
        max_size: u64,
    ) -> Result<String, Error> {
        let bytes = read_blob(self.online, url, sha256, size, max_size)?;
        String::from_utf8(bytes).map_err(|_| self.fail(format!("{url}: not UTF-8")))
    }
}

/// Merge one data file, refusing two hashes for one path.
/// The JSON API page of a wanted version, by the version as its page
/// writes it.
fn release_of(page: &SimplePage, wanted: &Wanted) -> String {
    let version = page
        .versions
        .iter()
        .find(|text| text.parse().ok().as_ref() == Some(&wanted.version))
        .cloned()
        .unwrap_or_else(|| wanted.version.to_string());
    release_url(BASE, &wanted.project, &version)
}

/// The versions of a closure, each with whether a requirement names it
/// exactly, so its yanked files count.
fn pinned_versions(closed: &Closed) -> Vec<(String, Version, bool)> {
    let mut pinned = Vec::new();
    for (project, versions) in closed.selected() {
        for version in versions {
            let exact = closed.exact.contains(&(project.clone(), version.clone()));
            pinned.push((project.clone(), version, exact));
        }
    }
    pinned
}

fn add_data(data: &mut BTreeMap<String, DataFile>, file: DataFile) -> Result<(), String> {
    if let Some(known) = data.get(&file.path) {
        if known.url != file.url || known.expected != file.expected {
            return Err(format!("{}: named with two hashes", file.url));
        }
        return Ok(());
    }
    data.insert(file.path.clone(), file);
    Ok(())
}

/// Read an input by its file name: `uv.lock`, `pylock.toml` or
/// `pylock.<name>.toml` (PEP 751), or a requirement file.
fn read_input(path: &Path, targets: &[Target]) -> Result<Inputs, String> {
    let size = fs::metadata(path).map_err(|error| error.to_string())?.len();
    if size > MAX_INPUT {
        return Err(format!("larger than {MAX_INPUT} bytes"));
    }
    let text = fs::read_to_string(path).map_err(|error| error.to_string())?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let read = if name == "uv.lock" {
        parse_uv_lock(&text, targets)
    } else if name == "pylock.toml"
        || name
            .strip_prefix("pylock.")
            .is_some_and(|rest| rest.strip_suffix(".toml").is_some())
    {
        parse_pylock(&text, targets)
    } else {
        parse_hashed_requirements(&text, targets)
    };
    read.map_err(|error| error.to_string())
}

/// A stored body, read within `max_size`, its size and hash checked.
pub(crate) fn read_blob(
    online: &Online,
    url: &str,
    sha256: Hash,
    size: u64,
    max_size: u64,
) -> Result<Vec<u8>, Error> {
    if size > max_size {
        return Err(Error::selection(
            url,
            format!("larger than {max_size} bytes"),
        ));
    }
    let blob = online
        .store
        .open_blob(&sha256)?
        .ok_or_else(|| Error::state(url, "not in the store"))?;
    let mut bytes = Vec::new();
    blob.take(size.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| Error::io(format!("reading {url}"), error))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) != size || Hash::of(&bytes) != sha256 {
        return Err(Error::state(url, "the stored body is not the one recorded"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// I13: naming one file of a version leaves out the version, all its
    /// files and its entry in `versions`; the other versions stay as read.
    #[test]
    fn a_named_file_leaves_out_its_version() {
        let named = Hash::of(b"wheel");
        let page = parse_simple_json(&format!(
            r#"{{"meta":{{"api-version":"1.1"}},"name":"idna","versions":["3.9","3.10"],"files":[
              {{"filename":"idna-3.9-py3-none-any.whl","url":"https://f/a","hashes":{{"sha256":"{}"}},"size":1}},
              {{"filename":"idna-3.10-py3-none-any.whl","url":"https://f/b","hashes":{{"sha256":"{}"}},"size":1}},
              {{"filename":"idna-3.10.tar.gz","url":"https://f/c","hashes":{{"sha256":"{}"}},"size":1}}]}}"#,
            Hash::of(b"old").to_hex(),
            named.to_hex(),
            Hash::of(b"sdist").to_hex(),
        ))
        .unwrap();
        let (kept, gone) = without_named(page.clone(), "idna", &BTreeSet::from([named]));
        assert_eq!(
            gone.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["3.10"]
        );
        assert_eq!(kept.versions, ["3.9"]);
        assert_eq!(
            kept.files
                .iter()
                .map(|f| f.filename.as_str())
                .collect::<Vec<_>>(),
            ["idna-3.9-py3-none-any.whl"]
        );
        let (same, gone) = without_named(page.clone(), "idna", &BTreeSet::new());
        assert!(gone.is_empty());
        assert_eq!(same, page);
    }

    #[test]
    fn a_page_is_asked_in_json_and_kept_at_its_path() {
        assert_eq!(
            page_url("six"),
            "https://pypi.org/simple/six/?format=application/vnd.pypi.simple.v1+json"
        );
        assert_eq!(leaf_path(&page_url("six")).unwrap(), "pypi.org/simple/six/");
        assert_eq!(leaf_path(&root_url()).unwrap(), "pypi.org/simple/");
        assert_eq!(
            leaf_path("https://files.pythonhosted.org/packages/aa/six.whl").unwrap(),
            "files.pythonhosted.org/packages/aa/six.whl"
        );
        for url in [
            "https://example.org/six.whl",
            "https://pypi.org/simple/six/?format=text/html",
            "https://pypi.org/.agm-names",
            "http://pypi.org/simple/six/",
        ] {
            assert!(leaf_path(url).is_err(), "{url}");
        }
    }

    #[test]
    fn a_selection_is_checked_whole() {
        let leaf = |url: &str, body: &[u8]| SelectedLeaf {
            url: url.to_string(),
            path: leaf_path(url).unwrap(),
            sha256: Hash::of(body),
            size: body.len() as u64,
        };
        let leaves: BTreeMap<String, SelectedLeaf> = [
            leaf(&page_url("six"), b"page"),
            leaf(
                "https://files.pythonhosted.org/packages/aa/six-1.0.tar.gz",
                b"sdist",
            ),
        ]
        .into_iter()
        .map(|leaf| (leaf.path.clone(), leaf))
        .collect();
        let root = OnlineInput {
            url: root_url(),
            sha256: Hash::of(b"root"),
            size: 4,
        };
        let projects = BTreeMap::from([("six".to_string(), 7)]);
        let sdist = "files.pythonhosted.org/packages/aa/six-1.0.tar.gz".to_string();
        let plans = Plans {
            versions: vec![PlannedVersion {
                name: "six".to_string(),
                version: "1.0".to_string(),
                bytes: 5,
                age: Some(1),
                why: Some("sticky".to_string()),
                new_age: None,
                new_why: None,
                locked: false,
            }],
            now_only: vec![sdist.clone()],
            ..Plans::default()
        };
        let selection = Selection::new("py", projects, leaves, (root, None), plans);
        selection.validate("py").unwrap();
        // A plan's own path is a leaf, in one plan only; a version is in a
        // plan with its age and why.
        let mut bad = selection.clone();
        bad.new_only = vec![sdist.clone()];
        assert!(bad.validate("py").unwrap_err().contains("both plans"));
        let mut bad = selection.clone();
        bad.now_only = vec!["pypi.org/simple/other/".to_string()];
        assert!(bad.validate("py").unwrap_err().contains("not a leaf"));
        let mut bad = selection.clone();
        bad.versions[0].why = None;
        assert!(bad.validate("py").unwrap_err().contains("age and why"));
        // Another format is refused (decision 64).
        let mut other = selection.clone();
        other.agm = "pypi-selection/2".to_string();
        assert!(
            other
                .validate("py")
                .unwrap_err()
                .contains("expected pypi-selection/1")
        );
        assert!(selection.upstream_point.starts_with("pypi "));
        let text = cjson::to_string(&selection).unwrap();
        let back: Selection = cjson::from_reader(text.as_bytes()).unwrap();
        assert_eq!(back, selection);
        assert!(selection.validate("other").is_err());
        let mut bad = selection.clone();
        bad.leaves[0].sha256 = Hash::of(b"other");
        assert_eq!(
            bad.validate("py").unwrap_err(),
            "upstream_point does not match the selection"
        );
        let mut bad = selection.clone();
        bad.projects[0].name = "Six".to_string();
        assert!(bad.validate("py").is_err());
        let mut bad = selection;
        bad.leaves.reverse();
        assert!(bad.validate("py").is_err());
    }
}
