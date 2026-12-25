//! The import store: staging, applying transitions and activation
//! (protocol §2, §4.1, §6.2, §6.3 and §7).
//!
//! An [`ImportStore`] is one offline site's store below a root directory.
//! [`ImportStore::apply`] is the heart of it: a transition applies only from one of its
//! exact bases, its staged payload files and its history entry commit in
//! one write transaction, and the state document follows.
//!
//! A root that is not usable yet (a structural blob still missing) is not
//! made live; its place in the state is recorded anyway and the caller can
//! make it live later with [`ImportStore::activate`] once the structural blob arrives.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use agm_core::history::{History, Snapshot};
use agm_core::root::Root;
use agm_core::store::{Hash, Store, WriteTxn};
use agm_core::volume::{Base, FileKind, Transition, Volume};

use crate::error::Error;
use crate::staging::{Incoming, Staging};
use crate::state::{self, Document, RepoState};

/// The directory below the site root that holds the main store.
pub const STORE_DIR: &str = "store";

/// The directory below the site root that holds the staging area.
pub const STAGING_DIR: &str = "staging";

/// The directory below the site root that holds the state documents.
pub const STATE_DIR: &str = "state";

/// The directory below the staging area that holds the manifests of the
/// staged volumes, as `<bundle>-v<k>.json` (protocol §6.2).
pub const VOLUMES_DIR: &str = "volumes";

/// The result of applying a transition (protocol §6.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applied {
    /// Whether the result root is live after the transition.
    pub activated: bool,
    /// The repository's missing set after the transition, sorted and
    /// unique: the payload blobs that are not in the main store.
    pub missing: Vec<Hash>,
}

/// What [`ImportStore::prune_staging`] dropped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    /// Staged volumes past the retention.
    pub volumes: u64,
    /// Staged blobs no remaining staged volume lists.
    pub blobs: u64,
}

/// The import store of one offline site.
///
/// Create it with [`ImportStore::open`], which creates the layout below
/// `root`: `store/` (an [`agm_core::store::Store`]), `staging/` and
/// `state/`. Opening an existing root keeps its contents.
pub struct ImportStore {
    /// The site root: `store/`, `staging/` and `state/` live under it.
    pub root: PathBuf,
    store: Store,
    staging: Staging,
}

