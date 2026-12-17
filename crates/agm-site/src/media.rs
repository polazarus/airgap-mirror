//! `agm join` and `agm iso` (protocol §5.8).
//!
//! - **`agm join <volume dir>`** puts back the payload files an ISO export
//!   cut into parts, so a scanner on the receiving side sees each one whole
//!   under its own name. A file is joined only when its parts join to the
//!   `size` and `sha256` `volume.json` lists; its parts are then removed.
//!   The importer joins parts by itself, so this step is only for
//!   scanning.
//! - **`agm iso <volume dir>`** makes an ISO 9660 image (level 3, Joliet,
//!   Rock Ridge) of a volume through `xorriso`. `agm` does not write ISO
//!   images itself; any ISO tool works, because the volume already meets
//!   the §5.8 rules.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

use agm_core::store::Hash;
use agm_core::volume::Volume;
use agm_export::media::{self, Media};
use agm_export::parts;

use crate::VOLUME_FILE;

/// What [`join`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Joined {
    /// The logical paths of the files joined.
    pub joined: Vec<String>,
    /// The logical paths of the files whose parts do not join to them,
    /// left as they were.
    pub bad: Vec<String>,
}

fn read_volume(volume_dir: &Path) -> Result<Volume, String> {
    let path = volume_dir.join(VOLUME_FILE);
    let text = fs::read_to_string(&path)
        .map_err(|error| format!("reading {}: {error}", path.display()))?;
    Volume::from_cjson(&text).map_err(|error| format!("{}: {error}", path.display()))
}

/// Join the parts of every listed payload file of the volume.
///
/// # Errors
/// Returns [`Error::Volume`](crate::Error::Volume) when the manifest cannot be read, or a
/// file cannot be written or renamed.
pub fn join(volume_dir: &Path) -> Result<Joined, crate::Error> {
    join_text(volume_dir).map_err(crate::Error::Volume)
}

/// [`join`], its errors as text.
fn join_text(volume_dir: &Path) -> Result<Joined, String> {
    let volume = read_volume(volume_dir)?;
    let mut done = Joined::default();
    let files = volume
        .transitions
        .iter()
        .flat_map(|transition| transition.files.iter());
    for file in files {
        let whole = volume_dir.join(&file.path);
        if whole.exists() || done.joined.contains(&file.path) {
            continue;
        }
        let Some(found) = parts::find(&whole) else {
            continue;
        };
        let mut temporary = whole.clone().into_os_string();
        temporary.push(".tmp");
        let temporary = PathBuf::from(temporary);
        let write = || -> std::io::Result<(Hash, u64)> {
            let mut sink = fs::File::create(&temporary)?;
            let mut reader = std::io::Read::take(
                parts::Joined::new(found.clone()),
                file.size.saturating_add(1),
            );
            let (hash, size) = Hash::of_reader(Tee {
                reader: &mut reader,
                sink: &mut sink,
            })?;
            sink.sync_all()?;
            Ok((hash, size))
        };
        match write() {
            Ok((hash, size)) if hash == file.sha256 && size == file.size => {
                fs::rename(&temporary, &whole)
                    .map_err(|error| format!("renaming to {}: {error}", whole.display()))?;
                for part in &found {
                    fs::remove_file(part)
                        .map_err(|error| format!("removing {}: {error}", part.display()))?;
                }
                done.joined.push(file.path.clone());
            }
            Ok(_) => {
                let _ = fs::remove_file(&temporary);
                done.bad.push(file.path.clone());
            }
            Err(error) => {
                let _ = fs::remove_file(&temporary);
                return Err(format!("joining {}: {error}", whole.display()));
            }
        }
    }
    Ok(done)
}

/// A reader that copies what it yields to a sink.
struct Tee<'a> {
    reader: &'a mut dyn std::io::Read,
    sink: &'a mut dyn std::io::Write,
}

impl std::io::Read for Tee<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.reader.read(buf)?;
        self.sink.write_all(&buf[..read])?;
        Ok(read)
    }
}

