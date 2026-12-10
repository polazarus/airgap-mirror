//! The `agm copy` command: copying a volume to another medium and checking
//! the copy (protocol §5.8).
//!
//! A volume is one directory at the top level of a medium: `volume.json`,
//! its signature, the `meta/` and `payload/` archives, and `README.txt`
//! (protocol §5.2). [`run`] copies that tree to
//! `<medium-dir>/<volume-dir-name>/` without following symlinks, then reads
//! the copy back: `volume.json` is parsed strictly, every listed payload
//! file must hash to its `sha256` and have its `size`, and every `meta`
//! archive must hold the entry count and bytes the manifest records
//! (protocol §5.3, §5.8).
//!
//! Copying never follows a symlink: a volume uses none (protocol §5.8), and
//! a link could point outside the destination.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};

use agm_archive::reader::{self, Limits};
use agm_core::store::Hash;
use agm_core::volume::{MetaArchive, Volume};

use crate::VOLUME_FILE;

/// What one copy did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Report {
    /// How many files were copied.
    pub files: u64,
    /// How many bytes they occupy.
    pub bytes: u64,
    /// How many entries were verified in the copy: listed payload files
    /// plus `meta` archive entries.
    pub entries: u64,
}

impl Report {
    /// The summary line:
    /// `copied <n> files, <b> bytes; verified <k> entries`.
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "copied {} files, {} bytes; verified {} entries",
            self.files, self.bytes, self.entries
        )
    }
}

/// Copy the volume in `volume_dir` to `<medium_dir>/<volume-dir-name>/`
/// and check the copy (protocol §5.8).
///
/// # Errors
/// Returns the lines for stderr when the volume tree cannot be copied, when
/// the copy's `volume.json` cannot be read or parsed, or when a payload
/// file or a `meta` archive does not match the manifest.
pub(crate) fn run(volume_dir: &Path, medium_dir: &Path) -> Result<Report, Vec<String>> {
    let name = volume_dir.file_name().ok_or_else(|| {
        vec![format!(
            "{} has no name to copy to the medium",
            volume_dir.display()
        )]
    })?;
    check_name(name).map_err(|problem| vec![problem])?;
    let destination = medium_dir.join(name);
    let mut copied = Copied::default();
    copy_tree(volume_dir, &destination, &mut copied).map_err(|problem| vec![problem])?;
    let entries = verify_copy(&destination)?;
    Ok(Report {
        files: copied.files,
        bytes: copied.bytes,
        entries,
    })
}

/// What [`copy_tree`] copied.
#[derive(Clone, Copy, Debug, Default)]
struct Copied {
    files: u64,
    bytes: u64,
}

/// Copy the directory tree `source` to `target`, creating every directory
/// and copying every regular file.
///
/// Returns the message for stderr when an entry is a symlink, is neither a
/// directory nor a regular file, or has a name that could leave `target`.
fn copy_tree(source: &Path, target: &Path, copied: &mut Copied) -> Result<(), String> {
    fs::create_dir_all(target)
        .map_err(|error| format!("creating {}: {error}", target.display()))?;
    let entries =
        fs::read_dir(source).map_err(|error| format!("reading {}: {error}", source.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("reading {}: {error}", source.display()))?;
        let name = entry.file_name();
        check_name(&name)?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|error| format!("reading {}: {error}", path.display()))?;
        let target_path = target.join(&name);
        if kind.is_symlink() {
            return Err(format!("refusing the symlink {}", path.display()));
        }
        if kind.is_dir() {
            copy_tree(&path, &target_path, copied)?;
        } else if kind.is_file() {
            let bytes = fs::copy(&path, &target_path).map_err(|error| {
                format!(
                    "copying {} to {}: {error}",
                    path.display(),
                    target_path.display()
                )
            })?;
            copied.files += 1;
            copied.bytes += bytes;
        } else {
            return Err(format!(
                "refusing {}: not a regular file or directory",
                path.display()
            ));
        }
    }
    Ok(())
}

/// Refuse an entry name that is not one plain path component, so a copy
/// cannot write outside its destination (`..`, an absolute name, a name
/// with a separator).
fn check_name(name: &OsStr) -> Result<(), String> {
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(format!(
            "refusing the entry name {}",
            name.to_string_lossy()
        )),
    }
}