impl ImportStore {
    /// Open the import store in `root`, creating the layout if needed.
    ///
    /// The layout is `store/` (an [`agm_core::store::Store`]), `staging/`
    /// and `state/`; an existing store is reopened with its contents.
    ///
    /// # Errors
    /// Returns an error if a directory cannot be created or the main store
    /// cannot be opened.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, Error> {
        let root = root.as_ref().to_path_buf();
        let staging_root = root.join(STAGING_DIR);
        let state_root = root.join(STATE_DIR);
        fs::create_dir_all(&staging_root)?;
        fs::create_dir_all(&state_root)?;
        let staging = Staging::open(&staging_root)?;
        let store = Store::open(&root.join(STORE_DIR))?;
        Ok(Self {
            root,
            store,
            staging,
        })
    }

    /// The main store (`store/` below the site root).
    #[must_use]
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Whether `hash` is staged.
    ///
    /// This function cannot fail: it returns `false` when the blob is not
    /// staged or cannot be inspected.
    #[must_use]
    pub fn staged(&self, hash: &Hash) -> bool {
        self.staging.contains(hash).unwrap_or(false)
    }

    /// How many blobs staging holds.
    ///
    /// # Errors
    /// Returns an error if the staging store cannot be read.
    pub fn staged_count(&self) -> Result<u64, Error> {
        Ok(self.staging.list()?.len() as u64)
    }

    /// Copy `bytes` into staging under `hash`, leaving the main store
    /// untouched.
    ///
    /// The blob is staged only after its hash checks out. A small one
    /// waits in memory for the next batch (see [`crate::staging`]).
    ///
    /// # Errors
    /// Returns an error if `bytes` is not the SHA-256 of `hash`, or if the
    /// blob cannot be written.
    pub fn stage_blob(&self, hash: &Hash, bytes: &[u8]) -> Result<(), Error> {
        self.staging.write(hash, bytes)
    }

    /// Stream `reader` into staging while hashing it (protocol §6.2).
    ///
    /// Nothing is staged until the caller, who can now compare the hash
    /// with what it expected, calls [`ImportStore::keep`]; dropping the
    /// [`Incoming`] discards the bytes. A blob under the inline limit is
    /// held in memory, a larger one streamed to a file, so a blob of any
    /// size costs at most that limit and a 64 KiB buffer.
    ///
    /// # Errors
    /// Returns an error if the reader fails or the file cannot be written.
    pub fn receive(&self, reader: impl std::io::Read) -> Result<Incoming, Error> {
        self.staging.receive(reader)
    }

    /// Stage a blob [`ImportStore::receive`] took in, and return whether it
    /// is new; one already staged is left as it was.
    ///
    /// # Errors
    /// Returns an error if the blob cannot be staged.
    pub fn keep(&self, incoming: Incoming) -> Result<bool, Error> {
        self.staging.keep(incoming)
    }

    /// The staged blob `hash`, opened for reading, or `None` when it is
    /// not staged.
    ///
    /// # Errors
    /// Returns an error if the staged copy cannot be opened.
    pub fn open_staged(&self, hash: &Hash) -> Result<Option<agm_core::store::BlobReader>, Error> {
        self.staging.open_blob(hash)
    }

    /// The staged bytes of `hash`, or `None` when it is not staged. For
    /// small blobs, such as tree nodes; [`ImportStore::receive`] and the
    /// commits stream the large ones.
    ///
    /// # Errors
    /// Returns an error if the staged copy cannot be read.
    pub fn read_staged(&self, hash: &Hash) -> Result<Option<Vec<u8>>, Error> {
        self.staging.read(hash)
    }

    /// Remove the staged copy of `hash`, if there is one.
    ///
    /// # Errors
    /// Returns an error if the copy cannot be removed.
    pub fn unstage(&self, hash: &Hash) -> Result<(), Error> {
        self.unstage_all(std::slice::from_ref(hash))
    }

    /// Remove the staged copies of `hashes`, in one transaction.
    ///
    /// # Errors
    /// Returns an error if a copy cannot be removed.
    pub fn unstage_all(&self, hashes: &[Hash]) -> Result<(), Error> {
        self.staging.remove_all(hashes)
    }

    /// Move the staged blob `hash` into the main store, in one write
    /// transaction, and remove its staging copy.
    ///
    /// # Errors
    /// Returns an error if the blob is not staged, or if it cannot be read
    /// or committed.
    pub fn commit_staged(&self, hash: &Hash) -> Result<(), Error> {
        self.commit_staged_all(std::slice::from_ref(hash))
    }

    /// Move the staged blobs `hashes` into the main store in one write
    /// transaction, then remove their staging copies.
    ///
    /// One transaction for all of them: a commit each costs an fsync and,
    /// over thousands of tree nodes, fragments the database (check C5).
    /// Nothing is committed if one of them is not staged.
    ///
    /// # Errors
    /// Returns an error if a blob is not staged, or if one cannot be read
    /// or committed.
    pub fn commit_staged_all(&self, hashes: &[Hash]) -> Result<(), Error> {
        let mut txn = self.store.begin_write()?;
        for hash in hashes {
            let Some(blob) = self.staging.open_blob(hash)? else {
                return Err(Error::NotStaged(*hash));
            };
            txn.insert_reader(hash, blob.len(), blob)?;
        }
        txn.commit()?;
        self.staging.remove_all(hashes)
    }

    /// Remove the staging area and return how many blobs were dropped.
    ///
    /// Pending transitions and their blobs go with it; the main store and
    /// the state documents are untouched.
    ///
    /// # Errors
    /// Returns an error if the staging area cannot be read or removed.
    pub fn drop_pending(&self) -> Result<u64, Error> {
        let dropped = self.staging.clear()?;
        let volumes = self.root.join(STAGING_DIR).join(VOLUMES_DIR);
        match fs::remove_dir_all(&volumes) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(dropped),
        }
    }

    /// Keep the manifest of a verified volume in staging, so its
    /// transitions can still apply in a later run and transitions of other
    /// volumes that `need` it know it arrived (protocol §6.2, §6.3).
    ///
    /// `bytes` are the exact bytes of `volume.json` the signature was
    /// checked over. Staging a volume twice is a no-op. The blobs staged
    /// so far are written first, so a staged volume's blobs are durable.
    ///
    /// # Errors
    /// Returns an error if the blobs or the file cannot be written.
    pub fn stage_volume(&self, volume: &Volume, bytes: &[u8]) -> Result<(), Error> {
        self.staging.flush()?;
        crate::fsutil::write_atomic(&self.volume_path(&volume.bundle, volume.volume), bytes)
    }

    /// [`ImportStore::stage_volume`] from a synced copy of the manifest,
    /// renamed into place instead of written again, so its text is never
    /// held (R74). The copy must be in the staged volumes' directory,
    /// [`ImportStore::incoming_manifest`].
    ///
    /// # Errors
    /// Returns an error if the blobs cannot be written or the copy cannot
    /// be moved.
    pub fn stage_volume_copy(&self, volume: &Volume, copy: &Path) -> Result<(), Error> {
        self.staging.flush()?;
        let path = self.volume_path(&volume.bundle, volume.volume);
        fs::rename(copy, &path)?;
        if let Some(dir) = path.parent() {
            agm_core::fsio::sync_dir(dir)?;
        }
        Ok(())
    }

    /// Where the manifest of a volume being imported is copied in `root`,
    /// the site root: in the staged volumes' directory, made if needed, so
    /// that staging it is a rename; under a name the staged volumes never
    /// have (they end in `.json`), one per process.
    ///
    /// # Errors
    /// Returns an error if the directory cannot be made.
    pub fn incoming_manifest(root: &Path) -> Result<PathBuf, Error> {
        let dir = root.join(STAGING_DIR).join(VOLUMES_DIR);
        fs::create_dir_all(&dir)?;
        Ok(dir.join(format!("incoming-{}.part", std::process::id())))
    }

    /// Whether volume `number` of `bundle` is staged.
    #[must_use]
    pub fn volume_staged(&self, bundle: &str, number: u32) -> bool {
        self.volume_path(bundle, number).is_file()
    }

    /// The manifests of every staged volume, in file-name order.
    ///
    /// # Errors
    /// Returns an error if the directory cannot be read or a manifest no
    /// longer parses.
    pub fn staged_volumes(&self) -> Result<Vec<Volume>, Error> {
        let dir = self.root.join(STAGING_DIR).join(VOLUMES_DIR);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut names = Vec::new();
        for entry in entries {
            let name = entry?.file_name().to_string_lossy().into_owned();
            // The names are written by `stage_volume`, always in lowercase.
            if Path::new(&name)
                .extension()
                .is_some_and(|ext| ext == "json")
            {
                names.push(name);
            }
        }
        names.sort();
        let mut volumes = Vec::with_capacity(names.len());
        for name in names {
            // Read as a stream: a staged manifest is never held as text
            // (R74). It was bounded when it was copied in.
            let file = std::io::BufReader::new(fs::File::open(dir.join(&name))?);
            let volume = Volume::from_reader(file).map_err(|error| Error::StagedVolume {
                name: name.clone(),
                message: error.to_string(),
            })?;
            volumes.push(volume);
        }
        Ok(volumes)
    }

    /// Forget a staged volume's manifest once none of its transitions can
    /// apply any more. Its blobs stay until GC or `drop_pending`.
    ///
    /// # Errors
    /// Returns an error if the file cannot be removed.
    pub fn unstage_volume(&self, bundle: &str, number: u32) -> Result<(), Error> {
        match fs::remove_file(self.volume_path(bundle, number)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// Drop the staged volumes staged more than `max_age` before `now`,
    /// then every staged blob that no remaining staged volume lists
    /// (protocol §6.3 step 8, §6.4).
    ///
    /// A volume whose transitions have all applied is already forgotten by
    /// the import that applied them, so this also drops the staging copies
    /// of what was applied. A staged volume's age is the time its manifest
    /// was last staged.
    ///
    /// # Errors
    /// Returns an error if staging cannot be read or a file cannot be
    /// removed.
    pub fn prune_staging(
        &self,
        now: jiff::Timestamp,
        max_age: jiff::SignedDuration,
    ) -> Result<Pruned, Error> {
        let mut pruned = Pruned::default();
        let mut listed: BTreeSet<Hash> = BTreeSet::new();
        for volume in self.staged_volumes()? {
            let path = self.volume_path(&volume.bundle, volume.volume);
            let staged = fs::metadata(&path)?.modified()?;
            let staged = jiff::Timestamp::try_from(staged).unwrap_or(now);
            if now.duration_since(staged) > max_age {
                self.unstage_volume(&volume.bundle, volume.volume)?;
                pruned.volumes += 1;
                continue;
            }
            for transition in &volume.transitions {
                listed.extend(transition.files.iter().map(|file| file.sha256));
            }
        }
        let unlisted: Vec<Hash> = self
            .staging
            .list()?
            .into_iter()
            .filter(|hash| !listed.contains(hash))
            .collect();
        self.staging.remove_all(&unlisted)?;
        pruned.blobs = unlisted.len() as u64;
        Ok(pruned)
    }

    /// The path of a staged volume's manifest.
    fn volume_path(&self, bundle: &str, number: u32) -> PathBuf {
        self.root
            .join(STAGING_DIR)
            .join(VOLUMES_DIR)
            .join(format!("{bundle}-v{number}.json"))
    }

    /// Apply `transition` to its repository, using the staged blobs of
    /// `path` for the transition's files.
    ///
    /// The transition must start from one of the repository's current
    /// bases: the same sequence number and root, or a `null` base when the
    /// state is `0` (protocol §6.3). A transition with a `null` base only
    /// applies to a repository that is at nothing.
    ///
    /// On success the transition's staged files are committed to the main
    /// store and the repository history is extended with the result in one
    /// write transaction, then the state document is updated: `seq` and
    /// `root` from the result, `keep` from the transition's kept roots, and
    /// `live` set to the result root unless a structural blob is still
    /// missing. Files that are not staged are holes and join the missing
    /// set; delivered blobs leave it, and a file already in the main store
    /// is present rather than a hole. Staging copies of the transition's
    /// files are left in place: the store and the history are the
    /// authority, and `drop_pending` or the caller's GC removes them.
    ///
    /// A result that is not above the current sequence is a replay, an
    /// older volume or a conflicting snapshot at the same number, and is
    /// ignored: nothing is rolled back and the current state is reported
    /// through [`Applied::activated`]. An exact replay still delivers any
    /// files that arrived late. A transition that does not keep its result
    /// root is rejected, as is one the history cannot record.
    ///
    /// `path` only supplies the reference time recorded for the new
    /// snapshot; the transition carries the roots and files that matter.
    ///
    /// # Errors
    /// Returns [`Error::WaitingForBase`] with the allowed bases when the
    /// repository is not subscribed or is not at one of them,
    /// [`Error::InvalidTransition`] when the transition does not keep its
    /// result root, [`Error::SeqMismatch`] when the history cannot record
    /// the result, and a store or state error if the blobs, the history or
    /// the state document cannot be written.
    pub fn apply(&self, path: &Volume, transition: &Transition) -> Result<Applied, Error> {
        if !transition.keep.contains(&transition.result.root) {
            return Err(Error::InvalidTransition(format!(
                "keep does not contain the result root {}",
                transition.result.root
            )));
        }
        let directory = self.root.join(STATE_DIR);
        let document = match state::load(&directory, &transition.repository)? {
            Some(document) => document,
            None => Document::from_repo(&RepoState::at_nothing(&transition.repository), &[]),
        };
        // An exact replay of the snapshot we are on is accepted whatever its
        // bases say: a late copy must be able to fill a hole without
        // rolling the repository back (protocol §6.3).
        let replay =
            transition.result.seq == document.seq && document.root == Some(transition.result.root);
        if transition.result.seq < document.seq
            || (transition.result.seq == document.seq && !replay)
        {
            // Not above the current sequence: an older volume or a
            // conflicting snapshot at the same number never rolls the
            // repository back. This comes before the bases, since an old
            // volume's bases are older still and never match: it is
            // ignored, not waiting.
            return Ok(ignored(&document, &transition.result));
        }
        if !replay && !matches(&document, &transition.bases) {
            return Err(Error::WaitingForBase(base_roots(&transition.bases)));
        }
        if !replay {
            self.check_overlap(&transition.repository, &transition.result.root)?;
        }
        let is_git = self.receive_git(&document, transition)?;

        let (blobs, holes) = staged_files(&self.store, &self.staging, transition)?;
        let mut missing: BTreeSet<Hash> = document.missing.iter().copied().collect();
        for hole in &holes {
            missing.insert(*hole);
        }
        for hash in &blobs {
            missing.remove(hash);
        }
        let holes = hole_records(&document, transition, &holes)?;

        // Only the snapshots are read and written: a site records no
        // transition records, and rewriting the whole history on every
        // apply would grow with the site's age (check C5).
        let mut history = match self.store.snapshots(&transition.repository)? {
            Some(history) => history,
            None => History::new(&transition.repository),
        };
        if !replay {
            record(
                &mut history,
                Snapshot {
                    seq: transition.result.seq,
                    root: transition.result.root,
                    created: path.created.clone(),
                },
            )?;
        }

        // One write transaction: the blobs and the history together.
        let txn = self.stage_transition(&blobs, &history)?;
        txn.commit()?;

        let (seq, root, keep, live, structural_missing) = if replay {
            (
                document.seq,
                document.root,
                document.keep.clone(),
                document.live,
                document.structural_missing.clone(),
            )
        } else {
            let live = if document.structural_missing.is_empty() {
                Some(transition.result.root)
            } else {
                document.live
            };
            (
                transition.result.seq,
                Some(transition.result.root),
                sorted_unique(transition.keep.iter().copied()),
                live,
                document.structural_missing.clone(),
            )
        };
        let missing: Vec<Hash> = missing.into_iter().collect();
        // The overlay is built before the state that makes the root live
        // is saved, so a filtered path is never live without it (protocol
        // §7.3); a late copy that fills a hole rebuilds it, and so does a
        // root that had none (its source type has none, which costs one
        // read, or it was not in the store yet).
        let overlay =
            if live == document.live && missing == document.missing && document.overlay.is_some() {
                document.overlay
            } else {
                self.overlay(live, &missing)?
            };
        let updated = Document {
            repository: transition.repository.clone(),
            seq,
            root,
            keep,
            live,
            missing,
            overlay,
            structural_missing,
            holes,
        };
        if is_git {
            // The kept refs of the old roots stay until the next collection.
            self.settle(Some(&updated), false)?;
        }
        state::save(&directory, &updated)?;
        Ok(Applied {
            activated: updated.live == Some(transition.result.root),
            missing: updated.missing,
        })
    }

    /// Refuse `result`, the next root or live root of `repository`, when it is a view of
    /// the same upstream as the root or the live root of another
    /// subscribed repository and would serve one of its suites, or the
    /// same upstream in full (decision 38, protocol §6.3). A root not
    /// delivered yet, or of `snapshot/1`, names no upstream but its own.
    fn check_overlap(&self, repository: &str, result: &Hash) -> Result<(), Error> {
        let Some(incoming) = self.read_root(result)? else {
            return Ok(());
        };
        let directory = self.root.join(STATE_DIR);
        for other in state::repositories(&directory)? {
            if other == repository {
                continue;
            }
            let Some(document) = state::load(&directory, &other)? else {
                continue;
            };
            let mut roots: Vec<Hash> = document.root.into_iter().chain(document.live).collect();
            roots.dedup();
            for root in roots {
                let Some(theirs) = self.read_root(&root)? else {
                    continue;
                };
                if let Some(suites) = incoming.shared_with(&theirs) {
                    return Err(Error::ViewOverlap {
                        repository: repository.to_string(),
                        other,
                        kind: incoming.kind.as_str().to_string(),
                        suites,
                    });
                }
            }
        }
        Ok(())
    }

    /// The root document `hash`, from the main store or staging; `None`
    /// when it is in neither or does not parse (activation checks it).
    pub(crate) fn read_root(&self, hash: &Hash) -> Result<Option<Root>, Error> {
        let bytes = match self.store.get(hash)? {
            Some(bytes) => Some(bytes),
            None => self.staging.read(hash)?,
        };
        Ok(bytes.and_then(|bytes| {
            std::str::from_utf8(&bytes)
                .ok()
                .and_then(|text| Root::from_cjson(text).ok())
        }))
    }

    /// Make `root` the live root of `repository` (protocol §7.2), with its
    /// overlay built first (protocol §7.3).
    ///
    /// The root must be one of the repository's kept roots. The state's
    /// sequence number and root do not change: activation only moves the
    /// live pointer, so a rollback is visible in [`Self::live_root`] while
    /// [`Self::state`] still reports the last applied transition.
    ///
    /// # Errors
    /// Returns an error if the repository has no state, if `root` is not
    /// kept, [`Error::ViewOverlap`] if it would serve what another
    /// repository serves (protocol §7.2), or if the state cannot be read or written.
    pub fn activate(&self, repository: &str, root: &Hash) -> Result<(), Error> {
        let mut document = state::load(&self.root.join(STATE_DIR), repository)?
            .ok_or_else(|| Error::UnknownRepository(repository.to_string()))?;
        if !document.keep.contains(root) {
            return Err(Error::NotKept { root: *root });
        }
        // Another repository may have taken a path this one dropped since.
        self.check_overlap(repository, root)?;
        // The overlay first, then the switch (protocol §7.3).
        document.overlay = self.overlay(Some(*root), &document.missing)?;
        document.live = Some(*root);
        self.settle(Some(&document), false)?;
        state::save(&self.root.join(STATE_DIR), &document)
    }

    /// The overlay of `live` for the missing set `missing`, built and
    /// stored; `None` when nothing is live or the source type has no
    /// filtered path.
    fn overlay(&self, live: Option<Hash>, missing: &[Hash]) -> Result<Option<Hash>, Error> {
        let Some(live) = live else {
            return Ok(None);
        };
        let missing: BTreeSet<Hash> = missing.iter().copied().collect();
        crate::overlay::build(&self.store, &live, &missing)
    }

    /// The live root of `repository`, or `None` when no root is live yet.
    ///
    /// # Errors
    /// Returns an error if the state document cannot be read.
    pub fn live_root(&self, repository: &str) -> Result<Option<Hash>, Error> {
        Ok(state::load(&self.root.join(STATE_DIR), repository)?.and_then(|document| document.live))
    }

    /// The state of `repository`, or `None` when it has no state yet.
    ///
    /// This is the protocol 4.1 view: the structural list is not part of
    /// it, use [`Self::structural_missing`] for that.
    ///
    /// # Errors
    /// Returns an error if the state document cannot be read or is corrupt.
    pub fn state(&self, repository: &str) -> Result<Option<RepoState>, Error> {
        Ok(state::load(&self.root.join(STATE_DIR), repository)?
            .map(super::state::Document::into_repo))
    }

    /// The holes each applied transition of `repository` left that are
    /// still missing, by their index in its `files` list (protocol §4.2.2):
    /// sorted by `seq` and `tid`; empty without a state document.
    ///
    /// # Errors
    /// Returns an error if the state document cannot be read or is corrupt.
    pub fn holes(&self, repository: &str) -> Result<Vec<state::HoleRecord>, Error> {
        Ok(
            state::load(&self.root.join(STATE_DIR), repository)?
                .map_or_else(Vec::new, |document| {
                    state::prune_holes(&document.holes, &document.missing)
                }),
        )
    }

    /// The structural blobs of `repository` that are not in the main store
    /// yet, sorted and unique; empty when the repository has no state
    /// document or none are recorded.
    ///
    /// # Errors
    /// Returns an error if the state document cannot be read or is corrupt.
    pub fn structural_missing(&self, repository: &str) -> Result<Vec<Hash>, Error> {
        state::structural_missing(&self.root.join(STATE_DIR), repository)
    }

    /// The ids of the repositories with a state, sorted.
    ///
    /// # Errors
    /// Returns an error if the state directory cannot be read or a state
    /// document cannot be parsed.
    pub fn repositories(&self) -> Result<Vec<String>, Error> {
        state::repositories(&self.root.join(STATE_DIR))
    }

    /// Record the structural blobs of `repository` that are not in the main
    /// store yet.
    ///
    /// The list replaces the current one and is stored sorted and unique;
    /// pass an empty slice once the structural blobs are present. Until it
    /// is empty, [`Self::apply`] advances the repository but does not make
    /// the result live, which is what keeps a broken snapshot from going
    /// live (protocol §6.3 step 4).
    ///
    /// A repository without a state document gets one at sequence `0`, so
    /// the list can be recorded before the first transition.
    ///
    /// # Errors
    /// Returns an error if the state document cannot be written.
    pub fn set_structural_missing(&self, repository: &str, hashes: &[Hash]) -> Result<(), Error> {
        let directory = self.root.join(STATE_DIR);
        let mut document = match state::load(&directory, repository)? {
            Some(document) => document,
            None => Document::from_repo(&RepoState::at_nothing(repository), &[]),
        };
        document.structural_missing = sorted_unique(hashes.iter().copied());
        state::save(&directory, &document)
    }

    /// Stage a whole transition in one write transaction: the blobs and
    /// the history it extends.
    ///
    /// The caller commits the transaction; dropping it without committing
    /// leaves neither the blobs nor the history visible.
    ///
    /// Each blob is streamed from its staged copy: a small one is staged
    /// in the transaction, a large one is written to `objects/` before the
    /// commit (as `WriteTxn::insert_reader` does), where it stays
    /// unreferenced until the history lands.
    fn stage_transition(&self, blobs: &[Hash], history: &History) -> Result<WriteTxn<'_>, Error> {
        let mut txn = self.store.begin_write()?;
        for hash in blobs {
            let Some(blob) = self.staging.open_blob(hash)? else {
                return Err(Error::NotStaged(*hash));
            };
            txn.insert_reader(hash, blob.len(), blob)?;
        }
        txn.put_snapshots(history)?;
        Ok(txn)
    }
}

