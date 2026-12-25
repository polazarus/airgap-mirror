//! The store's repositories (protocol §4, §6): subscribing and
//! unsubscribing, their status, their holes, and making a root live.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use agm_core::store::Hash;
use agm_import::ImportStore;
use agm_import::import::STATE_DIR;

use crate::Error;

/// Create the empty state of `repository`.
///
/// The state document is written at sequence `0` with no root, no kept
/// roots and nothing missing: a subscription before the first transition,
/// which is what a volume with a `null` base applies to (protocol §4.1,
/// §6.3). An existing state is refused, so subscribing never resets one.
///
/// # Errors
/// Returns [`Error::Subscribed`] when the store has a state for
/// `repository` already, or [`Error::Store`].
pub fn subscribe(store_dir: &Path, repository: &str) -> Result<(), Error> {
    let store = ImportStore::open(store_dir)?;
    if store.state(repository)?.is_some() {
        return Err(Error::Subscribed(repository.to_string()));
    }
    // Recording an empty structural list is the state module's write of a
    // repository at nothing: it stores the empty state when the repository
    // has no document yet.
    Ok(store.set_structural_missing(repository, &[])?)
}

/// Delete the state document of `repository`.
///
/// # Errors
/// Returns [`Error::NoState`] when there is none, or [`Error::Store`].
pub fn unsubscribe(store_dir: &Path, repository: &str) -> Result<(), Error> {
    let path = state_path(store_dir, repository)?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(Error::NoState(repository.to_string()))
        }
        Err(error) => Err(Error::Store(error.into())),
    }
}

/// The state document of `repository` below the store directory, refusing a
/// repository id that cannot name a file safely (protocol §1).
fn state_path(store_dir: &Path, repository: &str) -> Result<PathBuf, agm_import::Error> {
    if !agm_core::root::is_repository_id(repository) {
        return Err(agm_import::Error::InvalidRepository(repository.to_string()));
    }
    Ok(store_dir.join(STATE_DIR).join(format!("{repository}.json")))
}

/// `agm status`: one line per repository, or only `repository` when it is
/// given (`<id> seq=… root=… live=… missing=…`), each followed by its
/// state line once it has a root (`  state line: <id> <seq>-<check>`,
/// protocol §4.2.1, bound to that root, not the live one), then its apt
/// suites, dated, with a `warning: ` line for each expired one (B14), by
/// the site's own clock at `now`, as its clients use.
///
/// # Errors
/// Returns [`Error::NoState`] when `repository` has no state,
/// [`Error::Store`], or an error reading a suite.
pub fn status(
    store_dir: &Path,
    repository: Option<&str>,
    now: jiff::Timestamp,
) -> Result<Vec<String>, Error> {
    let store = ImportStore::open(store_dir)?;
    let repositories = store.repositories()?;
    let selected = match repository {
        Some(repository) if repositories.iter().any(|entry| entry == repository) => {
            vec![repository.to_string()]
        }
        Some(repository) => return Err(Error::NoState(repository.to_string())),
        None => repositories,
    };
    let mut lines = Vec::new();
    for repository in &selected {
        let Some(state) = store.state(repository)? else {
            continue;
        };
        lines.push(format!(
            "{} seq={} root={} live={} missing={}",
            state.repository,
            state.seq,
            hex_or_none(state.root),
            hex_or_none(state.live),
            state.missing.len()
        ));
        if let Some(root) = state.root {
            let line = agm_core::lines::StateLine::new(state.repository.as_str(), state.seq);
            lines.push(format!(
                "  state line: {} {}-{}",
                line.repository,
                line.seq,
                line.check_for(root)
            ));
        }
        let suites = crate::validity::suites(&store, repository)?;
        lines.extend(crate::validity::lines(&suites, now));
    }
    Ok(lines)
}

/// `hash` in lowercase hex, or `none`.
fn hex_or_none(hash: Option<Hash>) -> String {
    match hash {
        Some(hash) => hash.to_hex(),
        None => "none".to_string(),
    }
}

/// Make `root`, in hex, live for `repository`.
///
/// # Errors
/// Returns [`Error::Store`] when `root` is not a hash or the store refuses
/// it.
pub fn activate(store_dir: &Path, repository: &str, root: &str) -> Result<Hash, Error> {
    let root = Hash::from_hex(root).map_err(|error| Error::Store(error.into()))?;
    ImportStore::open(store_dir)?.activate(repository, &root)?;
    Ok(root)
}

/// The hole lines of `repository`, or of every repository of the store:
/// one line per hash in the missing set, sorted, repositories in id order.
///
/// # Errors
/// Returns [`Error::NoState`] when `repository` has none, or
/// [`Error::Store`].
pub fn holes(store_dir: &Path, repository: Option<&str>) -> Result<Vec<String>, Error> {
    let store = ImportStore::open(store_dir)?;
    let repositories = match repository {
        Some(repository) => vec![repository.to_string()],
        None => store.repositories()?,
    };
    let mut lines = Vec::new();
    for repository in &repositories {
        let Some(state) = store.state(repository)? else {
            return Err(Error::NoState(repository.clone()));
        };
        let mut missing = state.missing;
        missing.sort_unstable();
        lines.extend(missing.into_iter().map(|hash| hash.to_hex()));
    }
    Ok(lines)
}
