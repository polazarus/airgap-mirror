//! The `agm backup` command: a consistent copy of the offline store
//! (DESIGN §11.3).
//!
//! [`ImportStore`] keeps a `redb` database in `store/store.redb`, the large
//! blobs in `store/objects/`, one state document per repository in
//! `state/`, and its staging area in `staging/`. A backup copies the
//! database, the object files, the bare git repositories in `git/` and the
//! state documents; staging holds only
//! uncommitted blobs that a re-import can stage again, so it is left out
//! (protocol §6.2).
//!
//! The copy is built in `<to>.tmp/` and renamed to `<to>` only after it
//! opens and passes [`ImportStore::verify`], so a failed backup never leaves
//! a directory that looks complete. The source store is not locked: it must
//! not be written during the copy. A `redb` file copied mid-transaction is
//! still consistent because redb commits atomically.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use agm_core::store::{DB_FILE, OBJECTS_DIR};
use agm_import::ImportStore;
use agm_import::git::GIT_DIR;
use agm_import::import::{STATE_DIR, STORE_DIR};

/// What one backup did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// How many blobs the copy holds.
    pub blobs: u64,
    /// How many bytes those blobs occupy.
    pub bytes: u64,
    /// How many repositories the copy has state for.
    pub repositories: u64,
}

impl Report {
    /// The summary line: `backup: <n> blobs, <b> bytes, <r> repositories`.
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "backup: {} blobs, {} bytes, {} repositories",
            self.blobs, self.bytes, self.repositories
        )
    }
}

/// Copy the offline store in `store_dir` to `to_dir`.
///
/// `to_dir` must not exist or must be empty. The copy is built in
/// `<to_dir>.tmp/`, opened with [`ImportStore::open`] and checked with
/// [`ImportStore::verify`], and only then renamed into place.
///
/// The source store must not be written during the copy: this command does
/// not lock it. A `redb` file copied mid-transaction is still consistent
/// because redb commits atomically.
///
/// # Errors
/// Returns [`Error::Problems`](crate::Error::Problems) when the source is not an offline store,
/// when the destination is not an empty directory, when a file cannot be
/// copied, when the copy cannot be opened, or when verification of the copy
/// finds problems.
pub fn run(store_dir: &Path, to_dir: &Path) -> Result<Report, crate::Error> {
    run_text(store_dir, to_dir).map_err(crate::Error::Problems)
}

/// [`run`], its errors as text.
fn run_text(store_dir: &Path, to_dir: &Path) -> Result<Report, Vec<String>> {
    // A store of another backend is not one file that commits atomically,
    // so it cannot be copied live (R34).
    let backend = store_backend(store_dir);
    if backend != "redb" {
        return Err(vec![format!(
            "this store uses the {backend} backend, whose live copy is not implemented: it \
             needs a snapshot or paused writes. Stop agm and copy {} instead",
            store_dir.join(STORE_DIR).display()
        )]);
    }
    let redb = store_dir.join(STORE_DIR).join(DB_FILE);
    if !redb.is_file() {
        return Err(vec![format!(
            "{} is not an offline store: {} is missing",
            store_dir.display(),
            redb.display()
        )]);
    }
    check_destination(to_dir)?;
    let temporary = temporary_directory(to_dir)?;
    // A temporary directory left by an earlier run is not a destination the
    // operator asked to keep.
    if temporary.exists()
        && let Err(error) = fs::remove_dir_all(&temporary)
    {
        return Err(vec![format!("removing {}: {error}", temporary.display())]);
    }
    match copy_and_verify(store_dir, &temporary, to_dir) {
        Ok(report) => Ok(report),
        Err(lines) => {
            let _ = fs::remove_dir_all(&temporary);
            Err(lines)
        }
    }
}

/// Refuse a destination that is not an absent or empty directory, before
/// anything is written.
/// The backend that wrote the store in `store_dir`, from its marker file.
///
/// A store made before backends were recorded is redb's.
fn store_backend(store_dir: &Path) -> String {
    std::fs::read_to_string(
        store_dir
            .join(STORE_DIR)
            .join(agm_core::store::BACKEND_MARKER),
    )
    .map_or_else(|_| "redb".to_string(), |text| text.trim().to_string())
}

