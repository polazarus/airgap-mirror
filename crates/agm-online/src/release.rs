//! `agm plan` and `agm export`: snapshots of the synced views, and the
//! channel releases that carry them (DESIGN §11.3, "The phase 1a commands").

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use agm_core::build::{SnapshotSpec, build_snapshot};
use agm_core::history::{History, RecordRef, Snapshot};
use agm_core::root::{Kind, Root};
use agm_core::store::Hash;
use agm_core::volume::{Base, Transition, Volume, bundle_id};
use agm_export::media::Media;
use agm_export::{
    BuiltVolume, WriteOptions, carried_files, declared_structural, plan_volumes, read_back,
    write_volume,
};

use crate::Error;
use crate::dir::{Online, Release, ReleaseSnapshot};
use crate::kind::Upstreams;

/// Build the snapshot of each repository's fetch index and record it when
/// its tree changed (DESIGN §11.3). Returns one line per repository.
///
/// # Errors
/// Returns an error when a fetch index, a history or the
/// store cannot be read or written, or a snapshot cannot be built.
pub fn plan(online: &Online, reference_time: &str) -> Result<Vec<String>, Error> {
    plan_upstreams(online, reference_time, &Upstreams::of(&online.config))
}

/// [`plan`] for the views of `upstreams`, in id order, each through its
/// kind's [`crate::kind::UpstreamSync::plan`]: nothing here names a kind
/// (R59).
///
/// # Errors
/// As [`plan`].
pub(crate) fn plan_upstreams(
    online: &Online,
    reference_time: &str,
    upstreams: &Upstreams<'_>,
) -> Result<Vec<String>, Error> {
    let mut lines = Vec::new();
    let mut views: Vec<_> = upstreams.views.iter().collect();
    views.sort_by(|left, right| left.id.cmp(&right.id));
    let mut shared = Vec::new();
    for view in views {
        let id = view.id.as_str();
        let built = upstreams.upstreams[view.upstream].plan(online, id)?;
        let planned = match built {
            Built::Skip(line) => {
                lines.push(line);
                continue;
            }
            Built::Go(planned) => planned,
        };
        if matches!(planned.kind, Kind::Uv | Kind::GithubRelease) {
            let files = planned
                .files
                .iter()
                .map(|file| (file.path.clone(), file.hash))
                .collect();
            shared.push((planned.kind.lookup_rank(), id.to_string(), files));
        }
        lines.push(record(online, reference_time, id, planned)?);
    }
    lines.extend(differing(shared));
    Ok(lines)
}

/// A warning for each path two repositories of these kinds both serve
/// with different content (decision 65): a `uv` and a `github-release`
/// repository may take the same releases, and sites answer each path from
/// the first in lookup order, by kind and then id. Given each
/// repository's rank, id and files.
fn differing(mut repositories: Vec<(u8, String, BTreeMap<String, Hash>)>) -> Vec<String> {
    repositories.sort_by(|left, right| (left.0, &left.1).cmp(&(right.0, &right.1)));
    let mut lines = Vec::new();
    for (at, (_, first, files)) in repositories.iter().enumerate() {
        for (_, other, theirs) in &repositories[at + 1..] {
            for (path, hash) in files {
                if theirs.get(path).is_some_and(|their| their != hash) {
                    lines.push(format!(
                        "warning: {path}: {first} and {other} hold different files; sites serve {first}'s"
                    ));
                }
            }
        }
    }
    lines
}

/// `agm plan --dry-run` and `--explain`: the planner's report of each
/// view, or why `package` is in or out of each, for the next plan, saying
/// whether it is unchanged or a new snapshot; nothing is recorded (DESIGN
/// §6). A view whose kind has no planner says so.
///
/// # Errors
/// As [`plan`].
pub fn dry_run(online: &Online, package: Option<&str>) -> Result<Vec<String>, Error> {
    let upstreams = Upstreams::of(&online.config);
    let mut views: Vec<_> = upstreams.views.iter().collect();
    views.sort_by(|left, right| left.id.cmp(&right.id));
    let mut lines = Vec::new();
    for view in views {
        let id = view.id.as_str();
        match upstreams.upstreams[view.upstream].explain(online, id, package)? {
            Some(text) => {
                lines.push(format!("{id}:"));
                lines.extend(text.lines().map(|line| format!("  {line}")));
            }
            None => lines.push(format!("{id}: its kind has no planner report")),
        }
    }
    Ok(lines)
}

