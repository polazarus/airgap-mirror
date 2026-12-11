//! `agm sync`, `agm plan` and `agm export` for the `http` kind (DESIGN
//! §11.3, "The phase 1a commands").

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use agm_core::build::{SnapshotFile, SnapshotSpec, build_snapshot};
use agm_core::history::{History, Snapshot, TransitionRecord};
use agm_core::root::{Kind, Root};
use agm_core::store::Hash;
use agm_core::volume::{Base, Transition, bundle_id};
use agm_export::{BuiltVolume, VolumePlan, WriteOptions, carried_files, read_back, write_volume};
use agm_src_http::{FetchSpec, Fetcher, IndexEntry, fetch};

use crate::online::{Online, Release, ReleaseSnapshot, served_path};

/// What `agm sync` did.
#[derive(Debug, Default)]
pub(crate) struct SyncReport {
    /// URLs whose body was fetched and stored.
    pub fetched: u64,
    /// URLs the server said were unchanged.
    pub unchanged: u64,
    /// One message per URL that failed.
    pub failed: Vec<String>,
}

/// Fetch every URL of every `http` repository (DESIGN §11.3).
///
/// # Errors
/// Returns the message for stderr when a fetch index or the store cannot
/// be read or written. A failed URL is in the report instead.
pub(crate) fn sync(online: &Online, fetcher: &mut impl Fetcher) -> Result<SyncReport, String> {
    let mut report = SyncReport::default();
    for repository in online.config.repositories.values() {
        let mut index = online.fetch_index(&repository.id)?;
        for url in &repository.urls {
            match sync_url(online, fetcher, index.get(url), url) {
                Ok(Some(entry)) => {
                    index.insert(entry);
                    report.fetched += 1;
                }
                Ok(None) => report.unchanged += 1,
                Err(error) => report.failed.push(format!("{url}: {error}")),
            }
        }
        online.save_fetch_index(&repository.id, &index)?;
    }
    Ok(report)
}

/// Fetch one URL into the store: `None` when it is unchanged.
fn sync_url(
    online: &Online,
    fetcher: &mut impl Fetcher,
    previous: Option<&IndexEntry>,
    url: &str,
) -> Result<Option<IndexEntry>, String> {
    // The validators are only worth sending when the blob they stand for
    // is still in the store.
    let known = match previous {
        Some(entry) => online
            .store
            .contains(&entry.sha256)
            .map_err(|error| error.to_string())?
            .then_some(entry),
        None => None,
    };
    let spec = FetchSpec {
        url: url.to_string(),
        etag: known.and_then(|entry| entry.etag.clone()),
        last_modified: known.and_then(|entry| entry.last_modified.clone()),
        expected_sha256: None,
        range_from: 0,
    };
    let tmp = Temporary::new(&online.tmp());
    let mut file = fs::File::create(&tmp.0).map_err(|error| error.to_string())?;
    let response = fetch(fetcher, &spec, &mut file).map_err(|error| error.to_string())?;
    if response.not_modified {
        return if known.is_some() {
            Ok(None)
        } else {
            Err("304 without a validator".to_string())
        };
    }
    file.sync_all().map_err(|error| error.to_string())?;
    drop(file);
    let reader = fs::File::open(&tmp.0).map_err(|error| error.to_string())?;
    online
        .store
        .insert_reader(&response.sha256, Some(response.size), reader)
        .map_err(|error| error.to_string())?;
    Ok(Some(IndexEntry {
        url: url.to_string(),
        etag: response.headers.etag,
        last_modified: response.headers.last_modified,
        sha256: response.sha256,
        size: response.size,
    }))
}

/// A file in `tmp/` that is removed when dropped.
struct Temporary(PathBuf);