/// The staged files of the transition and the hashes that are in neither
/// staging nor the main store (the holes).
///
/// A file that is already in the main store is present: committing it
/// again would be a no-op and calling it a hole would put a blob the
/// site holds into the missing set.
/// The hole records of `document` with those `transition` left added:
/// each hole by its index in the transition's `files` list, under its
/// `tid` (protocol §4.2.2). Records are pruned to the missing set when the
/// document is saved.
fn hole_records(
    document: &Document,
    transition: &Transition,
    holes: &[Hash],
) -> Result<Vec<state::HoleRecord>, Error> {
    let mut records = document.holes.clone();
    // A carry applied alone is a late copy of part of a transition the
    // site already recorded; the online history knows no carry's `tid`.
    if holes.is_empty() || transition.is_carry() {
        return Ok(records);
    }
    let tid = transition
        .tid()
        .map_err(|error| Error::InvalidTransition(error.to_string()))?;
    let holes: BTreeSet<&Hash> = holes.iter().collect();
    records.push(state::HoleRecord {
        seq: transition.result.seq,
        tid,
        files: (0_u64..)
            .zip(&transition.files)
            .filter(|(_, file)| holes.contains(&file.sha256))
            .map(|(index, file)| (index, file.sha256))
            .collect(),
    });
    Ok(records)
}