fn check_destination(to_dir: &Path) -> Result<(), Vec<String>> {
    match fs::symlink_metadata(to_dir) {
        Ok(metadata) => {
            if !metadata.is_dir() {
                return Err(vec![format!(
                    "refusing to back up into {}: it is not a directory",
                    to_dir.display()
                )]);
            }
            let mut entries = fs::read_dir(to_dir)
                .map_err(|error| vec![format!("reading {}: {error}", to_dir.display())])?;
            if entries.next().is_some() {
                return Err(vec![format!(
                    "refusing to back up into {}: the directory is not empty",
                    to_dir.display()
                )]);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(vec![format!("reading {}: {error}", to_dir.display())]);
        }
    }
    Ok(())
}

/// The directory the copy is built in, `<to_dir>.tmp`.
fn temporary_directory(to_dir: &Path) -> Result<PathBuf, Vec<String>> {
    let name = to_dir.file_name().ok_or_else(|| {
        vec![format!(
            "{} has no name to build a temporary directory from",
            to_dir.display()
        )]
    })?;
    let mut temporary = name.to_os_string();
    temporary.push(".tmp");
    Ok(to_dir.with_file_name(temporary))
}

/// Copy the store and the state documents into `target`, check the copy,
/// and swap it into `to_dir`.
fn copy_and_verify(store_dir: &Path, target: &Path, to_dir: &Path) -> Result<Report, Vec<String>> {
    let store_source = store_dir.join(STORE_DIR);
    let store_target = target.join(STORE_DIR);
    fs::create_dir_all(&store_target)
        .map_err(|error| vec![format!("creating {}: {error}", store_target.display())])?;
    copy_file(&store_source.join(DB_FILE), &store_target.join(DB_FILE))?;
    copy_tree(
        &store_source.join(OBJECTS_DIR),
        &store_target.join(OBJECTS_DIR),
    )?;

    let git_source = store_dir.join(GIT_DIR);
    if git_source.is_dir() {
        copy_tree(&git_source, &target.join(GIT_DIR))?;
    }

    let state_source = store_dir.join(STATE_DIR);
    let state_target = target.join(STATE_DIR);
    fs::create_dir_all(&state_target)
        .map_err(|error| vec![format!("creating {}: {error}", state_target.display())])?;
    if state_source.is_dir() {
        let entries = fs::read_dir(&state_source)
            .map_err(|error| vec![format!("reading {}: {error}", state_source.display())])?;
        for entry in entries {
            let entry = entry
                .map_err(|error| vec![format!("reading {}: {error}", state_source.display())])?;
            let kind = entry
                .file_type()
                .map_err(|error| vec![format!("reading {}: {error}", entry.path().display())])?;
            if kind.is_file() {
                copy_file(&entry.path(), &state_target.join(entry.file_name()))?;
            }
        }
    }

    let store =
        ImportStore::open(target).map_err(|error| vec![format!("opening the copy: {error}")])?;
    let verified = store
        .verify()
        .map_err(|error| vec![format!("verifying the copy: {error}")])?;
    if !verified.ok() {
        // The database and its files are closed before returning.
        drop(store);
        return Err(verified.problems);
    }
    let totals = blob_totals(&store);
    // The database and its files are closed before the rename.
    drop(store);
    let (blobs, bytes) = totals?;
    replace_destination(target, to_dir)?;
    Ok(Report {
        blobs,
        bytes,
        repositories: u64::try_from(verified.repositories).unwrap_or(u64::MAX),
    })
}

/// The blobs of the copy and the bytes they occupy.
fn blob_totals(store: &ImportStore) -> Result<(u64, u64), Vec<String>> {
    let hashes = store
        .store()
        .list()
        .map_err(|error| vec![format!("listing the blobs of the copy: {error}")])?;
    let mut blobs = 0u64;
    let mut bytes = 0u64;
    for hash in hashes {
        let blob = store
            .store()
            .get(&hash)
            .map_err(|error| vec![format!("reading blob {hash}: {error}")])?;
        if let Some(data) = blob {
            blobs += 1;
            bytes += u64::try_from(data.len()).unwrap_or(u64::MAX);
        }
    }
    Ok((blobs, bytes))
}

/// Replace the absent or empty `to_dir` with the checked copy `target`.
fn replace_destination(target: &Path, to_dir: &Path) -> Result<(), Vec<String>> {
    if to_dir.exists() {
        fs::remove_dir(to_dir)
            .map_err(|error| vec![format!("replacing the empty {}: {error}", to_dir.display())])?;
    }
    fs::rename(target, to_dir).map_err(|error| {
        vec![format!(
            "renaming {} to {}: {error}",
            target.display(),
            to_dir.display()
        )]
    })
}

/// Copy one regular file, replacing an existing one.
fn copy_file(source: &Path, target: &Path) -> Result<(), Vec<String>> {
    fs::copy(source, target).map(|_| ()).map_err(|error| {
        vec![format!(
            "copying {} to {}: {error}",
            source.display(),
            target.display()
        )]
    })
}

/// Copy the directory tree `source` to `target`, creating directories and
/// copying regular files.
fn copy_tree(source: &Path, target: &Path) -> Result<(), Vec<String>> {
    fs::create_dir_all(target)
        .map_err(|error| vec![format!("creating {}: {error}", target.display())])?;
    let entries = fs::read_dir(source)
        .map_err(|error| vec![format!("reading {}: {error}", source.display())])?;
    for entry in entries {
        let entry =
            entry.map_err(|error| vec![format!("reading {}: {error}", source.display())])?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|error| vec![format!("reading {}: {error}", path.display())])?;
        let target_path = target.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&path, &target_path)?;
        } else if kind.is_file() {
            copy_file(&path, &target_path)?;
        } else {
            return Err(vec![format!(
                "refusing {}: not a regular file or directory",
                path.display()
            )]);
        }
    }
    Ok(())
}
