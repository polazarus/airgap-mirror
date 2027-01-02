//! `agm check-candidate` (J4, protocol §9.5 steps 1–4): the sign host
//! rebuilds a fetch host's candidate and refuses it on any difference.
//!
//! The sign host's own state is the reference: the candidate must start
//! from it, and the rebuild runs on it. The rebuild writes that state (a
//! replayed sync, a plan), so it runs between a store savepoint and a copy
//! of the state files: a refused candidate, or a check that stops half
//! way, leaves the state as it was. An accepted one keeps the rebuild,
//! which J5's volumes are written from.
//!
//! Git is not rebuilt yet (J14): a candidate whose configuration has a
//! `git` repository is refused. Payload counts as present when the store
//! holds it, which a sign host's does for what it signed (J15 makes it
//! present by reference).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use agm_core::store::Hash;
use agm_core::volume::{Base, Transition, Volume};

use crate::candidate::{self, Candidate, Digest, Export, Proposed};
use crate::dir::Online;
use crate::error::Error;
use crate::release::ExportKind;
use crate::sync::SyncReport;

/// The directory, in the online directory, that holds what undoes a
/// check in progress.
const CHECK_DIR: &str = "check";
/// The file, in it, that names the store's savepoint; written last.
const SAVEPOINT_FILE: &str = "savepoint";

/// What an accepted candidate gave.
#[derive(Debug)]
pub struct Checked {
    /// The candidate.
    pub candidate: Candidate,
    /// The replayed sync's report: the failures the fetch host had too.
    pub report: SyncReport,
    /// The plan's lines.
    pub plan: Vec<String>,
    /// How many blobs `blobs/` held.
    pub blobs: usize,
}

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

/// Check the candidate in `dir` on the sign host `online`, at the time
/// `at` its operator confirms (decision 72).
///
/// # Errors
/// Returns [`Error::Refused`] with what differs from the rebuild or breaks
/// a rule of protocol §9.5, and another error when the online directory
/// cannot be read or written. Either way, the state is as it was.
pub fn check(online: &Online, dir: &Path, at: &str) -> Result<Checked, Error> {
    check_then(online, dir, at, |_, _| Ok(())).map(|(checked, ())| checked)
}

/// [`check`], then step 5 (J5): the volumes of the accepted candidate,
/// exported at its reference time to `to` as `agm export` writes them,
/// from the blobs this host checked, for `agm sign`.
///
/// # Errors
/// As [`check`], and as [`crate::release::export_to`]; the state is as it
/// was when the export fails.
pub fn check_and_export(
    online: &Online,
    dir: &Path,
    at: &str,
    (to, volume_size, media): (&Path, u64, Option<agm_export::media::Media>),
) -> Result<(Checked, Vec<agm_export::BuiltVolume>), Error> {
    check_then(online, dir, at, |candidate, _| {
        crate::release::export_to(online, &kind_of(candidate), to, at, volume_size, media)
    })
}

/// [`check`], then step 6 (J5): the volumes in `volume_dirs`, all of one
/// bundle, must be this host's rebuild: the same bundle id and time, the
/// same trust statements, and whole, the same transitions with the same
/// files. This host then records them as its own export would, so that
/// its state stays the signer's; the caller co-signs.
///
/// # Errors
/// As [`check`], and [`Error::Refused`] when a volume is not this host's
/// rebuild; the state is as it was.
pub fn check_and_compare(
    online: &Online,
    dir: &Path,
    at: &str,
    volume_dirs: &[PathBuf],
) -> Result<Checked, Error> {
    let manifests = read_volumes(volume_dirs)?;
    check_then(online, dir, at, |candidate, rebuild| {
        compare_volumes(online, candidate, &rebuild, &manifests)?;
        let manifests: Vec<&Volume> = manifests.iter().collect();
        crate::release::record_export(
            online,
            &kind_of(candidate),
            &manifests,
            rebuild.releases,
            (at, manifests[0].bundle.clone()),
            rebuild.current,
        )
    })
    .map(|(checked, ())| checked)
}

/// The export a candidate proposes.
fn kind_of(candidate: &Candidate) -> ExportKind {
    match &candidate.export {
        Export::Seed => ExportKind::Seed,
        Export::Channel(name) => ExportKind::Channel(name.clone()),
    }
}