/// Re-open the copied volume, parse its manifest strictly, and check the
/// payload files and the `meta` archives against it (protocol §5.8).
fn verify_copy(directory: &Path) -> Result<u64, Vec<String>> {
    let manifest = directory.join(VOLUME_FILE);
    let text = fs::read_to_string(&manifest)
        .map_err(|error| vec![format!("reading {}: {error}", manifest.display())])?;
    let volume = Volume::from_cjson(&text)
        .map_err(|error| vec![format!("{}: {error}", manifest.display())])?;
    let mut checked = verify_payload(directory, &volume)?;
    for meta in &volume.meta {
        match verify_meta(directory, meta) {
            Ok(entries) => checked.entries += entries,
            Err(problem) => checked.problems.push(problem),
        }
    }
    if checked.problems.is_empty() {
        Ok(checked.entries)
    } else {
        Err(checked.problems)
    }
}

/// What the payload check found.
#[derive(Default)]
struct Checked {
    /// How many listed payload files matched.
    entries: u64,
    /// The lines for stderr: a missing file or one whose bytes differ.
    problems: Vec<String>,
}

/// Check every listed payload file against its `sha256` and `size`, reading
/// the payload archives or, for `layout = "tree"`, the volume directory
/// itself (protocol §5.8).
fn verify_payload(directory: &Path, volume: &Volume) -> Result<Checked, Vec<String>> {
    let mut pending: BTreeMap<String, (Hash, u64)> = BTreeMap::new();
    for transition in &volume.transitions {
        for file in &transition.files {
            pending
                .entry(file.path.clone())
                .or_insert((file.sha256, file.size));
        }
    }
    let limit = pending
        .values()
        .map(|&(_, size)| size)
        .max()
        .unwrap_or_default()
        .saturating_add(1);
    // With neither payload nor structural archives the files are plain files
    // at their logical paths (protocol §5.2), so the directory is the source.
    let sources: Vec<PathBuf> = if volume.archives.is_empty() && volume.meta.is_empty() {
        vec![directory.to_path_buf()]
    } else {
        volume
            .archives
            .iter()
            .map(|archive| directory.join(archive))
            .collect()
    };
    let mut checked = Checked::default();
    for source in sources {
        reader::scan(
            &source,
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
                    checked.entries += 1;
                } else {
                    checked.problems.push(format!(
                        "payload file {entry_path} does not match its sha256 and size"
                    ));
                }
                Ok(())
            },
        )
        .map_err(|error| vec![format!("reading {}: {error}", source.display())])?;
    }
    for path in pending.into_keys() {
        checked
            .problems
            .push(format!("missing payload file {path}"));
    }
    Ok(checked)
}

/// Whether the bytes read are the ones the manifest lists (protocol §5.8).
fn entry_matches(oversize: bool, bytes: &[u8], expected: Hash, size: u64) -> bool {
    !oversize
        && u64::try_from(bytes.len()).is_ok_and(|length| length == size)
        && Hash::of(bytes) == expected
}

/// Check one `meta` archive: how many entries it holds and how many bytes,
/// against the manifest (protocol §5.3).
fn verify_meta(directory: &Path, meta: &MetaArchive) -> Result<u64, String> {
    let path = directory.join(&meta.file);
    let mut bytes = 0u64;
    let summary = reader::scan(
        &path,
        Limits {
            max_entry_bytes: meta.max_blob,
        },
        |entry| {
            let mut data = Vec::new();
            entry.read_to_end(&mut data)?;
            if !entry.oversize() {
                bytes += data.len() as u64;
            }
            Ok(())
        },
    )
    .map_err(|error| format!("reading {}: {error}", path.display()))?;
    if summary.delivered != meta.blobs || bytes != meta.bytes {
        return Err(format!(
            "{}: the manifest says {} entries and {} bytes, the archive has {} entries and {bytes} bytes",
            path.display(),
            meta.blobs,
            meta.bytes,
            summary.delivered
        ));
    }
    Ok(summary.delivered)
}
