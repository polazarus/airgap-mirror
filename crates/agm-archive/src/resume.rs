//! Checking a transport archive against the entries an export would write
//! (protocol §5.5).
//!
//! Protocol §5.5: "A re-run of `agm export` skips archives that already
//! exist and pass a check against the entries they should hold."
//!
//! [`check`] streams every entry of an archive through [`crate::reader`]
//! and hashes it, so it never extracts anything and it bounds every read.
//! An entry that is missing, oversize, or whose bytes differ is reported.
//! Entries the archive holds that the export does not expect are ignored,
//! so a repacked or edited archive still passes when it holds everything
//! it should.
//!
//! The check reads only: an interrupted export can resume by checking the
//! archive under its final name and leaving it alone when it passes.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::reader::{self, Limits};

/// One entry that an export should hold in a transport archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expected {
    /// The entry's logical path, as in the signed `files` list.
    pub path: String,
    /// The exact size of the entry, in bytes.
    pub size: u64,
    /// The `SHA-256` of the entry's bytes.
    pub sha256: [u8; 32],
}

/// The result of checking an archive against [`Expected`] entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    /// Whether the archive holds every expected entry with the right size
    /// and hash, with no missing or mismatched entry.
    pub complete: bool,
    /// Expected paths the archive does not hold at all, or holds larger
    /// than the reader's limit.
    pub missing: Vec<String>,
    /// Expected paths the archive holds with different bytes or size.
    pub mismatch: Vec<String>,
}

/// An entry of an archive that was read and hashed.
struct Seen {
    /// The number of bytes read for the entry.
    size: u64,
    /// The `SHA-256` of those bytes.
    sha256: [u8; 32],
}

/// Check an archive against the entries an export should write.
///
/// Pass `max_entry_bytes` at least `1 +` the largest expected size, or a
/// valid entry is reported missing (it could not be read in full).
///
/// Every path in `expected` must be in `path` with exactly its size and
/// `SHA-256`. An entry that is not in the archive, or that is larger than
/// `max_entry_bytes` and so cannot be read in full, is `missing`; an entry
/// that is there but with different bytes or size is `mismatch`. Entries
/// in the archive that are not expected are ignored.
///
/// # Errors
///
/// Returns an error if `path` cannot be opened or the archive cannot be
/// parsed, including a tar archive that stops before its end-of-archive
/// blocks.
pub fn check(path: &Path, expected: &[Expected], max_entry_bytes: u64) -> io::Result<Verdict> {
    if reader::Source::of(path) == reader::Source::Tar && !tar_ends_cleanly(path)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "transport archive is truncated",
        ));
    }
    let limits = Limits { max_entry_bytes };
    let mut seen: BTreeMap<String, Seen> = BTreeMap::new();
    reader::scan(path, limits, |entry| {
        let mut hasher = Sha256::new();
        let mut size = 0u64;
        entry.stream(|chunk| {
            hasher.update(chunk);
            size += chunk.len() as u64;
            Ok(())
        })?;
        if entry.oversize() {
            // The entry is larger than the limit, so what was read is not
            // the whole file: leave it out of `seen` so it counts as
            // missing rather than as a mismatch.
            return Ok(());
        }
        let mut sha256 = [0u8; 32];
        sha256.copy_from_slice(&hasher.finalize());
        seen.insert(entry.path().to_string(), Seen { size, sha256 });
        Ok(())
    })?;
    let mut missing = Vec::new();
    let mut mismatch = Vec::new();
    for want in expected {
        match seen.get(&want.path) {
            Some(got) if got.size == want.size && got.sha256 == want.sha256 => {}
            Some(_) => mismatch.push(want.path.clone()),
            None => missing.push(want.path.clone()),
        }
    }
    Ok(Verdict {
        complete: missing.is_empty() && mismatch.is_empty(),
        missing,
        mismatch,
    })
}

