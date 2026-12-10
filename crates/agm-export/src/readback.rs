//! Re-reading a volume after writing it (protocol §5.8).
//!
//! A payload file may be deleted in transit later, but it has to be right
//! when the volume leaves the online side, so `agm export` re-reads what it
//! wrote. This is the check the importer makes: an entry is matched by its
//! logical path, and its bytes must hash to the `sha256` the manifest
//! lists.

use std::collections::BTreeMap;
use std::path::PathBuf;

use agm_archive::reader::{self, Limits};
use agm_core::store::Hash;

use crate::BuiltVolume;
use crate::error::Error;

/// What [`read_back`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadBack {
    /// How many listed payload files were re-read and matched their
    /// `sha256` and `size`.
    pub checked: usize,
    /// The logical paths of listed payload files that no archive holds.
    pub missing: Vec<String>,
    /// The logical paths of listed payload files whose bytes are not the
    /// ones the manifest lists.
    pub bad: Vec<String>,
}

/// Re-read every archive of `volume`, or its plain files for
/// `layout = "tree"`, and check the payload files against the manifest
/// (protocol §5.8).
///
/// Structural blobs are not checked here: they need no byte-exact
/// identity, since each is authenticated by being reachable from a root the
/// importer holds (protocol §5.2).
///
/// # Errors
/// Returns an error if a source cannot be opened or read.
pub fn read_back(volume: &BuiltVolume) -> Result<ReadBack, Error> {
    let mut pending: BTreeMap<String, (Hash, u64)> = BTreeMap::new();
    for transition in &volume.manifest.transitions {
        for file in &transition.files {
            pending
                .entry(file.path.clone())
                .or_insert((file.sha256, file.size));
        }
    }
    let payload_limit = pending
        .values()
        .map(|&(_, size)| size)
        .max()
        .unwrap_or_default()
        .saturating_add(1);
    let mut checked = 0usize;
    let mut bad = Vec::new();
    for (path, limit) in sources(volume, payload_limit) {
        reader::scan(
            &path,
            Limits {
                max_entry_bytes: limit,
            },
            |entry| {
                let entry_path = entry.path().to_string();
                let Some(&(expected, size)) = pending.get(&entry_path) else {
                    return Ok(());
                };
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes)?;
                pending.remove(&entry_path);
                if entry_matches(entry.oversize(), &bytes, expected, size) {
                    checked += 1;
                } else {
                    bad.push(entry_path);
                }
                Ok(())
            },
        )?;
    }
    Ok(ReadBack {
        checked,
        missing: pending.into_keys().collect(),
        bad,
    })
}

/// The files of the volume to re-read, with the byte limit for each
/// (protocol §5.2, §5.5).
fn sources(volume: &BuiltVolume, payload_limit: u64) -> Vec<(PathBuf, u64)> {
    if volume.manifest.archives.is_empty() && volume.manifest.meta.is_empty() {
        // `layout = "tree"`: the files are plain files below the volume
        // directory, so the directory itself is read as a tree.
        return vec![(volume.path.clone(), payload_limit)];
    }
    let mut out: Vec<(PathBuf, u64)> = volume
        .manifest
        .archives
        .iter()
        .map(|path| (volume.path.join(path), payload_limit))
        .collect();
    for meta in &volume.manifest.meta {
        out.push((
            volume.path.join(&meta.file),
            meta.max_blob.saturating_add(1),
        ));
    }
    out
}

/// Whether the bytes read are the ones the manifest lists (protocol §5.8).
fn entry_matches(oversize: bool, bytes: &[u8], expected: Hash, size: u64) -> bool {
    !oversize
        && u64::try_from(bytes.len()).is_ok_and(|length| length == size)
        && Hash::of(bytes) == expected
}