/// What a repository's planner produced.
pub enum Built {
    /// Nothing to plan, with the line that says why.
    Skip(String),
    /// The files of the next snapshot, and what identified the upstream.
    Go(Planned),
}

/// One repository's files, ready to be a snapshot.
pub struct Planned {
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
    /// The plan to record instead when these files are not the live
    /// snapshot's (decision 40): these are the plan that makes no new
    /// snapshot, `instead` the one that does, with its versions aged. A
    /// kind without ages leaves it out.
    pub instead: Option<Box<Planned>>,
    /// What to do once this plan is recorded as a new snapshot, given its
    /// sequence number and root: a cargo view writes its ages.
    pub recorded: Option<Recorded>,
}

/// The step that follows the recording of a new snapshot.
pub type Recorded = Box<dyn FnOnce(u64, Hash) -> Result<(), Error>>;

/// Record the planned snapshot of `id`, or say that nothing changed.
///
/// # Errors
/// Returns [`Error::Plan`] when the history cannot take the snapshot, or
/// [`Error::Store`] when the store cannot be written.
pub fn record(
    online: &Online,
    reference_time: &str,
    id: &str,
    planned: Planned,
) -> Result<String, Error> {
    let mut history = online
        .store
        .snapshots(id)?
        .unwrap_or_else(|| History::new(id));
    let latest = history.latest().cloned();
    let seq = latest.as_ref().map_or(1, |snapshot| snapshot.seq + 1);
    let mut planned = planned;
    let mut root = build(
        online,
        reference_time,
        id,
        seq,
        latest.as_ref(),
        &mut planned,
    )?;
    let mut unchanged = same_tree(online, latest.as_ref(), root)?;
    // Decision 40: only a new snapshot ages, so the plan that ages is
    // recorded only when the one that does not would make a new snapshot.
    if !unchanged && let Some(instead) = planned.instead.take() {
        planned = *instead;
        root = build(
            online,
            reference_time,
            id,
            seq,
            latest.as_ref(),
            &mut planned,
        )?;
        unchanged = same_tree(online, latest.as_ref(), root)?;
    }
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
        .map_err(|error| Error::plan(id, error))?;
    let mut txn = online.store.begin_write()?;
    txn.put_snapshots(&history)?;
    txn.commit()?;
    if let Some(recorded) = planned.recorded.take() {
        recorded(seq, root)?;
    }
    Ok(format!("{id}: #{seq} {root}{}", planned.note))
}

/// Whether `planned` would leave the live snapshot of `id` as it is: then
/// `agm plan` records nothing (decision 40). Its nodes are built in the
/// store, as `agm plan` builds them; nothing is recorded.
///
/// # Errors
/// As [`record`].
pub(crate) fn is_live(
    online: &Online,
    reference_time: &str,
    id: &str,
    mut planned: Planned,
) -> Result<bool, Error> {
    let latest = online
        .store
        .snapshots(id)?
        .and_then(|history| history.latest().cloned());
    let seq = latest.as_ref().map_or(1, |snapshot| snapshot.seq + 1);
    let root = build(
        online,
        reference_time,
        id,
        seq,
        latest.as_ref(),
        &mut planned,
    )?;
    same_tree(online, latest.as_ref(), root)
}

/// The root of `planned` as snapshot `seq` of `id`, built in the store.
fn build(
    online: &Online,
    reference_time: &str,
    id: &str,
    seq: u64,
    latest: Option<&Snapshot>,
    planned: &mut Planned,
) -> Result<Hash, Error> {
    build_snapshot(
        &online.store,
        &SnapshotSpec {
            repository: id.to_string(),
            kind: planned.kind,
            seq,
            created: reference_time.to_string(),
            upstream_point: planned.upstream_point.clone(),
            parent: latest.map(|snapshot| snapshot.root),
            files: std::mem::take(&mut planned.files),
            view: planned.view.clone(),
        },
    )
    .map_err(|error| Error::plan(id, error))
}

/// Whether `root` has the tree and view of the live snapshot `latest`.
/// A new upstream is a new snapshot, even over the same tree: the site
/// checks it (B20).
fn same_tree(online: &Online, latest: Option<&Snapshot>, root: Hash) -> Result<bool, Error> {
    match latest {
        Some(snapshot) => {
            let (before, now) = (root_of(online, snapshot.root)?, root_of(online, root)?);
            Ok(before.tree == now.tree && before.view == now.view)
        }
        None => Ok(false),
    }
}