/// What the rebuild made, for what runs after it.
struct Rebuild {
    transitions: Vec<Transition>,
    releases: Option<crate::dir::ReleaseList>,
    current: BTreeMap<String, crate::dir::ReleaseSnapshot>,
}

/// [`check`], with `after` run on the accepted candidate and its rebuild
/// before the state is kept: when `after` fails, the state is as it was.
fn check_then<T>(
    online: &Online,
    dir: &Path,
    at: &str,
    after: impl FnOnce(&Candidate, Rebuild) -> Result<T, Error>,
) -> Result<(Checked, T), Error> {
    undo_interrupted(online)?;
    let candidate = read_candidate(dir)?;
    before_the_rebuild(online, &candidate, at)?;
    let listed = list_blobs(dir)?;
    let savepoint = begin(online)?;
    let rebuilt = rebuild(online, &candidate, dir, &listed).and_then(|rebuild| {
        let (report, plan, rebuild) = rebuild;
        after(&candidate, rebuild).map(|value| (report, plan, value))
    });
    match rebuilt {
        Ok((report, plan, value)) => {
            online.store.release(savepoint)?;
            remove_check_dir(online)?;
            Ok((
                Checked {
                    candidate,
                    report,
                    plan,
                    blobs: listed.len(),
                },
                value,
            ))
        }
        Err(error) => match undo(online) {
            Ok(()) => Err(error),
            Err(undoing) => Err(Error::state(
                CHECK_DIR,
                format!(
                    "{error}; then undoing the rebuild failed, which the next check retries: {undoing}"
                ),
            )),
        },
    }
}

fn read_candidate(dir: &Path) -> Result<Candidate, Error> {
    let path = dir.join(candidate::CANDIDATE_FILE);
    let file = fs::File::open(&path)
        .map_err(|error| Error::io(format!("reading {}", path.display()), error))?;
    candidate::read(file).map_err(|message| refused(format!("{}: {message}", path.display())))
}

/// Steps before any write: the time, the configuration, the state, the
/// bases.
fn before_the_rebuild(online: &Online, candidate: &Candidate, at: &str) -> Result<(), Error> {
    if candidate.at != at {
        return Err(refused(format!(
            "its reference time is {}, not {at} as given with --at",
            candidate.at
        )));
    }
    let time: jiff::Timestamp = at
        .parse()
        .map_err(|error| Error::Config(format!("--at {at}: {error}")))?;
    if let Some(last) = last_run(online)?
        && time < last
    {
        return Err(refused(format!(
            "its reference time {at} is earlier than this host's last run, {last}"
        )));
    }
    if let Some(repository) = online
        .config
        .repositories
        .iter()
        .find(|(_, repository)| repository.git().is_some())
        .map(|(id, _)| id)
    {
        return Err(refused(format!(
            "{repository} is a git repository, which a sign host does not rebuild yet (J14)"
        )));
    }
    compare(
        "configuration",
        &candidate::config_digests(online)?,
        &candidate.config,
    )?;
    compare(
        "state diverged:",
        &candidate::state_digests(online)?,
        &candidate.state,
    )?;
    let signed = signed_results(online)?;
    for proposed in &candidate.transitions {
        for base in proposed.bases.iter().flatten() {
            if !signed.contains(&(proposed.repository.clone(), base.seq, base.root)) {
                return Err(refused(format!(
                    "{}: base {} ({}) is not one this host signed",
                    proposed.repository,
                    base.seq,
                    base.root.to_hex()
                )));
            }
        }
    }
    Ok(())
}

/// The latest reference time of this host's snapshots.
fn last_run(online: &Online) -> Result<Option<jiff::Timestamp>, Error> {
    let mut last = None;
    for repository in online.store.histories()? {
        let Some(history) = online.store.snapshots(&repository)? else {
            continue;
        };
        for snapshot in history.snapshots {
            let time: jiff::Timestamp = snapshot
                .created
                .parse()
                .map_err(|error| Error::state(format!("history/{repository}"), error))?;
            last = last.max(Some(time));
        }
    }
    Ok(last)
}