fn staged_files(
    store: &Store,
    staging: &Staging,
    transition: &Transition,
) -> Result<(Vec<Hash>, Vec<Hash>), Error> {
    let mut blobs: Vec<Hash> = Vec::new();
    let mut holes: Vec<Hash> = Vec::new();
    for file in &transition.files {
        // A bundle is not a blob of the snapshot: `receive_git` takes it.
        if file.kind == FileKind::Git {
            continue;
        }
        if staging.contains(&file.sha256)? {
            blobs.push(file.sha256);
        } else if !store.contains(&file.sha256)? {
            holes.push(file.sha256);
        }
    }
    blobs.sort_unstable();
    blobs.dedup();
    holes.sort_unstable();
    holes.dedup();
    Ok((blobs, holes))
}

/// Whether the repository is at one of the transition's bases: the same
/// sequence number and root for a `Some` base. A `null` base, a full
/// transition such as a seed, matches any state: it carries everything its
/// result needs, so it starts a new site and catches up one that fell
/// behind (protocol §5.6, §6.3). The caller has already refused a result
/// that is not above the current sequence, so it never rolls back.
fn matches(document: &Document, bases: &[Option<Base>]) -> bool {
    bases.iter().any(|base| match base {
        Some(base) => document.seq == base.seq && document.root == Some(base.root),
        None => true,
    })
}

/// The roots of the transition's bases, sorted and unique, without a
/// `null` base.
fn base_roots(bases: &[Option<Base>]) -> Vec<Hash> {
    let mut roots: Vec<Hash> = bases.iter().flatten().map(|base| base.root).collect();
    roots.sort_unstable();
    roots.dedup();
    roots
}

/// Record `snapshot` in the history: a snapshot after the latest one, or
/// one that is already there with the same root. A site's history may
/// skip numbers, since a skipped release or a seed never brings them
/// (protocol §5.6).
fn record(history: &mut History, snapshot: Snapshot) -> Result<(), Error> {
    match history.snapshot_of(snapshot.seq) {
        Some(existing) if existing.root == snapshot.root => Ok(()),
        Some(_) => Err(Error::SeqMismatch {
            seq: snapshot.seq,
            root: snapshot.root,
        }),
        None => {
            let latest = history.latest().map_or(0, |latest| latest.seq);
            if snapshot.seq <= latest {
                return Err(Error::SeqMismatch {
                    seq: snapshot.seq,
                    root: snapshot.root,
                });
            }
            history
                .push_snapshot(snapshot)
                .map_err(|error| Error::History(error.to_string()))
        }
    }
}

/// The result of an ignored transition: the current state, unchanged.
fn ignored(document: &Document, result: &Base) -> Applied {
    Applied {
        activated: document.live == Some(result.root),
        missing: document.missing.clone(),
    }
}

