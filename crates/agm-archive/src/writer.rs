//! The transport archive writer (protocol §5.4, §5.5).
//!
//! Entries are compressed per entry: already-compressed and small entries
//! are stored, others are sampled and then deflated only when that pays
//! off (see [`crate::compression`]). Archives are written to a `.tmp`
//! file and renamed when complete, so an interrupted export never leaves
//! a half-written archive under its final name.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::DeflateEncoder;

use crate::compression::{
    DEFLATE_LEVEL, SAMPLE_LIMIT, full_deflate_smaller, needs_sample, sample_compresses_enough,
    should_store,
};
use crate::options::ArchiveFormat;

/// How one entry is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    /// Stored, without compression.
    Stored,
    /// Deflated at [`DEFLATE_LEVEL`].
    Deflated,
}

/// Decide how to write one entry (protocol §5.4).
///
/// 1. Already compressed, or under [`crate::compression::SMALL_LIMIT`]:
///    stored.
/// 2. Otherwise deflate a sample; if it does not shrink below 90 %:
///    stored.
/// 3. Otherwise deflate the whole entry; if that is not smaller than the
///    input: stored.
///
/// The tar format has no per-entry compression, so it always stores.
#[must_use]
pub fn choose_method(format: ArchiveFormat, data: &[u8]) -> Method {
    if !format.allows_entry_compression() || should_store(data) || !needs_sample(data) {
        return Method::Stored;
    }
    let sample = &data[..data.len().min(SAMPLE_LIMIT)];
    let Ok(deflated_sample) = deflate(sample) else {
        return Method::Stored;
    };
    if !sample_compresses_enough(sample, &deflated_sample) {
        return Method::Stored;
    }
    let Ok(deflated) = deflate(data) else {
        return Method::Stored;
    };
    if full_deflate_smaller(data, &deflated) {
        Method::Deflated
    } else {
        Method::Stored
    }
}

/// Deflate `data` at [`DEFLATE_LEVEL`].
fn deflate(data: &[u8]) -> io::Result<Vec<u8>> {
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::new(u32::from(DEFLATE_LEVEL)));
    encoder.write_all(data)?;
    encoder.finish()
}

/// A transport archive being written.
///
/// Entries are added by their logical path; [`ArchiveWriter::finish`]
/// flushes the archive and renames it into place.
pub struct ArchiveWriter {
    format: ArchiveFormat,
    /// The real destination.
    path: PathBuf,
    /// The temporary file the archive is written to.
    tmp: PathBuf,
    /// The ZIP writer, when the format is ZIP.
    zip: Option<zip::ZipWriter<File>>,
    /// The tar writer, when the format is tar.
    tar: Option<tar::Builder<File>>,
    /// The number of entries written.
    entries: u64,
}

impl ArchiveWriter {
    /// Create a new archive at `path`.
    ///
    /// The archive is written to `path.tmp` and renamed by
    /// [`ArchiveWriter::finish`] (protocol §5.5).
    ///
    /// # Errors
    /// Returns an error if the temporary file cannot be created.
    pub fn create(path: impl AsRef<Path>, format: ArchiveFormat) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let mut tmp_name = path.clone().into_os_string();
        tmp_name.push(".tmp");
        let tmp = PathBuf::from(tmp_name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = File::create(&tmp)?;
        let (zip, tar) = match format {
            ArchiveFormat::Zip => (Some(zip::ZipWriter::new(file)), None),
            ArchiveFormat::Tar => (None, Some(tar::Builder::new(file))),
        };
        Ok(Self {
            format,
            path,
            tmp,
            zip,
            tar,
            entries: 0,
        })
    }

    /// Add one entry at its logical path.
    ///
    /// # Errors
    /// Returns an error if the entry cannot be written.
    pub fn add(&mut self, logical_path: &str, data: &[u8]) -> io::Result<()> {
        match self.format {
            ArchiveFormat::Zip => self.add_zip(logical_path, data),
            ArchiveFormat::Tar => self.add_tar(logical_path, data),
        }
    }

    fn add_zip(&mut self, logical_path: &str, data: &[u8]) -> io::Result<()> {
        let method = choose_method(ArchiveFormat::Zip, data);
        let method = match method {
            Method::Stored => zip::CompressionMethod::Stored,
            Method::Deflated => zip::CompressionMethod::Deflated,
        };
        let mut options = zip::write::SimpleFileOptions::default()
            .compression_method(method)
            .unix_permissions(0o644);
        if method == zip::CompressionMethod::Deflated {
            options = options.compression_level(Some(i64::from(DEFLATE_LEVEL)));
        }
        let zip = self
            .zip
            .as_mut()
            .ok_or_else(|| io::Error::other("not a zip archive"))?;
        zip.start_file(logical_path, options)?;
        zip.write_all(data)?;
        self.entries += 1;
        Ok(())
    }