/// Each snapshot this host exported a transition to: repository, seq,
/// root.
fn signed_results(online: &Online) -> Result<BTreeSet<(String, u64, Hash)>, Error> {
    let mut signed = BTreeSet::new();
    for repository in online.store.histories()? {
        let Some(history) = online.store.history(&repository)? else {
            continue;
        };
        for transition in history.transitions {
            signed.insert((
                repository.clone(),
                transition.result.seq,
                transition.result.root,
            ));
        }
    }
    Ok(signed)
}

/// Refuse unless the candidate's `theirs` is this host's `ours`, naming
/// what differs.
fn compare(what: &str, ours: &[Digest], theirs: &[Digest]) -> Result<(), Error> {
    let ours: BTreeMap<&str, Hash> = ours.iter().map(|d| (d.name.as_str(), d.sha256)).collect();
    let theirs: BTreeMap<&str, Hash> = theirs.iter().map(|d| (d.name.as_str(), d.sha256)).collect();
    let differing: Vec<&str> = ours
        .keys()
        .chain(theirs.keys())
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|name| ours.get(name) != theirs.get(name))
        .collect();
    if differing.is_empty() {
        Ok(())
    } else {
        Err(refused(format!("{what} {} differ", differing.join(", "))))
    }
}

/// The blobs of `dir/blobs/`, each at `<hh>/<hex>` of its name: anything
/// else there is refused.
fn list_blobs(dir: &Path) -> Result<BTreeMap<Hash, PathBuf>, Error> {
    let top = dir.join("blobs");
    let read = |path: &Path| {
        fs::read_dir(path).map_err(|error| Error::io(format!("reading {}", path.display()), error))
    };
    let mut blobs = BTreeMap::new();
    if !top.exists() {
        return Ok(blobs);
    }
    for entry in read(&top)? {
        let entry =
            entry.map_err(|error| Error::io(format!("reading {}", top.display()), error))?;
        let prefix = entry.file_name().to_string_lossy().into_owned();
        if !entry.path().is_dir() {
            return Err(refused(format!("blobs/{prefix} is not a directory")));
        }
        for blob in read(&entry.path())? {
            let blob = blob.map_err(|error| Error::io(format!("reading blobs/{prefix}"), error))?;
            let name = blob.file_name().to_string_lossy().into_owned();
            let hash = Hash::from_hex(&name)
                .ok()
                .filter(|hash| hash.to_hex() == name && name.starts_with(&prefix))
                .filter(|_| blob.path().is_file())
                .ok_or_else(|| {
                    refused(format!(
                        "blobs/{prefix}/{name} is not a blob named by its hash"
                    ))
                })?;
            blobs.insert(hash, blob.path());
        }
    }
    Ok(blobs)
}

/// Save what undoes the rebuild: the state files, then the store's
/// savepoint, whose file is written last.
fn begin(online: &Online) -> Result<u64, Error> {
    let saved = online.dir.join(CHECK_DIR);
    let io = |what: &Path, error| Error::io(format!("writing {}", what.display()), error);
    fs::create_dir_all(&saved).map_err(|error| io(&saved, error))?;
    for (from, name) in state_files(online)? {
        let to = saved.join(&name);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).map_err(|error| io(parent, error))?;
        }
        fs::copy(&from, &to).map_err(|error| io(&to, error))?;
    }
    let id = online.store.savepoint()?;
    let file = saved.join(SAVEPOINT_FILE);
    agm_core::fsio::write_atomic(&file, id.to_string().as_bytes())
        .map_err(|error| io(&file, error))?;
    Ok(id)
}

/// The state files present, and their names relative to the online
/// directory.
fn state_files(online: &Online) -> Result<Vec<(PathBuf, String)>, Error> {
    let mut files = Vec::new();
    for dir in candidate::STATE_DIRS {
        let Ok(entries) = fs::read_dir(online.dir.join(dir)) else {
            continue;
        };
        for entry in entries {
            let entry = entry.map_err(|error| Error::io(format!("reading {dir}/"), error))?;
            if entry.path().is_file() {
                let name = entry.file_name().to_string_lossy().into_owned();
                files.push((entry.path(), format!("{dir}/{name}")));
            }
        }
    }
    for file in candidate::STATE_FILES {
        let path = online.dir.join(file);
        if path.is_file() {
            files.push((path, file.to_string()));
        }
    }
    files.sort();
    Ok(files)
}