impl Temporary {
    fn new(dir: &Path) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "download-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        Self(dir.join(name))
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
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
        let id = &repository.id;
        let index = online.fetch_index(id)?;
        let mut files = Vec::new();
        let mut absent = 0;
        for url in &repository.urls {
            match index.get(url) {
                Some(entry) => files.push(SnapshotFile {
                    path: served_path(url),
                    hash: entry.sha256,
                    size: entry.size,
                }),
                None => absent += 1,
            }
        }
        if files.is_empty() {
            lines.push(format!("{id}: nothing fetched yet; run `agm sync`"));
            continue;
        }
        let mut history = online
            .store
            .history(id)
            .map_err(|error| error.to_string())?
            .unwrap_or_else(|| History::new(id.as_str()));
        let latest = history.latest().cloned();
        let seq = latest.as_ref().map_or(1, |snapshot| snapshot.seq + 1);
        let root = build_snapshot(
            &online.store,
            &SnapshotSpec {
                repository: id.clone(),
                kind: Kind::Http,
                seq,
                created: reference_time.to_string(),
                upstream_point: Hash::of(index.to_cjson().as_bytes()).to_hex(),
                parent: latest.as_ref().map(|snapshot| snapshot.root),
                files,
            },
        )
        .map_err(|error| format!("{id}: {error}"))?;
        let unchanged = match &latest {
            Some(snapshot) => tree_of(online, snapshot.root)? == tree_of(online, root)?,
            None => false,
        };
        let skipped = if absent > 0 {
            format!(" ({absent} URLs not fetched yet)")
        } else {
            String::new()
        };
        if unchanged {
            let seq = latest.map_or(0, |snapshot| snapshot.seq);
            lines.push(format!("{id}: unchanged at #{seq}{skipped}"));
            continue;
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
        txn.put_history(&history)
            .map_err(|error| error.to_string())?;
        txn.commit().map_err(|error| error.to_string())?;
        lines.push(format!("{id}: #{seq} {root}{skipped}"));
    }
    Ok(lines)
}

/// The tree of the root `root`.
fn tree_of(online: &Online, root: Hash) -> Result<Hash, String> {
    let bytes = online
        .store
        .get(&root)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("the root {root} is not in the store"))?;
    let text = std::str::from_utf8(&bytes).map_err(|_| format!("the root {root} is not text"))?;
    Root::from_cjson(text)
        .map(|root| root.tree)
        .map_err(|error| format!("the root {root}: {error}"))
}

/// What `agm export` writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExportKind {
    /// The next release of this channel (protocol §5.6).
    Channel(String),
    /// A seed: every repository from nothing.
    Seed,
}

/// Write one volume for a channel release or a seed to `to` (DESIGN
/// §11.3), read it back, and record what it carried.
///
/// # Errors
/// Returns the message for stderr when the channel is unknown, nothing
/// changed, or the volume cannot be planned, written or read back.
pub(crate) fn export(
    online: &Online,
    kind: &ExportKind,
    to: &Path,
    reference_time: &str,
) -> Result<BuiltVolume, String> {
    let mut current: BTreeMap<String, ReleaseSnapshot> = BTreeMap::new();
    for id in online.config.repositories.keys() {
        let history = online
            .store
            .history(id)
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
    let mut releases = None;
    let mut transitions = Vec::new();
    match kind {
        ExportKind::Seed => {
            for (id, snapshot) in &current {
                transitions.push(transition(online, id, vec![None], *snapshot)?);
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
                transitions.push(transition(online, id, bases, *snapshot)?);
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
    let plan = VolumePlan {
        bundle: bundle.clone(),
        volume: 1,
        volumes: 1,
        created: reference_time.to_string(),
        transitions: transitions.clone(),
        structural: BTreeSet::new(),
    };
    fs::create_dir_all(to).map_err(|error| format!("creating {}: {error}", to.display()))?;
    let built = write_volume(&plan, &online.store, to, &WriteOptions::default())
        .map_err(|error| format!("writing the volume: {error}"))?;
    read_back(&built).map_err(|error| format!("reading the volume back: {error}"))?;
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

/// The transition of `id` to `snapshot` from `bases`: `keep` is the
/// result and the newest base (protocol §5.6), and its files are what
/// some base lacks (protocol §5.1).
fn transition(
    online: &Online,
    id: &str,
    bases: Vec<Option<Base>>,
    snapshot: ReleaseSnapshot,
) -> Result<Transition, String> {
    let mut keep = vec![snapshot.root];
    if let Some(Some(newest)) = bases.last() {
        keep.push(newest.root);
    }
    let files = carried_files(&online.store, &keep, &bases, &BTreeSet::new())
        .map_err(|error| format!("{id}: {error}"))?;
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

/// Record the volume's transitions in their histories (protocol §4.0).
fn record_transitions(online: &Online, built: &BuiltVolume) -> Result<(), String> {
    let mut txn = online
        .store
        .begin_write()
        .map_err(|error| error.to_string())?;
    for transition in &built.manifest.transitions {
        let id = &transition.repository;
        let mut history = online
            .store
            .history(id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("{id}: no history"))?;
        let tid = transition.tid().map_err(|error| error.to_string())?;
        if history.transitions.iter().any(|record| record.tid == tid) {
            continue;
        }
        history
            .push_transition(TransitionRecord {
                bases: transition.bases.clone(),
                result: transition.result,
                keep: transition.keep.clone(),
                tid,
                files: transition.files.clone(),
            })
            .map_err(|error| format!("{id}: {error}"))?;
        txn.put_history(&history)
            .map_err(|error| error.to_string())?;
    }
    txn.commit().map_err(|error| error.to_string())
}