/// The ISO volume label of a volume: `AGM_<bundle>_V<k>` in ISO 9660
/// d-characters, at most 32.
fn label(volume: &Volume) -> String {
    let mut label: String = format!("AGM_{}_V{}", volume.bundle, volume.volume)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    label.truncate(32);
    label
}

/// Make the ISO image of a volume with `program` (`xorriso`), at `output`
/// or beside the volume directory as `<volume dir>.iso`, with `bootstrap`
/// beside the volume as `bootstrap/` when given, and return the image's
/// path.
///
/// # Errors
/// Returns [`Error::Volume`](crate::Error::Volume) when the manifest cannot be read, a file
/// is too big for ISO 9660 (cut it with `agm export --media iso:…`),
/// `bootstrap` is not a bootstrap directory, the program is not installed,
/// or it fails.
pub fn iso(
    volume_dir: &Path,
    output: Option<&Path>,
    bootstrap: Option<&Path>,
    program: &str,
) -> Result<PathBuf, crate::Error> {
    iso_text(volume_dir, output, bootstrap, program).map_err(crate::Error::Volume)
}

/// [`iso`], its errors as text.
fn iso_text(
    volume_dir: &Path,
    output: Option<&Path>,
    bootstrap: Option<&Path>,
    program: &str,
) -> Result<PathBuf, String> {
    let volume = read_volume(volume_dir)?;
    // A bootstrap directory goes beside the volume, as `bootstrap/`, so a
    // seed on a disc starts a site alone (protocol §9.4).
    let bootstrap = bootstrap
        .map(|dir| {
            if dir.join(crate::bootstrap::SUMS_FILE).is_file() {
                dir.canonicalize()
                    .map_err(|error| format!("reading {}: {error}", dir.display()))
            } else {
                Err(format!(
                    "{} is not a bootstrap directory: it has no {}; write one with `agm bootstrap`",
                    dir.display(),
                    crate::bootstrap::SUMS_FILE
                ))
            }
        })
        .transpose()?;
    media::check_written(volume_dir, Media::Iso { capacity: u64::MAX })
        .map_err(|error| format!("{error}; export with --media iso:<capacity> to cut it"))?;
    let name = volume_dir
        .canonicalize()
        .map_err(|error| format!("reading {}: {error}", volume_dir.display()))?;
    let dir_name = name
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| format!("{} has no name", volume_dir.display()))?;
    let output = output.map_or_else(
        || name.with_file_name(format!("{dir_name}.iso")),
        Path::to_path_buf,
    );
    let status = Command::new(program)
        .args(["-as", "mkisofs", "-iso-level", "3", "-J", "-R", "-V"])
        .arg(label(&volume))
        .arg("-o")
        .arg(&output)
        .arg("-graft-points")
        .arg(format!("/{dir_name}={}", name.display()))
        .args(
            bootstrap.map(|dir| format!("/{}={}", crate::bootstrap::BOOTSTRAP_DIR, dir.display())),
        )
        .output();
    match status {
        Err(error) if error.kind() == ErrorKind::NotFound => Err(format!(
            "{program} is not installed; any ISO 9660 tool works too, since the volume \
             already meets the rules of protocol §5.8"
        )),
        Err(error) => Err(format!("running {program}: {error}")),
        Ok(out) if !out.status.success() => Err(format!(
            "{program} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Ok(_) => Ok(output),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_iso_d_characters() {
        let volume = Volume {
            bundle: "20261207T0000Z-2193976e".to_string(),
            volume: 12,
            volumes: 12,
            created: "2026-12-07T00:00:00Z".to_string(),
            transitions: Vec::new(),
            meta: Vec::new(),
            archives: Vec::new(),
            trust: Vec::new(),
            totals: agm_core::volume::Totals { blobs: 0, bytes: 0 },
        };
        assert_eq!(label(&volume), "AGM_20261207T0000Z_2193976E_V12");
        assert!(label(&volume).len() <= 32);
    }
}