/// Undo a check that stopped before it ended: a `check/` with a savepoint
/// file is restored, one without is only removed (nothing was written).
fn undo_interrupted(online: &Online) -> Result<(), Error> {
    let saved = online.dir.join(CHECK_DIR);
    if saved.join(SAVEPOINT_FILE).is_file() {
        undo(online)
    } else {
        remove_check_dir(online)
    }
}

/// Put the state files and the store back as `check/` saved them.
fn undo(online: &Online) -> Result<(), Error> {
    let saved = online.dir.join(CHECK_DIR);
    let file = saved.join(SAVEPOINT_FILE);
    let text = fs::read_to_string(&file)
        .map_err(|error| Error::io(format!("reading {}", file.display()), error))?;
    let id: u64 = text
        .trim()
        .parse()
        .map_err(|error| Error::state(file.display().to_string(), error))?;
    let io = |what: &Path, error| Error::io(format!("restoring {}", what.display()), error);
    for (path, _) in state_files(online)? {
        fs::remove_file(&path).map_err(|error| io(&path, error))?;
    }
    for dir in candidate::STATE_DIRS {
        let Ok(entries) = fs::read_dir(saved.join(dir)) else {
            continue;
        };
        for entry in entries {
            let entry = entry.map_err(|error| io(&saved, error))?;
            let to = online.dir.join(dir).join(entry.file_name());
            fs::create_dir_all(online.dir.join(dir)).map_err(|error| io(&to, error))?;
            fs::copy(entry.path(), &to).map_err(|error| io(&to, error))?;
        }
    }
    for name in candidate::STATE_FILES {
        let from = saved.join(name);
        if from.is_file() {
            let to = online.dir.join(name);
            fs::copy(&from, &to).map_err(|error| io(&to, error))?;
        }
    }
    if online.store.has_savepoint(id)? {
        online.store.restore(id)?;
    }
    remove_check_dir(online)
}

fn remove_check_dir(online: &Online) -> Result<(), Error> {
    let saved = online.dir.join(CHECK_DIR);
    match fs::remove_dir_all(&saved) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::io(format!("removing {}", saved.display()), error)),
    }
}

/// Steps 2–4: take in the blobs, replay the sync, plan, and compare the
/// transitions and the carried set with the candidate's.
fn rebuild(
    online: &Online,
    candidate: &Candidate,
    dir: &Path,
    listed: &BTreeMap<Hash, PathBuf>,
) -> Result<(SyncReport, Vec<String>, Rebuild), Error> {
    for (hash, path) in listed {
        let file = fs::File::open(path)
            .map_err(|error| Error::io(format!("reading {}", path.display()), error))?;
        online
            .store
            .insert_reader(hash, None, file)
            .map_err(|error| {
                refused(format!(
                    "{}: {error}",
                    path.strip_prefix(dir).unwrap_or(path).display()
                ))
            })?;
    }
    let now: jiff::Timestamp = candidate
        .at
        .parse()
        .map_err(|error| refused(format!("reference time: {error}")))?;
    let report =
        crate::sync::sync_replay(online, now, &candidate.record).map_err(rebuild_failed)?;
    let plan = crate::release::plan(online, &candidate.at).map_err(rebuild_failed)?;
    let kind = kind_of(candidate);
    let current = crate::release::latest_snapshots(online)?;
    let mut declared = BTreeSet::new();
    let (transitions, releases) =
        crate::release::transitions_of(online, &kind, &current, &mut declared)
            .map_err(rebuild_failed)?;
    let files: Vec<Hash> = transitions
        .iter()
        .flat_map(|transition| transition.files.iter().map(|file| file.sha256))
        .collect();
    let rebuilt: Vec<Proposed> = transitions
        .iter()
        .map(|transition| Proposed {
            repository: transition.repository.clone(),
            bases: transition.bases.clone(),
            result: transition.result,
        })
        .collect();
    compare_transitions(&rebuilt, &candidate.transitions)?;
    let expected = candidate::carried(&candidate.record, files);
    let held: BTreeSet<Hash> = listed.keys().copied().collect();
    if let Some(missing) = expected.difference(&held).next() {
        return Err(refused(format!(
            "blobs/ lacks {}, which the transitions carry",
            missing.to_hex()
        )));
    }
    if let Some(extra) = held.difference(&expected).next() {
        return Err(refused(format!(
            "blobs/ holds {}, which nothing carries",
            extra.to_hex()
        )));
    }
    Ok((
        report,
        plan,
        Rebuild {
            transitions,
            releases,
            current,
        },
    ))
}