    fn add_tar(&mut self, logical_path: &str, data: &[u8]) -> io::Result<()> {
        // Tar has no per-entry compression (protocol §5.4).
        debug_assert_eq!(choose_method(ArchiveFormat::Tar, data), Method::Stored);
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(0);
        header.set_cksum();
        let tar = self
            .tar
            .as_mut()
            .ok_or_else(|| io::Error::other("not a tar archive"))?;
        tar.append_data(&mut header, logical_path, data)?;
        self.entries += 1;
        Ok(())
    }

    /// The number of entries written so far.
    #[must_use]
    pub fn entries(&self) -> u64 {
        self.entries
    }

    /// Finish the archive and rename it from its temporary name.
    ///
    /// # Errors
    /// Returns an error if the archive cannot be finished or renamed.
    pub fn finish(mut self) -> io::Result<PathBuf> {
        if let Some(zip) = self.zip.take() {
            zip.finish()?;
        }
        if let Some(mut tar) = self.tar.take() {
            tar.finish()?;
        }
        fs::rename(&self.tmp, &self.path)?;
        Ok(self.path.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn zip_entries(path: &Path) -> Vec<(String, zip::CompressionMethod, Vec<u8>)> {
        let file = File::open(path).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let mut out = Vec::new();
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).unwrap();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            out.push((
                entry.name().unwrap_or_default().to_string(),
                entry.compression(),
                bytes,
            ));
        }
        out
    }

    #[test]
    fn text_entries_are_deflated() {
        let dir = std::env::temp_dir().join(format!("agm-archive-w-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("archive.zip");
        let mut writer = ArchiveWriter::create(&path, ArchiveFormat::Zip).unwrap();
        let text = "the quick brown fox jumps over the lazy dog. ".repeat(400);
        writer.add("index/Packages", text.as_bytes()).unwrap();
        writer.finish().unwrap();
        assert!(path.is_file());
        assert!(!dir.join("archive.zip.tmp").exists());
        let entries = zip_entries(&path);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "index/Packages");
        assert_eq!(entries[0].1, zip::CompressionMethod::Deflated);
        assert_eq!(entries[0].2, text.as_bytes());
    }

    #[test]
    fn small_entries_are_stored() {
        let dir = std::env::temp_dir().join(format!("agm-archive-small-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("archive.zip");
        let mut writer = ArchiveWriter::create(&path, ArchiveFormat::Zip).unwrap();
        writer.add("tiny", b"hello").unwrap();
        writer.finish().unwrap();
        let entries = zip_entries(&path);
        assert_eq!(entries[0].1, zip::CompressionMethod::Stored);
        assert_eq!(entries[0].2, b"hello");
    }

    #[test]
    fn compressed_entries_are_stored() {
        let dir = std::env::temp_dir().join(format!("agm-archive-png-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("archive.zip");
        let mut writer = ArchiveWriter::create(&path, ArchiveFormat::Zip).unwrap();
        // A real PNG header, padded with incompressible bytes.
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        png.extend((0..4096u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13).to_le_bytes()[0]));
        writer.add("logo.png", &png).unwrap();
        writer.finish().unwrap();
        let entries = zip_entries(&path);
        assert_eq!(entries[0].1, zip::CompressionMethod::Stored);
        assert_eq!(entries[0].2, png);
    }

    #[test]
    fn tar_entries_are_stored() {
        let dir = std::env::temp_dir().join(format!("agm-archive-tar-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("archive.tar");
        let text = "compressible text ".repeat(400);
        let mut writer = ArchiveWriter::create(&path, ArchiveFormat::Tar).unwrap();
        writer.add("index/Packages", text.as_bytes()).unwrap();
        writer.finish().unwrap();
        let file = File::open(&path).unwrap();
        let mut archive = tar::Archive::new(file);
        let mut found = 0;
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, text.as_bytes());
            found += 1;
        }
        assert_eq!(found, 1);
    }

    #[test]
    fn method_choices_follow_protocol_5_4() {
        let text = vec![b'a'; 100_000];
        assert_eq!(choose_method(ArchiveFormat::Zip, &text), Method::Deflated);
        assert_eq!(choose_method(ArchiveFormat::Tar, &text), Method::Stored);
        assert_eq!(choose_method(ArchiveFormat::Zip, b"short"), Method::Stored);
        // Incompressible data: the sample does not shrink enough, so the
        // entry is stored.
        let mut state = 0x1234_5678_9abc_def0u64;
        let noise: Vec<u8> = (0..200_000)
            .map(|_| {
                state ^= state >> 12;
                state ^= state << 25;
                state ^= state >> 27;
                (state.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33).to_le_bytes()[0]
            })
            .collect();
        assert_eq!(choose_method(ArchiveFormat::Zip, &noise), Method::Stored);
    }
}