/// The root document `root`.
pub(crate) fn root_of(online: &Online, root: Hash) -> Result<Root, Error> {
    let bytes = online
        .store
        .get(&root)?
        .ok_or_else(|| Error::state(format!("the root {root}"), "not in the store"))?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| Error::state(format!("the root {root}"), "not text"))?;
    Root::from_cjson(text).map_err(|error| Error::state(format!("the root {root}"), error))
}

/// What `agm export` writes.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(
    clippy::large_enum_variant,
    reason = "one value per export: boxing the catch-up input saves nothing"
)]
pub enum ExportKind {
    /// The next release of this channel (protocol §5.6).
    Channel(String),
    /// A seed: every repository from nothing.
    Seed,
    /// Catch-ups: for each state line, its repository from the snapshot
    /// the line names to the latest, with the files its repair lines ask
    /// to retry (protocol §4.5, §5.1). They enter the history only with
    /// `keep_catchups`, and no channel's release list (protocol §4.0).
    CatchUp(crate::catch_up::Input),
}

/// Write the volumes of a channel release, a seed or catch-ups to `to`
/// (DESIGN §11.3), read them back, and record what they carried.
///
/// With a nonzero `volume_size`, no volume holds more than that many
/// bytes: transitions are spread over volumes, and one too big for a
/// volume is split into carry transitions (protocol §5.3). Otherwise
/// there is one volume.
///
/// # Errors
/// Returns an error when the channel is unknown, nothing
/// changed, a state line is refused, or a volume cannot be planned,
/// written or read back.
pub fn export(
    online: &Online,
    kind: &ExportKind,
    to: &Path,
    reference_time: &str,
    volume_size: u64,
) -> Result<Vec<BuiltVolume>, Error> {
    export_to(online, kind, to, reference_time, volume_size, None)
}

/// [`export`] for a transfer medium (protocol §5.8): the volumes are
/// checked against its rules before they are written, and no bigger than
/// it holds. On exFAT and NTFS that is the free space at `to`, so the
/// export must fit in one volume there.
///
/// # Errors
/// As [`export`], and when a volume would not fit its medium.
pub fn export_to(
    online: &Online,
    kind: &ExportKind,
    to: &Path,
    reference_time: &str,
    volume_size: u64,
    media: Option<Media>,
) -> Result<Vec<BuiltVolume>, Error> {
    let volume_size = media_volume_size(to, volume_size, media)?;
    let current = latest_snapshots(online)?;
    // The leaves the kept roots' sources declare structural (protocol §3.3).
    let mut declared = BTreeSet::new();
    let (transitions, releases) = transitions_of(online, kind, &current, &mut declared)?;
    if transitions.is_empty() {
        return Err(Error::Export(match kind {
            ExportKind::Seed => "no repository has a snapshot yet; run `agm plan`".to_string(),
            ExportKind::Channel(name) => {
                format!("nothing changed since the last release of {name}; no volume written")
            }
            ExportKind::CatchUp(_) => {
                "every line is at its repository's latest snapshot; no volume written".to_string()
            }
        }));
    }
    let bundle = bundle_id(reference_time, &transitions)
        .map_err(|error| Error::Export(error.to_string()))?;
    // The plan and the volumes read in one transaction (check C5).
    let blobs = online.store.reader()?;
    let mut plans = plan_volumes(
        &blobs,
        &bundle,
        reference_time,
        transitions,
        &declared,
        volume_size,
    )
    .map_err(|error| Error::Export(format!("planning the volumes: {error}")))?;
    // Every volume carries every signed trust statement (protocol §9.3).
    let trust = crate::statements::carried(&online.dir)?;
    for plan in &mut plans {
        plan.trust.clone_from(&trust);
    }
    let built = write_volumes(online, plans, to, volume_size, media)?;
    let manifests: Vec<&Volume> = built.iter().map(|volume| &volume.manifest).collect();
    record_export(
        online,
        kind,
        &manifests,
        releases,
        (reference_time, bundle),
        current,
    )?;
    Ok(built)
}