/// The most bytes a `volume.json` read here may have, as a site's import
/// reads it.
const MAX_MANIFEST: u64 = 4 << 30;

/// The manifests of `volume_dirs`, read bounded and strictly.
fn read_volumes(volume_dirs: &[PathBuf]) -> Result<Vec<Volume>, Error> {
    use std::io::Read as _;
    let mut manifests = Vec::new();
    for dir in volume_dirs {
        let path = dir.join("volume.json");
        let file = fs::File::open(&path)
            .map_err(|error| Error::io(format!("reading {}", path.display()), error))?;
        let mut bytes = Vec::new();
        file.take(MAX_MANIFEST + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| Error::io(format!("reading {}", path.display()), error))?;
        if bytes.len() as u64 > MAX_MANIFEST {
            return Err(refused(format!(
                "{}: more than {MAX_MANIFEST} bytes",
                path.display()
            )));
        }
        let text = String::from_utf8(bytes)
            .map_err(|error| refused(format!("{}: {error}", path.display())))?;
        manifests.push(
            Volume::from_cjson(&text)
                .map_err(|error| refused(format!("{}: {error}", path.display())))?,
        );
    }
    manifests.sort_by_key(|manifest| manifest.volume);
    Ok(manifests)
}

/// Refuse unless `manifests` are every volume of the bundle this host's
/// `rebuild` of `candidate` makes (protocol §9.5 step 6).
fn compare_volumes(
    online: &Online,
    candidate: &Candidate,
    rebuild: &Rebuild,
    manifests: &[Volume],
) -> Result<(), Error> {
    let bundle = agm_core::volume::bundle_id(&candidate.at, &rebuild.transitions)
        .map_err(|error| Error::Export(error.to_string()))?;
    let trust = crate::statements::carried(&online.dir)?;
    let numbers: Vec<u32> = manifests.iter().map(|manifest| manifest.volume).collect();
    let all: Vec<u32> = (1..=u32::try_from(manifests.len()).unwrap_or(u32::MAX)).collect();
    if numbers != all
        || manifests
            .iter()
            .any(|m| m.volumes as usize != manifests.len())
    {
        return Err(refused(format!(
            "the volumes given are {numbers:?}: a co-signer needs every volume of the bundle"
        )));
    }
    for manifest in manifests {
        let volume = manifest.volume;
        if manifest.bundle != bundle {
            return Err(refused(format!(
                "volume {volume} is of bundle {}, this host's rebuild is {bundle}",
                manifest.bundle
            )));
        }
        if manifest.created != candidate.at {
            return Err(refused(format!(
                "volume {volume} was created at {}, not {}",
                manifest.created, candidate.at
            )));
        }
        if manifest.trust != trust {
            return Err(refused(format!(
                "volume {volume} carries other trust statements than this host's"
            )));
        }
    }
    let whole = crate::release::whole_transitions(&manifests.iter().collect::<Vec<_>>())?;
    let sorted = |transition: &Transition| {
        let mut files = transition.files.clone();
        files.sort_by(|left, right| left.path.cmp(&right.path));
        files
    };
    let theirs: BTreeMap<&str, &Transition> =
        whole.iter().map(|t| (t.repository.as_str(), t)).collect();
    let ours: BTreeMap<&str, &Transition> = rebuild
        .transitions
        .iter()
        .map(|t| (t.repository.as_str(), t))
        .collect();
    for repository in ours.keys().chain(theirs.keys()).collect::<BTreeSet<_>>() {
        let (Some(mine), Some(given)) = (ours.get(repository), theirs.get(repository)) else {
            return Err(refused(format!(
                "{repository}: a transition in only one of the volumes and this host's rebuild"
            )));
        };
        let differs =
            if (mine.bases.as_slice(), mine.result) != (given.bases.as_slice(), given.result) {
                Some("its bases or result")
            } else if mine.keep != given.keep {
                Some("its kept roots")
            } else if sorted(mine) != sorted(given) {
                Some("its files")
            } else {
                None
            };
        if let Some(what) = differs {
            return Err(refused(format!(
                "{repository}: the volumes differ from this host's rebuild in {what}"
            )));
        }
    }
    Ok(())
}