/// Whether a tar archive ends with the two zero blocks that mark its end.
///
/// [`crate::reader`] reads a truncated final block as the end of the
/// archive, so without this check a tar that stops inside an entry would
/// be reported with missing entries instead of failing. A gzip-compressed
/// tarball is accepted here: its decoder fails on a truncated stream.
fn tar_ends_cleanly(path: &Path) -> io::Result<bool> {
    const END_BLOCKS: usize = 1024;
    let mut file = File::open(path)?;
    let mut magic = [0u8; 2];
    if file.read(&mut magic)? == 2 && magic == [0x1f, 0x8b] {
        return Ok(true);
    }
    let end = END_BLOCKS as u64;
    let len = file.metadata()?.len();
    if len < end {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(len - end))?;
    let mut tail = [0u8; END_BLOCKS];
    file.read_exact(&mut tail)?;
    Ok(tail.iter().all(|byte| *byte == 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::ArchiveFormat;
    use crate::writer::ArchiveWriter;
    use std::path::PathBuf;

    /// A limit comfortably above every entry these tests write.
    const LIMIT: u64 = 1024 * 1024;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agm-resume-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn digest(data: &[u8]) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(data);
        let mut sha256 = [0u8; 32];
        sha256.copy_from_slice(&hasher.finalize());
        sha256
    }

    fn expected(entries: &[(&str, &[u8])]) -> Vec<Expected> {
        entries
            .iter()
            .map(|(path, data)| Expected {
                path: (*path).to_string(),
                size: data.len() as u64,
                sha256: digest(data),
            })
            .collect()
    }

    /// Write `entries` into `path` and return what that archive should hold.
    fn build(path: &Path, format: ArchiveFormat, entries: &[(&str, &[u8])]) -> Vec<Expected> {
        let mut writer = ArchiveWriter::create(path, format).unwrap();
        for (name, data) in entries {
            writer.add(name, data).unwrap();
        }
        writer.finish().unwrap();
        expected(entries)
    }

    #[test]
    fn a_complete_zip_archive_passes() {
        let dir = temp_dir("zip");
        let path = dir.join("volume.zip");
        let entries: &[(&str, &[u8])] = &[
            ("index/Packages", b"Package: agm\nVersion: 1\n"),
            ("payload/aa/bb.bin", &[7u8; 4096]),
            ("payload/cc/dd.txt", b""),
        ];
        let want = build(&path, ArchiveFormat::Zip, entries);
        let verdict = check(&path, &want, LIMIT).unwrap();
        assert!(verdict.complete, "{verdict:?}");
        assert!(verdict.missing.is_empty(), "{verdict:?}");
        assert!(verdict.mismatch.is_empty(), "{verdict:?}");
    }

    #[test]
    fn a_complete_tar_archive_passes() {
        let dir = temp_dir("tar");
        let path = dir.join("volume.tar");
        let entries: &[(&str, &[u8])] = &[
            ("index/Packages", b"Package: agm\nVersion: 1\n"),
            ("payload/aa/bb.bin", &[7u8; 4096]),
        ];
        let want = build(&path, ArchiveFormat::Tar, entries);
        let verdict = check(&path, &want, LIMIT).unwrap();
        assert!(verdict.complete, "{verdict:?}");
        assert!(verdict.missing.is_empty(), "{verdict:?}");
        assert!(verdict.mismatch.is_empty(), "{verdict:?}");
    }

    #[test]
    fn a_tar_without_a_tar_extension_is_still_tar() {
        let dir = temp_dir("tar-name");
        let path = dir.join("volume.bin");
        let entries: &[(&str, &[u8])] = &[("index/Packages", b"Package: agm\n")];
        let want = build(&path, ArchiveFormat::Tar, entries);
        let verdict = check(&path, &want, LIMIT).unwrap();
        assert!(verdict.complete, "{verdict:?}");
    }

    #[test]
    fn a_missing_entry_is_reported() {
        let dir = temp_dir("missing");
        let path = dir.join("volume.zip");
        let entries: &[(&str, &[u8])] = &[
            ("index/Packages", b"Package: agm\n"),
            ("payload/aa/bb.bin", b"bytes"),
        ];
        let mut want = build(&path, ArchiveFormat::Zip, entries);
        want.push(Expected {
            path: "payload/cc/dd.bin".to_string(),
            size: 7,
            sha256: digest(b"missing"),
        });
        let verdict = check(&path, &want, LIMIT).unwrap();
        assert!(!verdict.complete);
        assert_eq!(verdict.missing, ["payload/cc/dd.bin".to_string()]);
        assert!(verdict.mismatch.is_empty(), "{verdict:?}");
    }

    #[test]
    fn altered_content_is_a_mismatch() {
        let dir = temp_dir("mismatch");
        let path = dir.join("volume.zip");
        let entries: &[(&str, &[u8])] = &[
            ("same/size", b"0123456789abcdef"),
            ("different/size", b"0123456789abcdef"),
        ];
        let mut want = build(&path, ArchiveFormat::Zip, entries);
        want[0].sha256 = digest(b"0123456789abcdee"); // same size, different bytes
        want[1].size += 1; // different size, same bytes
        let verdict = check(&path, &want, LIMIT).unwrap();
        assert!(!verdict.complete);
        assert_eq!(verdict.mismatch, ["same/size", "different/size"]);
        assert!(verdict.missing.is_empty(), "{verdict:?}");
    }

    #[test]
    fn an_extra_entry_is_ignored() {
        let dir = temp_dir("extra");
        let path = dir.join("volume.zip");
        let entries: &[(&str, &[u8])] = &[
            ("index/Packages", b"Package: agm\n"),
            ("payload/aa/bb.bin", b"bytes"),
            ("payload/cc/dd.bin", b"extra"),
        ];
        let want = build(&path, ArchiveFormat::Zip, entries);
        let subset = want[..2].to_vec();
        let verdict = check(&path, &subset, LIMIT).unwrap();
        assert!(verdict.complete, "{verdict:?}");
        assert!(verdict.missing.is_empty(), "{verdict:?}");
        assert!(verdict.mismatch.is_empty(), "{verdict:?}");
    }

    #[test]
    fn an_oversize_entry_is_missing() {
        let dir = temp_dir("oversize");
        let path = dir.join("volume.zip");
        let entries: &[(&str, &[u8])] = &[("payload/aa/bb.bin", &[7u8; 4096])];
        let want = build(&path, ArchiveFormat::Zip, entries);
        let verdict = check(&path, &want, 1024).unwrap();
        assert!(!verdict.complete);
        assert_eq!(verdict.missing, ["payload/aa/bb.bin".to_string()]);
        assert!(verdict.mismatch.is_empty(), "{verdict:?}");
    }

    #[test]
    fn a_garbage_archive_is_an_error() {
        let dir = temp_dir("garbage");
        for name in ["volume.tar", "volume.zip"] {
            let path = dir.join(name);
            std::fs::write(&path, b"this is not a transport archive").unwrap();
            assert!(check(&path, &[], LIMIT).is_err(), "{name} should not parse");
        }
    }

    #[test]
    fn a_truncated_archive_is_an_error() {
        let dir = temp_dir("truncated");
        for format in [ArchiveFormat::Zip, ArchiveFormat::Tar] {
            let name = match format {
                ArchiveFormat::Zip => "volume.zip",
                ArchiveFormat::Tar => "volume.tar",
            };
            let path = dir.join(name);
            let entries: &[(&str, &[u8])] = &[
                ("index/Packages", b"Package: agm\n"),
                ("payload/aa/bb.bin", &[7u8; 4096]),
            ];
            let want = build(&path, format, entries);
            let mut bytes = std::fs::read(&path).unwrap();
            bytes.truncate(bytes.len() / 2);
            std::fs::write(&path, &bytes).unwrap();
            assert!(check(&path, &want, LIMIT).is_err(), "{name} truncated");
        }
    }

    #[test]
    fn a_gzipped_tar_is_checked() {
        let dir = temp_dir("targz");
        let plain = dir.join("volume.tar");
        let entries: &[(&str, &[u8])] = &[("payload/aa/bb.bin", b"payload bytes")];
        let want = build(&plain, ArchiveFormat::Tar, entries);
        let gz = dir.join("volume.tar.gz");
        let mut encoder = flate2::write::GzEncoder::new(
            std::fs::File::create(&gz).unwrap(),
            flate2::Compression::fast(),
        );
        std::io::Write::write_all(&mut encoder, &std::fs::read(&plain).unwrap()).unwrap();
        encoder.finish().unwrap();
        let verdict = check(&gz, &want, LIMIT).unwrap();
        assert!(verdict.complete, "{verdict:?}");
    }

    #[test]
    fn an_extracted_tree_is_checked() {
        // `layout = "tree"` writes the same logical paths as plain files.
        let dir = temp_dir("tree");
        let want = vec![
            Expected {
                path: "payload/aa/bb-one.bin".to_string(),
                size: 3,
                sha256: digest(b"one"),
            },
            Expected {
                path: "payload/cc/dd-two.bin".to_string(),
                size: 3,
                sha256: digest(b"two"),
            },
        ];
        for (path, bytes) in [
            ("payload/aa/bb-one.bin", &b"one"[..]),
            ("payload/cc/dd-two.bin", &b"two"[..]),
        ] {
            let full = dir.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(&full, bytes).unwrap();
        }
        let verdict = check(&dir, &want, LIMIT).unwrap();
        assert!(verdict.complete, "{verdict:?}");
        // Removing one file makes it missing.
        std::fs::remove_file(dir.join("payload/cc/dd-two.bin")).unwrap();
        let verdict = check(&dir, &want, LIMIT).unwrap();
        assert!(!verdict.complete);
        assert_eq!(verdict.missing, ["payload/cc/dd-two.bin".to_string()]);
    }

    #[test]
    fn a_renamed_archive_is_recognised_by_its_content() {
        // Protocol §5.5: an archive may be repacked and renamed.
        let dir = temp_dir("renamed");
        let zip = dir.join("volume.zip");
        let entries: &[(&str, &[u8])] = &[("payload/aa/bb.bin", b"bytes")];
        let want = build(&zip, ArchiveFormat::Zip, entries);
        let renamed = dir.join("volume.bin");
        std::fs::rename(&zip, &renamed).unwrap();
        let verdict = check(&renamed, &want, LIMIT).unwrap();
        assert!(verdict.complete, "{verdict:?}");
    }
}