/// Record what an export of `kind` carried in `manifests`: its
/// transitions in their histories, and for a channel the release in
/// `releases`, made at `reference_time` as `bundle` with the snapshots
/// `current`. A co-signer records the signer's volumes the same way (J5).
pub(crate) fn record_export(
    online: &Online,
    kind: &ExportKind,
    manifests: &[&Volume],
    releases: Option<crate::dir::ReleaseList>,
    (reference_time, bundle): (&str, String),
    current: BTreeMap<String, ReleaseSnapshot>,
) -> Result<(), Error> {
    // The history records each transition whole: carries are only how it
    // travels (protocol §5.3). The records are written from the volumes
    // that were just built, so the file list is never held twice.
    // A catch-up's base shows that some site was at that snapshot, so it
    // is kept only when the configuration asks (protocol §4.0).
    if !matches!(kind, ExportKind::CatchUp(_)) || online.config.history.keep_catchups == Some(true)
    {
        record_transitions(online, manifests)?;
    }
    if let Some(mut list) = releases {
        list.releases.push(Release {
            n: list.releases.len() as u64 + 1,
            created: reference_time.to_string(),
            bundle,
            snapshots: current,
        });
        online.save_releases(&list)?;
    }
    Ok(())
}

/// The transitions an export of `kind` writes, from the latest snapshots
/// `current`, and the channel's release list when it is a release; the
/// leaves their sources declare structural go into `declared`.
pub(crate) fn transitions_of(
    online: &Online,
    kind: &ExportKind,
    current: &BTreeMap<String, ReleaseSnapshot>,
    declared: &mut BTreeSet<Hash>,
) -> Result<(Vec<Transition>, Option<crate::dir::ReleaseList>), Error> {
    let mut releases = None;
    let mut transitions = Vec::new();
    match kind {
        ExportKind::Seed => {
            for (id, snapshot) in current {
                transitions.push(transition(online, id, vec![None], *snapshot, declared)?);
            }
        }
        ExportKind::Channel(name) => {
            let channel = online.config.channels.get(name).ok_or_else(|| {
                Error::Config(format!("no channel {name:?} in the configuration"))
            })?;
            let list = online.releases(name)?;
            let window = usize::try_from(channel.overlap).unwrap_or(usize::MAX);
            let previous: Vec<&Release> = list.releases.iter().rev().take(window).collect();
            for (id, snapshot) in current {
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
                transitions.push(transition(online, id, bases, *snapshot, declared)?);
            }
            releases = Some(list);
        }
        ExportKind::CatchUp(input) => {
            let resolved = crate::catch_up::resolve_all(online, input, current)?;
            // Alternatives need a sync without the named files first: only
            // a run that took them (`Online::take_asked`) exports them.
            let untaken: Vec<&String> = resolved
                .alternatives
                .iter()
                .filter(|(id, hashes)| {
                    online
                        .asked
                        .unavailable
                        .get(*id)
                        .is_none_or(|taken| !hashes.is_subset(taken))
                })
                .map(|(id, _)| id)
                .collect();
            if !untaken.is_empty() {
                return Err(Error::Export(format!(
                    "alternatives for {}: they need a sync without the named files, which \
                     `agm answer` runs (decision 66); `agm export --catch-up` takes retries \
                     only",
                    untaken
                        .iter()
                        .map(|id| id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
            for catch_up in resolved.catch_ups {
                transitions.push(catch_up_transition(online, catch_up, declared)?);
            }
        }
    }
    Ok((transitions, releases))
}

/// The transition of one catch-up: from the site's snapshot to the
/// latest, with the retried files added; or, for a site already at the
/// latest, a carry at it with only the retried files, which only a site at
/// that snapshot takes (protocol §5.3, I5). A retried file travels even
/// when only an older kept root of the site reaches it.
fn catch_up_transition(
    online: &Online,
    catch_up: crate::catch_up::CatchUp,
    declared: &mut BTreeSet<Hash>,
) -> Result<Transition, Error> {
    let crate::catch_up::CatchUp {
        repository,
        base,
        latest,
        retry,
        have,
    } = catch_up;
    if let Some(have) = have {
        return recovery_transition(online, &repository, &have, latest, declared);
    }
    let mut transition = if base.seq < latest.seq {
        transition(online, &repository, vec![Some(base)], latest, declared)?
    } else {
        Transition {
            repository,
            bases: vec![Some(base)],
            result: base,
            keep: vec![base.root],
            needs: Vec::new(),
            files: Vec::new(),
        }
    };
    let carried: BTreeSet<String> = transition
        .files
        .iter()
        .map(|file| file.path.clone())
        .collect();
    transition.files.extend(
        retry
            .into_iter()
            .filter(|file| !carried.contains(&file.path)),
    );
    transition
        .files
        .sort_by(|left, right| left.path.cmp(&right.path));
    Ok(transition)
}

/// The transition of a recovery (protocol §4.5, I14): from nothing to
/// the latest snapshot, a `null` base any state matches, carrying the
/// payload `have` lacks; its `keep`, the latest root alone, lets the
/// site's GC remove what is extra. A git repository's bundles are whole.
fn recovery_transition(
    online: &Online,
    id: &str,
    have: &BTreeSet<Hash>,
    latest: ReleaseSnapshot,
    declared: &mut BTreeSet<Hash>,
) -> Result<Transition, Error> {
    let keep = vec![latest.root];
    let own = declared_structural(&online.store, latest.root)
        .map_err(|error| Error::Export(format!("{id}: {error}")))?;
    let mut files = agm_export::carried_files_beside(&online.store, &keep, have, &own)
        .map_err(|error| Error::Export(format!("{id}: {error}")))?;
    let bases = vec![None];
    if root_of(online, latest.root)?.kind == Kind::Git {
        files.extend(crate::git_bundle::bundles(online, &keep, &bases)?);
        files.sort_by(|left, right| left.path.cmp(&right.path));
    }
    declared.extend(own);
    Ok(Transition {
        repository: id.to_string(),
        bases,
        result: Base {
            seq: latest.seq,
            root: latest.root,
        },
        keep,
        needs: Vec::new(),
        files,
    })
}

/// The latest snapshot of each configured repository that has one.
pub(crate) fn latest_snapshots(
    online: &Online,
) -> Result<BTreeMap<String, ReleaseSnapshot>, Error> {
    let mut current = BTreeMap::new();
    for id in online.config.repositories.keys() {
        let history = online.store.snapshots(id)?;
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
fn media_volume_size(to: &Path, volume_size: u64, media: Option<Media>) -> Result<u64, Error> {
    Ok(match media {
        None => volume_size,
        Some(media) => {
            let free = if media.sized_by_free_space() {
                fs::create_dir_all(to)
                    .map_err(|error| Error::io(format!("creating {}", to.display()), error))?;
                free_space(to)?
            } else {
                0
            };
            let fits = media.volume_bytes(free);
            if fits == 0 {
                return Err(Error::Export(format!(
                    "{} has no room for a volume",
                    to.display()
                )));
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
pub(crate) fn free_space(path: &Path) -> Result<u64, Error> {
    let stat = nix::sys::statvfs::statvfs(path).map_err(|error| {
        Error::io(
            format!("reading the free space of {}", path.display()),
            std::io::Error::from(error),
        )
    })?;
    #[allow(
        clippy::useless_conversion,
        reason = "the field types are u32 on some Unix systems"
    )]
    let free = u64::from(stat.blocks_available()).saturating_mul(u64::from(stat.fragment_size()));
    Ok(free)
}

#[cfg(not(unix))]
pub(crate) fn free_space(path: &Path) -> Result<u64, Error> {
    Err(Error::Export(format!(
        "cannot read the free space of {} here; give --volume-size",
        path.display()
    )))
}

/// Write each planned volume below `to`, at most `volume_size` bytes
/// each (0: no limit), and read each back (protocol §5.8).
fn write_volumes(
    online: &Online,
    plans: Vec<agm_export::VolumePlan>,
    to: &Path,
    volume_size: u64,
    media: Option<Media>,
) -> Result<Vec<BuiltVolume>, Error> {
    if let Some(media) = media
        && media.sized_by_free_space()
        && plans.len() > 1
    {
        return Err(Error::Export(format!(
            "the export needs {} volumes of the free space at {}; export to a directory with \
             --volume-size and copy each volume to its own medium",
            plans.len(),
            to.display()
        )));
    }
    fs::create_dir_all(to)
        .map_err(|error| Error::io(format!("creating {}", to.display()), error))?;
    let mut options = WriteOptions {
        max_volume_bytes: volume_size,
        ..WriteOptions::default()
    };
    if let Some(media) = media {
        media.apply(&mut options);
    }
    // Every blob is read in one transaction (check C5).
    let blobs = online.store.reader()?;
    let mut built = Vec::with_capacity(plans.len());
    for plan in plans {
        let number = plan.volume;
        let volume = write_volume(plan, &blobs, to, &options)
            .map_err(|error| Error::Export(format!("writing volume {number}: {error}")))?;
        let read = read_back(&volume)
            .map_err(|error| Error::Export(format!("reading volume {number} back: {error}")))?;
        if !read.missing.is_empty() || !read.bad.is_empty() {
            return Err(Error::Export(format!(
                "volume {number} reads back with {} files missing and {} bad",
                read.missing.len(),
                read.bad.len()
            )));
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
) -> Result<Transition, Error> {
    let mut keep = vec![snapshot.root];
    if let Some(Some(newest)) = bases.last() {
        keep.push(newest.root);
    }
    // This transition's own declared leaves decide its payload; the union
    // over the export is what the volumes carry as structural.
    let mut own = BTreeSet::new();
    for root in &keep {
        own.extend(
            declared_structural(&online.store, *root)
                .map_err(|error| Error::Export(format!("{id}: {error}")))?,
        );
    }
    let mut files = carried_files(&online.store, &keep, &bases, &own)
        .map_err(|error| Error::Export(format!("{id}: {error}")))?;
    if root_of(online, snapshot.root)?.kind == Kind::Git {
        files.extend(crate::git_bundle::bundles(online, &keep, &bases)?);
        files.sort_by(|left, right| left.path.cmp(&right.path));
    }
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

/// The transitions of `manifests` whole (protocol §5.3): the pieces of a
/// split transition joined, the carries' files first in volume order,
/// then the main piece's; in repository and result order.
///
/// # Errors
/// Returns an error when a split transition has no main piece.
pub(crate) fn whole_transitions(manifests: &[&Volume]) -> Result<Vec<Transition>, Error> {
    // The transitions of one repository and one result snapshot travel
    // together: an export writes one transition per repository, and one too
    // big for a volume is split into carries, which are only how its files
    // travel (protocol §5.3). The pieces of each are collected in the order
    // they were written, carries first.
    let mut groups: BTreeMap<(String, u64), Vec<&Transition>> = BTreeMap::new();
    for manifest in manifests {
        for transition in &manifest.transitions {
            groups
                .entry((transition.repository.clone(), transition.result.seq))
                .or_default()
                .push(transition);
        }
    }
    let mut whole = Vec::new();
    for ((repository, _), pieces) in groups {
        if let [transition] = pieces.as_slice() {
            whole.push((*transition).clone());
            continue;
        }
        let main = pieces
            .iter()
            .find(|transition| !transition.needs.is_empty())
            .ok_or_else(|| {
                Error::Export(format!(
                    "{repository}: a split transition lost its main piece"
                ))
            })?;
        let mut files = Vec::new();
        for piece in pieces.iter().filter(|piece| piece.needs.is_empty()) {
            files.extend(piece.files.iter().cloned());
        }
        files.extend(main.files.iter().cloned());
        whole.push(Transition {
            repository: main.repository.clone(),
            bases: main.bases.clone(),
            result: main.result,
            keep: main.keep.clone(),
            needs: Vec::new(),
            files,
        });
    }
    Ok(whole)
}

/// Record the export's transitions in their histories (protocol §4.0).
fn record_transitions(online: &Online, manifests: &[&Volume]) -> Result<(), Error> {
    let mut txn = online.store.begin_write()?;
    for transition in whole_transitions(manifests)? {
        let repository = &transition.repository;
        let tid = transition
            .tid()
            .map_err(|error| Error::Export(error.to_string()))?;
        if online.store.has_transition(repository, &tid)? {
            continue;
        }
        txn.put_transition(
            repository,
            RecordRef {
                bases: &transition.bases,
                result: transition.result,
                keep: &transition.keep,
                tid: &tid,
                files: &transition.files,
            },
        )
        .map_err(|error| Error::Export(format!("{repository}: {error}")))?;
    }
    Ok(txn.commit()?)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use agm_core::store::Hash;

    /// Decision 65: a path two repositories hold with different content is
    /// a warning naming the one sites serve, `uv` before the others
    /// whatever the ids; the same content, or a path of one, is not.
    #[test]
    fn a_path_held_with_different_content_is_a_warning() {
        let path = |name: &str| format!("github.com/astral-sh/uv/releases/download/0.14.0/{name}");
        let files = |entries: &[(&str, &[u8])]| -> BTreeMap<String, Hash> {
            entries
                .iter()
                .map(|(name, bytes)| (path(name), Hash::of(bytes)))
                .collect()
        };
        let lines = super::differing(vec![
            (
                1,
                "a-tools".to_string(),
                files(&[("uv.tar.gz", b"uv"), ("sha256.sum", b"new"), ("x", b"x")]),
            ),
            (
                0,
                "uv".to_string(),
                files(&[("uv.tar.gz", b"uv"), ("sha256.sum", b"old")]),
            ),
        ]);
        assert_eq!(
            lines,
            [format!(
                "warning: {}: uv and a-tools hold different files; sites serve uv's",
                path("sha256.sum")
            )]
        );
    }
}