/// A rebuild that fails on what the candidate gave is a refusal; one
/// that fails on this machine (a file, the store) is its own error.
fn rebuild_failed(error: Error) -> Error {
    if error.is_local() {
        error
    } else {
        refused(format!("the rebuild failed: {error}"))
    }
}

/// Refuse unless the rebuilt transitions are the proposed ones.
fn compare_transitions(rebuilt: &[Proposed], proposed: &[Proposed]) -> Result<(), Error> {
    let show = |list: &[Proposed], repository: &str| {
        list.iter()
            .find(|transition| transition.repository == repository)
            .map_or_else(
                || "none".to_string(),
                |transition| describe(transition.bases.as_slice(), &transition.result),
            )
    };
    let repositories: BTreeSet<&str> = rebuilt
        .iter()
        .chain(proposed)
        .map(|transition| transition.repository.as_str())
        .collect();
    for repository in repositories {
        let (ours, theirs) = (show(rebuilt, repository), show(proposed, repository));
        if ours != theirs {
            return Err(refused(format!(
                "{repository}: the rebuild gives {ours}, the candidate proposes {theirs}"
            )));
        }
    }
    if rebuilt != proposed {
        return Err(refused("the transitions are not in repository order"));
    }
    Ok(())
}

fn describe(bases: &[Option<Base>], result: &Base) -> String {
    let bases: Vec<String> = bases
        .iter()
        .map(|base| {
            base.as_ref()
                .map_or_else(|| "nothing".to_string(), |base| base.seq.to_string())
        })
        .collect();
    format!(
        "{} -> {} ({})",
        bases.join("|"),
        result.seq,
        result.root.to_hex()
    )
}

#[cfg(test)]
mod tests {
    use agm_testutil::TestDir;

    use super::*;

    fn online(dir: &Path, config: &str) -> Online {
        fs::write(dir.join(crate::config::CONFIG_FILE), config).unwrap();
        Online::open(dir).unwrap()
    }

    /// A check that stopped after it saved the state is undone by the
    /// next one: the state files and the store are as they were.
    #[test]
    fn an_interrupted_check_is_undone() {
        let dir = TestDir::new("check-interrupted");
        let online = online(
            &dir,
            "[repository.tools]\nkind = \"http\"\nurls = [\"https://example.org/a\"]\n",
        );
        fs::create_dir_all(dir.join("selection")).unwrap();
        fs::write(dir.join("selection/tools.json"), b"before").unwrap();
        let before = candidate::state_digests(&online).unwrap();
        begin(&online).unwrap();
        fs::write(dir.join("selection/tools.json"), b"after").unwrap();
        fs::write(dir.join("retired.json"), b"new").unwrap();
        online
            .store
            .fetch_table("tools")
            .put([("https://example.org/a", b"v".as_slice())])
            .unwrap();
        assert_ne!(candidate::state_digests(&online).unwrap(), before);
        drop(online);
        let online = Online::open(&dir).unwrap();
        undo_interrupted(&online).unwrap();
        assert_eq!(candidate::state_digests(&online).unwrap(), before);
        assert!(!dir.join(CHECK_DIR).exists());
        // A check/ without its savepoint file had written nothing.
        fs::create_dir_all(dir.join(CHECK_DIR).join("selection")).unwrap();
        undo_interrupted(&online).unwrap();
        assert!(!dir.join(CHECK_DIR).exists());
        assert_eq!(candidate::state_digests(&online).unwrap(), before);
    }

    /// Git is not rebuilt yet: a sign host with a git repository refuses,
    /// before it writes anything.
    #[test]
    fn a_git_repository_is_refused_until_j14() {
        let dir = TestDir::new("check-git");
        let online = online(
            &dir,
            "[repository.g]\nkind = \"git\"\nrepos = [\"a.org/b\"]\n",
        );
        let candidate = Candidate {
            at: "2027-01-01T00:00:00Z".to_string(),
            export: Export::Seed,
            config: Vec::new(),
            state: Vec::new(),
            record: crate::record::Record::from_requests(BTreeMap::new()),
            transitions: Vec::new(),
        };
        let error = before_the_rebuild(&online, &candidate, &candidate.at).unwrap_err();
        assert!(
            error.to_string().contains("g is a git repository"),
            "{error}"
        );
    }
}