/// The hashes, sorted and without duplicates.
fn sorted_unique(hashes: impl IntoIterator<Item = Hash>) -> Vec<Hash> {
    let mut set = BTreeSet::new();
    set.extend(hashes);
    set.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use agm_core::history::{History, Snapshot};
    use agm_core::store::Hash;
    use agm_core::volume::{Base, File, FileKind, Totals, Transition, Volume};

    use super::ImportStore;
    use crate::RepoState;
    use crate::error::Error;

    const CREATED: &str = "2026-12-08T19:47:50Z";
    const BUNDLE: &str = "20261208T1947Z-3f2a9c1e";

    fn hash(byte: u8) -> Hash {
        Hash::from_bytes([byte; 32])
    }

    fn file(path: &str, hash: Hash, size: u64) -> File {
        File {
            kind: FileKind::Blob,
            path: path.to_string(),
            sha256: hash,
            size,
            repo: None,
            prerequisites: Vec::new(),
            tips: Vec::new(),
        }
    }

    fn transition_with(
        repository: &str,
        bases: Vec<Option<Base>>,
        result: Base,
        keep: Vec<Hash>,
        files: Vec<File>,
    ) -> Transition {
        Transition {
            repository: repository.to_string(),
            bases,
            result,
            keep,
            needs: Vec::new(),
            files,
        }
    }

    fn volume(transitions: &[Transition]) -> Volume {
        Volume {
            bundle: BUNDLE.to_string(),
            volume: 1,
            volumes: 1,
            created: CREATED.to_string(),
            transitions: transitions.to_vec(),
            meta: Vec::new(),
            archives: Vec::new(),
            trust: Vec::new(),
            totals: Totals { blobs: 0, bytes: 0 },
        }
    }

    struct Fixture {
        // The store closes before its directory is removed.
        store: ImportStore,
        root: agm_testutil::TestDir,
    }

    impl Fixture {
        fn open(test: &str) -> Self {
            // A prefix of its own: `state::tests::temp_dir` uses
            // `agm-import-state-<name>-<pid>`, which would otherwise
            // collide with the tag `state-<name>` here.
            let root = agm_testutil::TestDir::new(&format!("import-fixture-{test}"));
            let store = ImportStore::open(&root).expect("open the import store");
            Self { store, root }
        }
    }

    fn size_of(bytes: &[u8]) -> u64 {
        u64::try_from(bytes.len()).expect("fits in a u64")
    }

    #[test]
    fn pruning_drops_old_volumes_and_unlisted_blobs() {
        let fixture = Fixture::open("prune");
        let store = &fixture.store;
        let (listed, applied) = (b"listed".as_slice(), b"applied".as_slice());
        for bytes in [listed, applied] {
            store.stage_blob(&Hash::of(bytes), bytes).unwrap();
        }
        let waiting = transition_with(
            "waiting",
            vec![Some(Base {
                seq: 4,
                root: hash(4),
            })],
            Base {
                seq: 5,
                root: hash(5),
            },
            vec![hash(5), hash(4)],
            vec![file("files/aa/listed", Hash::of(listed), size_of(listed))],
        );
        let staged = volume(&[waiting]);
        store
            .stage_volume(&staged, staged.to_cjson().unwrap().as_bytes())
            .unwrap();
        let now = jiff::Timestamp::now();
        let retention = jiff::SignedDuration::from_hours(90 * 24);

        // The waiting volume stays with its file; the copy no staged
        // volume lists goes.
        let pruned = store.prune_staging(now, retention).unwrap();
        assert_eq!((pruned.volumes, pruned.blobs), (0, 1));
        assert_eq!(store.staged_count().unwrap(), 1);
        assert!(store.staged(&Hash::of(listed)));
        assert!(!store.staged(&Hash::of(applied)));
        assert_eq!(store.staged_volumes().unwrap().len(), 1);

        // Past the retention, the volume and its file go too.
        let later = now + jiff::SignedDuration::from_hours(91 * 24);
        let pruned = store.prune_staging(later, retention).unwrap();
        assert_eq!((pruned.volumes, pruned.blobs), (1, 1));
        assert_eq!(store.staged_count().unwrap(), 0);
        assert!(!store.staged(&Hash::of(listed)));
        assert_eq!(store.staged_volumes().unwrap(), Vec::new());
    }

    #[test]
    fn gc_keeps_what_a_staged_transition_reaches() {
        use agm_core::root::{Kind, Root};
        use agm_core::tree::{self, Entry};

        let fixture = Fixture::open("gc-pending");
        let store = &fixture.store;
        let leaf = b"a file of a waiting volume";
        let leaf_hash = Hash::of(leaf);
        store.store().insert(&leaf_hash, leaf).unwrap();
        let tree = tree::write_node(
            store.store(),
            vec![Entry::file("file", leaf_hash, size_of(leaf))],
        )
        .unwrap();
        let root = Root {
            repository: "waiting".to_string(),
            kind: Kind::Http,
            seq: 1,
            created: CREATED.to_string(),
            upstream_point: "index".to_string(),
            parent: None,
            tree,
            files: 1,
            bytes: size_of(leaf),
            view: None,
        };
        let text = root.to_cjson().unwrap();
        let root_hash = Hash::of(text.as_bytes());
        store.store().insert(&root_hash, text.as_bytes()).unwrap();
        let stray = Hash::of(b"stray");
        store.store().insert(&stray, b"stray").unwrap();
        // A seed for a repository the site is not subscribed to yet, and
        // a transition from a base the site does not have: both wait. The
        // second keeps roots that are absent here.
        let seed = transition_with(
            "waiting",
            vec![None],
            Base {
                seq: 1,
                root: root_hash,
            },
            vec![root_hash],
            Vec::new(),
        );
        let other = transition_with(
            "other",
            vec![Some(Base {
                seq: 4,
                root: hash(4),
            })],
            Base {
                seq: 5,
                root: hash(5),
            },
            vec![hash(5), hash(4)],
            Vec::new(),
        );
        let staged = volume(&[seed, other]);
        store
            .stage_volume(&staged, staged.to_cjson().unwrap().as_bytes())
            .unwrap();

        // The roots `hash(4)` and `hash(5)` are absent, which is not
        // damage: the volume that brings them may still come.
        let report = store.gc().unwrap();
        assert!(!report.damaged, "{report:?}");
        for kept in [root_hash, tree, leaf_hash] {
            assert!(store.store().contains(&kept).unwrap());
        }
        assert!(!store.store().contains(&stray).unwrap());
    }

    #[test]
    fn open_creates_the_layout() {
        let root = agm_testutil::TestDir::new("import-layout");
        {
            let store = ImportStore::open(&root).expect("open");
            assert!(root.join("store").is_dir());
            // Where the database itself lives is the backend's business: a
            // file for redb, a directory for fjall.
            assert!(
                root.join("store")
                    .join(agm_core::store::BACKEND_MARKER)
                    .is_file()
            );
            assert!(root.join("staging").join("blobs").is_dir());
            assert!(root.join("state").is_dir());
            assert_eq!(
                store.repositories().expect("repositories"),
                Vec::<String>::new()
            );
        }
        // Reopening an existing root keeps it and its contents.
        let reopened = ImportStore::open(&root).expect("reopen");
        assert_eq!(reopened.store().list().expect("list"), Vec::new());
    }

    #[test]
    fn staged_blobs_commit_together_or_not_at_all() {
        let fixture = Fixture::open("stage-commit-all");
        let blobs: Vec<Vec<u8>> = (0..3u8).map(|i| vec![i; 10 + usize::from(i)]).collect();
        let hashes: Vec<Hash> = blobs.iter().map(|bytes| Hash::of(bytes)).collect();
        for (hash, bytes) in hashes.iter().zip(&blobs) {
            fixture.store.stage_blob(hash, bytes).expect("stage");
        }
        // One of them not staged: nothing is committed, all stay staged.
        let mut with_missing = hashes.clone();
        with_missing.push(Hash::of(b"never staged"));
        assert!(matches!(
            fixture.store.commit_staged_all(&with_missing),
            Err(Error::NotStaged(_))
        ));
        for hash in &hashes {
            assert!(fixture.store.staged(hash));
            assert!(!fixture.store.store().contains(hash).expect("contains"));
        }
        fixture.store.commit_staged_all(&hashes).expect("commit");
        for hash in &hashes {
            assert!(!fixture.store.staged(hash));
            assert!(fixture.store.store().contains(hash).expect("contains"));
        }
    }

    #[test]
    fn stage_commit_and_read_back() {
        let fixture = Fixture::open("stage-commit");
        let bytes = b"payload of a transition";
        let hash = Hash::of(bytes);
        assert!(!fixture.store.staged(&hash));
        fixture.store.stage_blob(&hash, bytes).expect("stage");
        assert!(fixture.store.staged(&hash));
        assert_eq!(
            fixture
                .store
                .read_staged(&hash)
                .expect("read staged")
                .expect("staged"),
            bytes
        );
        assert!(!fixture.store.store().contains(&hash).expect("contains"));
        fixture.store.commit_staged(&hash).expect("commit");
        assert!(!fixture.store.staged(&hash));
        assert!(fixture.store.store().contains(&hash).expect("contains"));
        assert_eq!(
            fixture.store.store().get(&hash).expect("get").as_deref(),
            Some(&bytes[..])
        );
        // A blob that is not staged cannot be committed.
        let missing = Hash::of(b"never staged");
        assert!(matches!(
            fixture.store.commit_staged(&missing),
            Err(Error::NotStaged(staged)) if staged == missing
        ));
        // A hash that does not match the bytes is refused.
        assert!(fixture.store.stage_blob(&hash, b"other").is_err());
    }

    #[test]
    fn drop_pending_counts_and_clears_staging() {
        let fixture = Fixture::open("drop-pending");
        for byte in 0..3u8 {
            let bytes = format!("blob {byte}").into_bytes();
            let hash = Hash::of(&bytes);
            fixture.store.stage_blob(&hash, &bytes).expect("stage");
        }
        assert_eq!(fixture.store.drop_pending().expect("drop"), 3);
        for byte in 0..3u8 {
            let hash = Hash::of(format!("blob {byte}").as_bytes());
            assert!(!fixture.store.staged(&hash));
        }
        // The staging area is usable again.
        let bytes = b"after";
        let hash = Hash::of(bytes);
        fixture.store.stage_blob(&hash, bytes).expect("stage again");
        assert!(fixture.store.staged(&hash));
        assert_eq!(fixture.store.drop_pending().expect("drop again"), 1);
        assert_eq!(
            fixture.store.repositories().expect("repositories"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_seed_applies_and_sets_seq_root_and_live() {
        let fixture = Fixture::open("seed");
        let root = hash(0x11);
        let payload = b"seed payload";
        let payload_hash = Hash::of(payload);
        let transition = transition_with(
            "crates-top5000",
            vec![None],
            Base { seq: 1, root },
            vec![root],
            vec![file("files/aa/bb-seed.bin", payload_hash, size_of(payload))],
        );
        fixture
            .store
            .stage_blob(&payload_hash, payload)
            .expect("stage");
        let applied = fixture
            .store
            .apply(&volume(std::slice::from_ref(&transition)), &transition)
            .expect("apply");
        assert!(applied.activated);
        assert_eq!(applied.missing, Vec::new());
        let state = fixture
            .store
            .state("crates-top5000")
            .expect("state")
            .expect("some state");
        assert_eq!(state.repository, "crates-top5000");
        assert_eq!(state.seq, 1);
        assert_eq!(state.root, Some(root));
        assert_eq!(state.live, Some(root));
        assert_eq!(state.keep, vec![root]);
        assert_eq!(state.missing, Vec::new());
        assert_eq!(
            fixture
                .store
                .structural_missing("crates-top5000")
                .expect("structural"),
            Vec::new()
        );
        assert!(
            fixture
                .store
                .store()
                .contains(&payload_hash)
                .expect("contains")
        );
        let history = fixture
            .store
            .store()
            .history("crates-top5000")
            .expect("history")
            .expect("history");
        assert_eq!(history.snapshots.len(), 1);
        assert_eq!(history.latest().map(|snapshot| snapshot.root), Some(root));
        assert_eq!(history.latest().map(|snapshot| snapshot.seq), Some(1));
    }

    #[test]
    fn a_second_transition_applies_on_top() {
        let fixture = Fixture::open("second");
        let first = hash(0x11);
        let second = hash(0x22);
        let first_payload = b"first payload";
        let first_hash = Hash::of(first_payload);
        let second_payload = b"second payload";
        let second_hash = Hash::of(second_payload);

        let seed = transition_with(
            "debian-bookworm",
            vec![None],
            Base {
                seq: 1,
                root: first,
            },
            vec![first],
            vec![file(
                "files/aa/bb-first.bin",
                first_hash,
                size_of(first_payload),
            )],
        );
        fixture
            .store
            .stage_blob(&first_hash, first_payload)
            .expect("stage first");
        fixture
            .store
            .apply(&volume(std::slice::from_ref(&seed)), &seed)
            .expect("apply seed");

        let update = transition_with(
            "debian-bookworm",
            vec![Some(Base {
                seq: 1,
                root: first,
            })],
            Base {
                seq: 2,
                root: second,
            },
            vec![first, second],
            vec![file(
                "files/cc/dd-second.bin",
                second_hash,
                size_of(second_payload),
            )],
        );
        fixture
            .store
            .stage_blob(&second_hash, second_payload)
            .expect("stage second");
        let applied = fixture
            .store
            .apply(&volume(std::slice::from_ref(&update)), &update)
            .expect("apply update");
        assert!(applied.activated);
        assert_eq!(applied.missing, Vec::new());

        let state = fixture
            .store
            .state("debian-bookworm")
            .expect("state")
            .expect("some state");
        assert_eq!(state.seq, 2);
        assert_eq!(state.root, Some(second));
        assert_eq!(state.live, Some(second));
        assert_eq!(state.keep, vec![first, second]);
        assert!(
            fixture
                .store
                .store()
                .contains(&second_hash)
                .expect("contains")
        );
        let history = fixture
            .store
            .store()
            .history("debian-bookworm")
            .expect("history")
            .expect("history");
        assert_eq!(history.snapshots.len(), 2);
        assert_eq!(history.snapshots[0].root, first);
        assert_eq!(history.snapshots[1].root, second);
    }

    #[test]
    fn a_wrong_base_is_refused_and_changes_nothing() {
        let fixture = Fixture::open("wrong-base");
        let first = hash(0x11);
        let other = hash(0x99);
        let result = hash(0x33);
        let payload = b"payload that must not be committed";
        let payload_hash = Hash::of(payload);
        let seed = transition_with(
            "git-rust",
            vec![None],
            Base {
                seq: 1,
                root: first,
            },
            vec![first],
            Vec::new(),
        );
        fixture
            .store
            .apply(&volume(std::slice::from_ref(&seed)), &seed)
            .expect("apply seed");

        let stale = transition_with(
            "git-rust",
            vec![Some(Base {
                seq: 1,
                root: other,
            })],
            Base {
                seq: 2,
                root: result,
            },
            vec![other, result],
            vec![file(
                "files/ee/ff-stale.bin",
                payload_hash,
                size_of(payload),
            )],
        );
        fixture
            .store
            .stage_blob(&payload_hash, payload)
            .expect("stage stale");
        let before = fixture
            .store
            .state("git-rust")
            .expect("state")
            .expect("some state");
        let error = fixture
            .store
            .apply(&volume(std::slice::from_ref(&stale)), &stale)
            .expect_err("refused");
        assert!(
            matches!(&error, Error::WaitingForBase(bases) if bases.len() == 1 && bases[0] == other)
        );
        let after = fixture
            .store
            .state("git-rust")
            .expect("state")
            .expect("some state");
        assert_eq!(before, after);
        assert!(
            !fixture
                .store
                .store()
                .contains(&payload_hash)
                .expect("contains")
        );
        // The volume and the transition are untouched.
        assert_eq!(stale.result.seq, 2);
        assert_eq!(stale.keep, vec![other, result]);
    }

    #[test]
    fn an_unsubscribed_repository_is_refused() {
        let fixture = Fixture::open("unsubscribed");
        let root = hash(0x51);
        let transition = transition_with(
            "git-rust",
            vec![Some(Base { seq: 1, root })],
            Base {
                seq: 2,
                root: hash(0x52),
            },
            vec![root, hash(0x52)],
            Vec::new(),
        );
        let error = fixture
            .store
            .apply(&volume(std::slice::from_ref(&transition)), &transition)
            .expect_err("refused");
        assert!(matches!(error, Error::WaitingForBase(_)));
        assert!(fixture.store.state("git-rust").expect("state").is_none());
        assert!(fixture.store.live_root("git-rust").expect("live").is_none());
        // A seed is what starts a repository, so it is accepted.
        let seed = transition_with(
            "git-rust",
            vec![None],
            Base { seq: 1, root },
            vec![root],
            Vec::new(),
        );
        fixture
            .store
            .apply(&volume(std::slice::from_ref(&seed)), &seed)
            .expect("seed");
        assert_eq!(
            fixture.store.live_root("git-rust").expect("live"),
            Some(root)
        );
    }

    /// A seed of `repository` to `root_text`, a root whose blob it carries.
    fn seed_of(repository: &str, root_text: &str, at: u8) -> (Transition, Hash) {
        let root = Hash::of(root_text.as_bytes());
        let transition = transition_with(
            repository,
            vec![None],
            Base { seq: 1, root },
            vec![root],
            vec![file(
                &format!("files/aa/bb-root{at}.bin"),
                root,
                size_of(root_text.as_bytes()),
            )],
        );
        (transition, root)
    }

    /// An empty directory node: its hash and bytes.
    fn empty_tree() -> (Hash, Vec<u8>) {
        let bytes = agm_core::tree::Node::Directory(Vec::new())
            .encode()
            .expect("a node");
        (Hash::of(&bytes), bytes)
    }

    /// A root of a view of `upstream`, with `suites` for apt.
    fn view_root(
        repository: &str,
        kind: agm_core::root::Kind,
        upstream: &str,
        suites: &[&str],
    ) -> String {
        agm_core::root::Root {
            repository: repository.to_string(),
            kind,
            seq: 1,
            created: CREATED.to_string(),
            upstream_point: "test".to_string(),
            parent: None,
            tree: empty_tree().0,
            files: 0,
            bytes: 0,
            view: Some(agm_core::root::View {
                upstream: upstream.to_string(),
                suites: suites.iter().map(ToString::to_string).collect(),
                repositories: Vec::new(),
            }),
        }
        .to_cjson()
        .expect("a root")
    }

    /// A rollback to a root whose suite another repository took since.
    #[test]
    fn activating_a_root_that_overlaps_another_repository_is_refused() {
        use agm_core::root::{Kind, Root};
        const TRIXIE: &str = "https://deb.debian.org/debian/dists/trixie";
        const BOOKWORM: &str = "https://deb.debian.org/debian/dists/bookworm";
        let fixture = Fixture::open("activate-views");
        let store = &fixture.store;
        let (tree, node) = empty_tree();
        store.store().insert(&tree, &node).unwrap();
        let apply = |transition: &Transition, text: &str| {
            let root = Hash::of(text.as_bytes());
            store.stage_blob(&root, text.as_bytes()).unwrap();
            store
                .apply(&volume(std::slice::from_ref(transition)), transition)
                .unwrap();
        };
        let both = view_root("debian", Kind::Apt, "debian", &[BOOKWORM, TRIXIE]);
        let (seed, old) = seed_of("debian", &both, 1);
        apply(&seed, &both);
        let mut next = Root::from_cjson(&both).unwrap();
        next.seq = 2;
        next.parent = Some(old);
        next.view.as_mut().unwrap().suites = vec![BOOKWORM.to_string()];
        let next = next.to_cjson().unwrap();
        let (mut release, new) = seed_of("debian", &next, 2);
        release.result.seq = 2;
        release.keep = vec![old, new];
        apply(&release, &next);
        // Nobody else serves trixie: back, and forth.
        store.activate("debian", &old).unwrap();
        store.activate("debian", &new).unwrap();

        let other = view_root("debian-13", Kind::Apt, "debian", &[TRIXIE]);
        apply(&seed_of("debian-13", &other, 3).0, &other);
        let before = store.state("debian").unwrap();
        let error = store.activate("debian", &old).unwrap_err();
        assert!(
            matches!(&error, Error::ViewOverlap { repository, other, suites, .. }
                if repository == "debian" && other == "debian-13" && suites == &[TRIXIE]),
            "{error}"
        );
        assert_eq!(store.state("debian").unwrap(), before);
        store.activate("debian", &new).unwrap();
        // Without the other one, the rollback works again.
        fs::remove_file(fixture.root.join("state/debian-13.json")).unwrap();
        store.activate("debian", &old).unwrap();
    }

    #[test]
    fn a_view_that_shares_a_suite_with_a_subscribed_view_is_refused() {
        use agm_core::root::Kind;
        const TRIXIE: &str = "https://deb.debian.org/debian/dists/trixie";
        const BOOKWORM: &str = "https://deb.debian.org/debian/dists/bookworm";
        let fixture = Fixture::open("views");
        let (tree, node) = empty_tree();
        fixture
            .store
            .store()
            .insert(&tree, &node)
            .expect("the tree");
        let apply = |repository: &str, text: &str, at: u8| {
            let (transition, root) = seed_of(repository, text, at);
            fixture
                .store
                .stage_blob(&root, text.as_bytes())
                .expect("stage");
            fixture
                .store
                .apply(&volume(std::slice::from_ref(&transition)), &transition)
        };
        apply(
            "debian-13",
            &view_root("debian-13", Kind::Apt, "debian", &[TRIXIE]),
            1,
        )
        .expect("the first view");
        // Another release of the same upstream: no suite in common.
        apply(
            "debian-12",
            &view_root("debian-12", Kind::Apt, "debian", &[BOOKWORM]),
            2,
        )
        .expect("debian-12 beside debian-13");
        // The same suite again, in another view: refused, naming both.
        let error = apply(
            "debian-13-dev",
            &view_root("debian-13-dev", Kind::Apt, "debian", &[TRIXIE]),
            3,
        )
        .expect_err("debian-13-dev beside debian-13");
        assert!(
            matches!(&error, Error::ViewOverlap { repository, other, suites, .. }
                if repository == "debian-13-dev" && other == "debian-13" && suites == &[TRIXIE]),
            "{error}"
        );
        assert!(error.to_string().starts_with("view-overlap: "), "{error}");
        assert!(
            fixture
                .store
                .state("debian-13-dev")
                .expect("state")
                .is_none()
        );
        // The same suite from another upstream: refused too, since the
        // site serves a suite at its URL, whoever downloaded it (B24).
        let error = apply(
            "mirror-13",
            &view_root("mirror-13", Kind::Apt, "mirror", &[TRIXIE]),
            4,
        )
        .expect_err("the same suite from another upstream");
        assert!(
            error
                .to_string()
                .contains(&format!("would both serve {TRIXIE};")),
            "{error}"
        );
        // Cargo serves one index host: one cargo repository per site,
        // whatever upstreams they name.
        apply(
            "crates-io",
            &view_root("crates-io", Kind::Cargo, "crates", &[]),
            5,
        )
        .expect("one cargo view");
        for (id, upstream, at) in [("crates-top", "crates", 6), ("crates-mirror", "mirror", 7)] {
            let error = apply(id, &view_root(id, Kind::Cargo, upstream, &[]), at)
                .expect_err("a second cargo repository");
            assert!(
                error.to_string().contains("serve the same cargo index;"),
                "{error}"
            );
        }
    }

    #[test]
    fn a_seed_catches_up_a_site_that_fell_behind() {
        // A site at #1 missed the releases that build on it; a later seed
        // (a full transition) brings it to #5. An older seed is ignored.
        let fixture = Fixture::open("seed-catch-up");
        let first = hash(0x61);
        let fifth = hash(0x65);
        let seed = |seq: u64, root: Hash| {
            transition_with(
                "pypi",
                vec![None],
                Base { seq, root },
                vec![root],
                Vec::new(),
            )
        };
        let one = seed(1, first);
        fixture
            .store
            .apply(&volume(std::slice::from_ref(&one)), &one)
            .expect("first seed");
        let five = seed(5, fifth);
        fixture
            .store
            .apply(&volume(std::slice::from_ref(&five)), &five)
            .expect("a later seed applies on top of #1");
        assert_eq!(fixture.store.live_root("pypi").expect("live"), Some(fifth));
        fixture
            .store
            .apply(&volume(std::slice::from_ref(&one)), &one)
            .expect("an older seed is ignored, not an error");
        assert_eq!(fixture.store.live_root("pypi").expect("live"), Some(fifth));
    }

    #[test]
    fn activation_moves_the_live_root_and_refuses_a_root_outside_keep() {
        let fixture = Fixture::open("activation");
        let first = hash(0x11);
        let second = hash(0x22);
        let seed = transition_with(
            "pypi",
            vec![None],
            Base {
                seq: 1,
                root: first,
            },
            vec![first],
            Vec::new(),
        );
        fixture
            .store
            .apply(&volume(std::slice::from_ref(&seed)), &seed)
            .expect("apply seed");
        let update = transition_with(
            "pypi",
            vec![Some(Base {
                seq: 1,
                root: first,
            })],
            Base {
                seq: 2,
                root: second,
            },
            vec![first, second],
            Vec::new(),
        );
        fixture
            .store
            .apply(&volume(std::slice::from_ref(&update)), &update)
            .expect("apply update");

        fixture
            .store
            .activate("pypi", &first)
            .expect("activate the older root");
        assert_eq!(fixture.store.live_root("pypi").expect("live"), Some(first));
        let state = fixture
            .store
            .state("pypi")
            .expect("state")
            .expect("some state");
        // Activation does not move seq or root.
        assert_eq!(state.seq, 2);
        assert_eq!(state.root, Some(second));
        assert_eq!(state.keep, vec![first, second]);

        let kept_outside = hash(0xee);
        let error = fixture
            .store
            .activate("pypi", &kept_outside)
            .expect_err("not kept");
        assert!(matches!(error, Error::NotKept { root } if root == kept_outside));
        assert_eq!(fixture.store.live_root("pypi").expect("live"), Some(first));

        // Activating a repository with no state is an error.
        assert!(matches!(
            fixture.store.activate("cargo", &first),
            Err(Error::UnknownRepository(_))
        ));
    }

    #[test]
    fn state_roundtrips_through_cjson_and_rejects_an_unknown_field() {
        let fixture = Fixture::open("state-roundtrip");
        let first = hash(0x11);
        let hole = hash(0x33);
        let seed = transition_with(
            "crates-top5000",
            vec![None],
            Base {
                seq: 1,
                root: first,
            },
            vec![first],
            vec![file("files/aa/bb-seed.bin", hole, 8)],
        );
        fixture
            .store
            .apply(&volume(std::slice::from_ref(&seed)), &seed)
            .expect("apply seed with a hole");

        let state = fixture
            .store
            .state("crates-top5000")
            .expect("state")
            .expect("some state");
        assert_eq!(state.seq, 1);
        assert_eq!(state.root, Some(first));
        assert_eq!(state.live, Some(first));
        assert_eq!(state.keep, vec![first]);
        assert_eq!(state.missing, vec![hole]);
        assert_eq!(
            fixture
                .store
                .structural_missing("crates-top5000")
                .expect("structural"),
            Vec::new()
        );

        let path = fixture.root.join("state").join("crates-top5000.json");
        let text = fs::read_to_string(&path).expect("read state");
        let parsed: RepoState = RepoState::from_cjson(&text).expect("parse");
        assert_eq!(parsed, state);
        // The sets are stored sorted and unique.
        let value: serde_json::Value = serde_json::from_str(&text).expect("json");
        for field in ["keep", "missing"] {
            let items = value.get(field).expect("field").as_array().expect("array");
            assert!(items.windows(2).all(|pair| {
                pair[0].as_str().expect("hash") <= pair[1].as_str().expect("hash")
            }));
        }

        // An unknown field is rejected, both directly and through the store.
        let broken = text.replace(
            r#""repository":"crates-top5000""#,
            r#""repository":"crates-top5000","extra":1"#,
        );
        assert!(RepoState::from_cjson(&broken).is_err());
        fs::write(&path, broken).expect("write broken");
        assert!(fixture.store.state("crates-top5000").is_err());
        fs::write(&path, text).expect("restore");
        assert_eq!(
            fixture
                .store
                .state("crates-top5000")
                .expect("state")
                .expect("some state"),
            state
        );

        // A document without the placeholder still parses.
        let without_placeholder = format!(
            "{{\"agm\":\"state/1\",\"keep\":[\"{first}\"],\"live\":null,\"missing\":[],\"repository\":\"r\",\"root\":\"{first}\",\"seq\":1}}"
        );
        let parsed: RepoState = RepoState::from_cjson(&without_placeholder).expect("parse");
        assert_eq!(parsed.keep, vec![first]);
    }

    #[test]
    fn a_structural_missing_root_is_not_live() {
        let fixture = Fixture::open("structural");
        let first = hash(0x11);
        let second = hash(0x22);
        let structural = hash(0x77);
        fixture
            .store
            .set_structural_missing("git-rust", &[structural])
            .expect("record structural");

        let seed = transition_with(
            "git-rust",
            vec![None],
            Base {
                seq: 1,
                root: first,
            },
            vec![first],
            Vec::new(),
        );
        let applied = fixture
            .store
            .apply(&volume(std::slice::from_ref(&seed)), &seed)
            .expect("apply seed");
        assert!(!applied.activated);
        assert_eq!(applied.missing, Vec::new());
        let state = fixture
            .store
            .state("git-rust")
            .expect("state")
            .expect("some state");
        assert_eq!(state.seq, 1);
        assert_eq!(state.root, Some(first));
        assert_eq!(state.live, None, "a structural hole holds the root back");
        assert_eq!(state.keep, vec![first]);
        assert_eq!(
            fixture
                .store
                .structural_missing("git-rust")
                .expect("structural"),
            vec![structural]
        );

        // Once the structural blob is present, the root can be activated.
        fixture
            .store
            .set_structural_missing("git-rust", &[])
            .expect("clear structural");
        fixture
            .store
            .activate("git-rust", &first)
            .expect("activate");
        assert_eq!(
            fixture.store.live_root("git-rust").expect("live"),
            Some(first)
        );

        let update = transition_with(
            "git-rust",
            vec![Some(Base {
                seq: 1,
                root: first,
            })],
            Base {
                seq: 2,
                root: second,
            },
            vec![first, second],
            Vec::new(),
        );
        let applied = fixture
            .store
            .apply(&volume(std::slice::from_ref(&update)), &update)
            .expect("apply update");
        assert!(applied.activated);
        assert_eq!(
            fixture.store.live_root("git-rust").expect("live"),
            Some(second)
        );
    }

    #[test]
    fn a_replay_fills_a_hole_without_rolling_back() {
        let fixture = Fixture::open("replay");
        let first = hash(0x11);
        let payload = b"late payload";
        // The hole is the payload's real hash: a late copy must match it.
        let hole = Hash::of(payload);
        let seed = transition_with(
            "crates-top5000",
            vec![None],
            Base {
                seq: 1,
                root: first,
            },
            vec![first],
            vec![file("files/aa/bb-seed.bin", hole, size_of(payload))],
        );
        fixture
            .store
            .apply(&volume(std::slice::from_ref(&seed)), &seed)
            .expect("apply seed with a hole");
        let state = fixture
            .store
            .state("crates-top5000")
            .expect("state")
            .expect("some state");
        assert_eq!(state.missing, vec![hole]);
        assert_eq!(
            fixture.store.live_root("crates-top5000").expect("live"),
            Some(first)
        );

        // The late copy arrives: applying the same transition again delivers
        // it and drops the hole, without a new snapshot or a moved seq/root.
        fixture
            .store
            .stage_blob(&hole, payload)
            .expect("stage late");
        let applied = fixture
            .store
            .apply(&volume(std::slice::from_ref(&seed)), &seed)
            .expect("replay");
        assert!(applied.activated);
        assert_eq!(applied.missing, Vec::new());
        let state = fixture
            .store
            .state("crates-top5000")
            .expect("state")
            .expect("some state");
        assert_eq!(state.seq, 1);
        assert_eq!(state.root, Some(first));
        assert_eq!(state.keep, vec![first]);
        assert_eq!(state.missing, Vec::new());
        assert!(fixture.store.store().contains(&hole).expect("contains"));
        let history = fixture
            .store
            .store()
            .history("crates-top5000")
            .expect("history")
            .expect("history");
        assert_eq!(history.snapshots.len(), 1);
    }

    #[test]
    fn a_blob_already_in_the_store_is_not_a_hole() {
        let fixture = Fixture::open("stored");
        let root = hash(0x11);
        let payload = b"already stored";
        let payload_hash = Hash::of(payload);
        fixture
            .store
            .stage_blob(&payload_hash, payload)
            .expect("stage");
        fixture.store.commit_staged(&payload_hash).expect("commit");
        let transition = transition_with(
            "crates-top5000",
            vec![None],
            Base { seq: 1, root },
            vec![root],
            vec![file("files/aa/bb.bin", payload_hash, size_of(payload))],
        );
        let applied = fixture
            .store
            .apply(&volume(std::slice::from_ref(&transition)), &transition)
            .expect("apply");
        assert!(applied.activated);
        assert_eq!(applied.missing, Vec::new());
        let state = fixture
            .store
            .state("crates-top5000")
            .expect("state")
            .expect("some state");
        assert_eq!(state.missing, Vec::new());
    }

    #[test]
    fn blobs_and_the_history_share_one_transaction() {
        let fixture = Fixture::open("atomic");
        let payload = b"atomic payload";
        let payload_hash = Hash::of(payload);
        let root = hash(0x31);
        let mut history = History::new("crates-top5000");
        history
            .push_snapshot(Snapshot {
                seq: 1,
                root,
                created: CREATED.to_string(),
            })
            .expect("push snapshot");
        fixture
            .store
            .stage_blob(&payload_hash, payload)
            .expect("stage the blob");
        let blobs = vec![payload_hash];

        // Dropping the transaction without committing leaves neither the
        // blob nor the history visible.
        {
            let txn = fixture
                .store
                .stage_transition(&blobs, &history)
                .expect("stage the transaction");
            drop(txn);
        }
        assert!(
            !fixture
                .store
                .store()
                .contains(&payload_hash)
                .expect("contains"),
            "the blob became visible without a commit"
        );
        assert!(
            fixture
                .store
                .store()
                .history("crates-top5000")
                .expect("history")
                .is_none(),
            "the history became visible without a commit"
        );

        // Committed, both land together.
        fixture
            .store
            .stage_transition(&blobs, &history)
            .expect("stage again")
            .commit()
            .expect("commit");
        assert!(
            fixture
                .store
                .store()
                .contains(&payload_hash)
                .expect("contains")
        );
        assert_eq!(
            fixture
                .store
                .store()
                .history("crates-top5000")
                .expect("history")
                .expect("history")
                .snapshots
                .len(),
            1
        );
    }
}
