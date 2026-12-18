//! `agm import --watch`: import volumes as they land, for a one-way link
//! (protocol §5.7).
//!
//! The landing directory holds one `agm-<bundle>-v<k>/` directory per
//! volume, and their files arrive in any order, more than once, or never.
//! Each pass looks at every volume directory with a `volume.json`:
//!
//! - **Settling:** a volume is imported once it has settled: every archive
//!   its manifest lists is there and the directory did not change since the
//!   previous pass, or `settle` has passed since the volume was first seen.
//!   Before that, a file still on its way is not taken for a hole.
//! - **Late arrivals:** a volume that changes after its import is imported
//!   again. The import of a volume already applied fills holes and
//!   completes structural data (protocol §6.3), so a late copy repairs
//!   what was missing.
//! - **Failures:** a volume that is refused (a bad signature, say) is not
//!   tried again until its directory changes.
//!
//! What the watcher has seen is kept in `<store>/watch.json`, so passes
//! can run from a timer (`--once`) as well as in a loop.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use agm_core::store::Hash;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::VOLUME_FILE;

/// The watcher's memory, below the store directory.
const WATCH_FILE: &str = "watch.json";

/// What the watcher knows of one volume directory.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Seen {
    /// When it was first seen, RFC 3339.
    first: String,
    /// The fingerprint of its files at the previous pass.
    last: String,
    /// The fingerprint of its files when it was last imported or refused.
    done: Option<String>,
}

/// One pass's outcome for one volume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Waiting for files, or for the directory to stop changing.
    Settling,
    /// Imported: the import's summary.
    Imported(String),
    /// Imported again after more files arrived: the summary.
    Repaired(String),
    /// Refused: the message.
    Refused(String),
}

/// What one pass did.
#[derive(Debug)]
pub struct Pass {
    /// What happened to each volume directory that changed state, by name.
    pub events: Vec<(String, Event)>,
    /// The end of the import run, when the pass imported a volume
    /// ([`crate::import::end_run`]).
    pub ended: Option<crate::import::Ended>,
}

/// Run one pass over `landing` at `now`: import each settled volume, then,
/// when one was imported, end the run as `agm import` does, with the
/// pending `retention` (protocol §5.7, §6.3 step 8). A `volume.json`
/// larger than `max_manifest` bytes is refused unread (§6.1).
///
/// # Errors
/// Returns [`Error::Landing`](crate::Error::Landing) when the landing directory or the
/// watcher's memory cannot be read or written, or an error of
/// [`crate::import::end_run`].
pub fn pass(
    landing: &Path,
    store_dir: &Path,
    settle: SignedDuration,
    retention: SignedDuration,
    max_manifest: u64,
    now: Timestamp,
) -> Result<Pass, crate::Error> {
    let (events, applied) =
        pass_text(landing, store_dir, settle, max_manifest, now).map_err(crate::Error::Landing)?;
    let imported = events
        .iter()
        .any(|(_, event)| matches!(event, Event::Imported(_) | Event::Repaired(_)));
    let ended = if imported {
        Some(crate::import::end_run(store_dir, now, retention, applied)?)
    } else {
        None
    };
    Ok(Pass { events, ended })
}

/// [`pass`]'s imports, its errors as text, and whether one applied a
/// transition.
fn pass_text(
    landing: &Path,
    store_dir: &Path,
    settle: SignedDuration,
    max_manifest: u64,
    now: Timestamp,
) -> Result<(Vec<(String, Event)>, bool), String> {
    let memory_path = store_dir.join(WATCH_FILE);
    let mut memory: BTreeMap<String, Seen> = match fs::read_to_string(&memory_path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|error| format!("{}: {error}", memory_path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(error) => return Err(format!("reading {}: {error}", memory_path.display())),
    };
    let mut events = Vec::new();
    let mut applied = false;
    let mut import = |dir: &Path| {
        let report = crate::import::run_limited(dir, store_dir, true, max_manifest);
        applied |= report.as_ref().is_ok_and(|report| report.applied > 0);
        report
    };
    for dir in volume_dirs(landing)? {
        let name = dir
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        let fingerprint = fingerprint(&dir)?;
        let seen = memory.entry(name.clone()).or_insert_with(|| Seen {
            first: now.to_string(),
            last: String::new(),
            done: None,
        });
        let stable = seen.last == fingerprint;
        seen.last.clone_from(&fingerprint);
        let event = match &seen.done {
            Some(done) if *done == fingerprint => continue,
            Some(_) if !stable => Event::Settling,
            Some(_) => match import(&dir) {
                Ok(report) => Event::Repaired(report.summary()),
                Err(error) => Event::Refused(error.to_string()),
            },
            None => {
                let first: Timestamp = seen.first.parse().unwrap_or(now);
                let complete = stable && listed_archives_present(&dir);
                if complete || now.duration_since(first) >= settle {
                    match import(&dir) {
                        Ok(report) => Event::Imported(report.summary()),
                        Err(error) => Event::Refused(error.to_string()),
                    }
                } else {
                    Event::Settling
                }
            }
        };
        if event != Event::Settling {
            seen.done = Some(fingerprint);
        }
        events.push((name, event));
    }
    let text = serde_json::to_string_pretty(&memory).map_err(|error| error.to_string())?;
    agm_core::fsio::write_atomic(&memory_path, text.as_bytes())
        .map_err(|error| format!("writing {}: {error}", memory_path.display()))?;
    Ok((events, applied))
}

/// The volume directories of `landing` that hold a manifest, sorted.
fn volume_dirs(landing: &Path) -> Result<Vec<PathBuf>, String> {
    let entries =
        fs::read_dir(landing).map_err(|error| format!("reading {}: {error}", landing.display()))?;
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("agm-"))
                && path.join(VOLUME_FILE).is_file()
        })
        .collect();
    dirs.sort();
    Ok(dirs)
}

/// A digest of every file below `dir`: its path and size.
fn fingerprint(dir: &Path) -> Result<String, String> {
    let mut files = Vec::new();
    collect(dir, dir, &mut files)?;
    files.sort();
    let mut text = String::new();
    for (path, size) in &files {
        let _ = writeln!(text, "{path}\t{size}");
    }
    Ok(Hash::of(text.as_bytes()).to_hex())
}

fn collect(root: &Path, dir: &Path, files: &mut Vec<(String, u64)>) -> Result<(), String> {
    let entries =
        fs::read_dir(dir).map_err(|error| format!("reading {}: {error}", dir.display()))?;
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            collect(root, &path, files)?;
        } else if meta.is_file() {
            let relative = path.strip_prefix(root).map_or_else(
                |_| String::new(),
                |path| path.to_string_lossy().into_owned(),
            );
            files.push((relative, meta.len()));
        }
    }
    Ok(())
}

/// Whether every archive the manifest lists, structural and payload, is
/// in the volume directory. A manifest that does not parse counts as
/// complete: the import refuses it with the reason.
fn listed_archives_present(dir: &Path) -> bool {
    let Ok(text) = fs::read_to_string(dir.join(VOLUME_FILE)) else {
        return true;
    };
    let Ok(volume) = agm_core::volume::Volume::from_cjson(&text) else {
        return true;
    };
    volume
        .meta
        .iter()
        .map(|meta| meta.file.as_str())
        .chain(volume.archives.iter().map(String::as_str))
        .all(|file| dir.join(file).exists())
}
