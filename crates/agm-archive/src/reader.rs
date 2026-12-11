//! The transport archive reader (protocol §5.5, §6.1).
//!
//! Reading is the attack surface, so this reader:
//!
//! - never extracts by entry name: it hands each entry to a callback as a
//!   stream, and the caller matches it by logical path and verifies the
//!   hash of what it read;
//! - bounds every read: an entry yields at most `max_entry_bytes`, and an
//!   entry that is larger is reported as oversize instead of delivered;
//! - skips anything that is not a plain file: directories, symlinks, hard
//!   links, devices, FIFOs, and absolute or `..` paths;
//! - accepts only stored and deflate inside a ZIP, and stored tar
//!   (optionally gzip-compressed as a whole).
//!
//! It works on the three shapes a volume may arrive in: an intact or
//! edited archive, an extracted directory, or a repacked archive.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;

/// How much of one entry may be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The byte limit for one entry, e.g. the listed `size + 1` for a
    /// payload file or `max_blob + 1` for a structural one.
    pub max_entry_bytes: u64,
}

/// Why an entry was not handed to the callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skip {
    /// A directory entry.
    Directory,
    /// A symlink, hard link, device or FIFO.
    NotARegularFile,
    /// A name that is absolute, contains `..` or NUL, or is otherwise
    /// unusable.
    UnsafePath,
    /// An encrypted ZIP entry.
    Encrypted,
    /// A compression method other than stored or deflate.
    UnsupportedCompression,
    /// Larger than [`Limits::max_entry_bytes`].
    Oversize,
    /// Not a regular file on disk.
    NotAFileOnDisk,
}

impl Skip {
    /// The reason, for logs.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Skip::Directory => "directory",
            Skip::NotARegularFile => "not a regular file",
            Skip::UnsafePath => "unsafe path",
            Skip::Encrypted => "encrypted",
            Skip::UnsupportedCompression => "unsupported compression",
            Skip::Oversize => "oversize",
            Skip::NotAFileOnDisk => "not a file on disk",
        }
    }
}

/// What one scan saw.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Entries handed to the callback.
    pub delivered: u64,
    /// Entries that were skipped, with the reason.
    pub skipped: Vec<(String, Skip)>,
    /// Bytes read in total.
    pub bytes: u64,
}

/// The kind of source, decided from the path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// A ZIP archive.
    Zip,
    /// A tar archive, optionally gzip-compressed as a whole.
    Tar,
    /// An extracted directory.
    Directory,
}

impl Source {
    /// Decide the kind from the content, then from the name (protocol
    /// §5.5: an archive may travel repacked and under another name).
    ///
    /// A directory is a tree. A file starting with a ZIP or gzip magic, or
    /// holding `ustar` at offset 257, is recognised whatever its name;
    /// otherwise `.zip` means ZIP and everything else is treated as tar,
    /// which fails cleanly if it is neither.
    #[must_use]
    pub fn of(path: &Path) -> Self {
        if path.is_dir() {
            return Source::Directory;
        }
        if let Some(source) = Source::sniff(path) {
            return source;
        }
        let name = path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().to_lowercase());
        if has_extension(&name, "zip") {
            Source::Zip
        } else {
            Source::Tar
        }
    }

    /// The archive kind of a file from its content alone, or `None` when it
    /// does not look like an archive: what a scan of a whole volume
    /// directory uses to tell archives from plain files (protocol §6.1).
    #[must_use]
    pub fn sniff(path: &Path) -> Option<Self> {
        let mut file = File::open(path).ok()?;
        let mut head = [0u8; 512];
        let read = file.read(&mut head).ok()?;
        let head = &head[..read];
        if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") {
            return Some(Source::Zip);
        }
        if head.starts_with(&[0x1f, 0x8b]) || (head.len() >= 262 && &head[257..262] == b"ustar") {
            return Some(Source::Tar);
        }
        None
    }
}

/// An entry being offered to the callback.
pub struct Entry<'a> {
    path: String,
    declared_size: u64,
    reader: BoundedReader<&'a mut dyn Read>,
}

impl Entry<'_> {
    /// The entry's path as stored, after the path-safety checks.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The size the archive declares, or `0` when it declares none.
    #[must_use]
    pub fn declared_size(&self) -> u64 {
        self.declared_size
    }

    /// Whether the entry turned out to be larger than the limit. Callers
    /// must check this before trusting what they read.
    #[must_use]
    pub fn oversize(&self) -> bool {
        self.reader.overflowed
    }

    /// Read the whole entry into `out`, up to the limit.
    ///
    /// # Errors
    /// Returns an error if the underlying reader fails.
    pub fn read_to_end(&mut self, out: &mut Vec<u8>) -> io::Result<()> {
        self.reader.read_to_end(out)?;
        Ok(())
    }

    /// Stream the entry to `sink`, up to the limit.
    ///
    /// # Errors
    /// Returns an error if the underlying reader or `sink` fails.
    pub fn stream(&mut self, mut sink: impl FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = self.reader.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            sink(&buf[..n])?;
        }
    }
}

/// An entry reads like any stream, up to the limit; check
/// [`Entry::oversize`] once it is exhausted.
impl Read for Entry<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

/// Scan one source, offering every plain file to `sink`.
///
/// # Errors
/// Returns an error if the source cannot be opened or read.
pub fn scan(
    source: &Path,
    limits: Limits,
    sink: impl FnMut(&mut Entry<'_>) -> io::Result<()>,
) -> io::Result<Summary> {
    match Source::of(source) {
        Source::Zip => scan_zip(source, limits, sink),
        Source::Tar => scan_tar(source, limits, sink),
        Source::Directory => scan_directory(source, limits, sink),
    }
}

/// Scan a ZIP archive.
///
/// # Errors
/// Returns an error if the archive cannot be opened or read.
pub fn scan_zip(
    path: &Path,
    limits: Limits,
    mut sink: impl FnMut(&mut Entry<'_>) -> io::Result<()>,
) -> io::Result<Summary> {
    let file = File::open(path)?;
    let mut archive = zip::ZipArchive::new(file).map_err(zip_err)?;
    let mut summary = Summary::default();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(zip_err)?;
        let raw_name = entry.name().map_err(zip_err)?.to_string();
        let skip = if entry.is_dir() {
            Some(Skip::Directory)
        } else if entry.encrypted() {
            Some(Skip::Encrypted)
        } else if is_symlink_mode(entry.unix_mode()) {
            Some(Skip::NotARegularFile)
        } else {
            match entry.compression() {
                zip::CompressionMethod::Stored | zip::CompressionMethod::Deflated => None,
                _ => Some(Skip::UnsupportedCompression),
            }
        };
        if let Some(reason) = skip {
            summary.skipped.push((raw_name, reason));
            continue;
        }
        let Some(path) = safe_relative_path(&raw_name) else {
            summary.skipped.push((raw_name, Skip::UnsafePath));
            continue;
        };
        let declared_size = entry.size();
        let mut entry = Entry {
            path: path.clone(),
            declared_size,
            reader: BoundedReader::new(&mut entry, limits.max_entry_bytes),
        };
        sink(&mut entry)?;
        let oversize = entry.oversize();
        let read = entry.reader.read_bytes;
        summary.bytes += read;
        if oversize {
            summary.skipped.push((path, Skip::Oversize));
        } else {
            summary.delivered += 1;
        }
    }
    Ok(summary)
}

/// Scan a tar archive, gzip-compressed or not.
///
/// # Errors
/// Returns an error if the archive cannot be opened or read.
pub fn scan_tar(
    path: &Path,
    limits: Limits,
    mut sink: impl FnMut(&mut Entry<'_>) -> io::Result<()>,
) -> io::Result<Summary> {
    let file = File::open(path)?;
    let name = path
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().to_lowercase());
    if has_extension(&name, "gz") || has_extension(&name, "tgz") {
        scan_tar_reader(GzDecoder::new(file), limits, &mut sink)
    } else {
        scan_tar_reader(file, limits, &mut sink)
    }
}

fn scan_tar_reader(
    reader: impl Read,
    limits: Limits,
    sink: &mut impl FnMut(&mut Entry<'_>) -> io::Result<()>,
) -> io::Result<Summary> {
    let mut archive = tar::Archive::new(reader);
    let mut summary = Summary::default();
    for item in archive.entries()? {
        let mut tar_entry = item?;
        let header = tar_entry.header();
        let raw_name = String::from_utf8_lossy(&header.path_bytes()).to_string();
        let kind = header.entry_type();
        let skip = if kind.is_dir() {
            Some(Skip::Directory)
        } else if !kind.is_file() {
            Some(Skip::NotARegularFile)
        } else {
            None
        };
        if let Some(reason) = skip {
            summary.skipped.push((raw_name, reason));
            continue;
        }
        let Some(path) = safe_relative_path(&raw_name) else {
            summary.skipped.push((raw_name, Skip::UnsafePath));
            continue;
        };
        let declared_size = header.size().unwrap_or(0);
        let mut entry = Entry {
            path: path.clone(),
            declared_size,
            reader: BoundedReader::new(&mut tar_entry, limits.max_entry_bytes),
        };
        sink(&mut entry)?;
        let oversize = entry.oversize();
        let read = entry.reader.read_bytes;
        summary.bytes += read;
        if oversize {
            summary.skipped.push((path, Skip::Oversize));
        } else {
            summary.delivered += 1;
        }
    }
    Ok(summary)
}

/// Scan an extracted directory.
///
/// # Errors
/// Returns an error if the directory cannot be read.
pub fn scan_directory(
    root: &Path,
    limits: Limits,
    mut sink: impl FnMut(&mut Entry<'_>) -> io::Result<()>,
) -> io::Result<Summary> {
    let mut summary = Summary::default();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((path, relative)) = stack.pop() {
        for item in std::fs::read_dir(&path)? {
            let item = item?;
            let name = item.file_name().to_string_lossy().to_string();
            if name.starts_with(".tmp-") {
                continue;
            }
            let child_relative = if relative.is_empty() {
                name.clone()
            } else {
                format!("{relative}/{name}")
            };
            let file_type = item.file_type()?;
            if file_type.is_dir() {
                stack.push((item.path(), child_relative));
                continue;
            }
            if !file_type.is_file() {
                summary.skipped.push((child_relative, Skip::NotAFileOnDisk));
                continue;
            }
            let Some(safe) = safe_relative_path(&child_relative) else {
                summary.skipped.push((child_relative, Skip::UnsafePath));
                continue;
            };
            let mut file = File::open(item.path())?;
            let declared_size = file.metadata().map_or(0, |meta| meta.len());
            let mut entry = Entry {
                path: safe.clone(),
                declared_size,
                reader: BoundedReader::new(&mut file, limits.max_entry_bytes),
            };
            sink(&mut entry)?;
            let oversize = entry.oversize();
            let read = entry.reader.read_bytes;
            summary.bytes += read;
            if oversize {
                summary.skipped.push((safe, Skip::Oversize));
            } else {
                summary.delivered += 1;
            }
        }
    }
    // A deterministic order, whatever the file system returns.
    summary
        .skipped
        .sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.as_str().cmp(b.1.as_str())));
    Ok(summary)
}

/// A relative path that is safe to match against a logical path.
///
/// Rejects absolute paths, `..` and `.` segments, backslashes and NUL.
#[must_use]
pub fn safe_relative_path(text: &str) -> Option<String> {
    if text.is_empty() || text.contains('\0') || text.contains('\\') {
        return None;
    }
    let path = PathBuf::from(text);
    if path.is_absolute() {
        return None;
    }
    let mut out: Vec<&str> = Vec::new();
    for segment in text.split('/') {
        match segment {
            "" | "." => {}
            ".." => return None,
            other => {
                // A Windows drive prefix such as `C:` never appears in a
                // logical path.
                if other.contains(':') {
                    return None;
                }
                out.push(other);
            }
        }
    }
    if out.is_empty() {
        return None;
    }
    Some(out.join("/"))
}

/// Whether `name` ends in `.{extension}`, ignoring case.
fn has_extension(name: &str, extension: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, found)| found.eq_ignore_ascii_case(extension))
}

/// Whether a ZIP `unix_mode` marks a symlink.
fn is_symlink_mode(mode: Option<u32>) -> bool {
    const S_IFMT: u32 = 0o170_000;
    const S_IFLNK: u32 = 0o120_000;
    mode.is_some_and(|mode| mode & S_IFMT == S_IFLNK)
}

/// A reader that yields at most `limit` bytes and notices when there is
/// more.
struct BoundedReader<R: Read> {
    inner: R,
    remaining: u64,
    overflowed: bool,
    read_bytes: u64,
}

impl<R: Read> BoundedReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            remaining: limit,
            overflowed: false,
            read_bytes: 0,
        }
    }
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            // One probe tells us whether the entry is larger than allowed.
            let mut probe = [0u8; 1];
            if self.inner.read(&mut probe)? > 0 {
                self.overflowed = true;
            }
            return Ok(0);
        }
        let want = buf
            .len()
            .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..want])?;
        self.remaining -= n as u64;
        self.read_bytes += n as u64;
        Ok(n)
    }
}

fn zip_err(error: zip::result::ZipError) -> io::Error {
    match error {
        zip::result::ZipError::Io(error) => error,
        other => io::Error::new(io::ErrorKind::InvalidData, other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::ArchiveFormat;
    use crate::writer::ArchiveWriter;
    use std::io::Write;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agm-read-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn limits() -> Limits {
        Limits {
            max_entry_bytes: 1024 * 1024,
        }
    }

    /// A sink that collects every entry into a map.
    fn collect(
        into: &mut std::collections::BTreeMap<String, Vec<u8>>,
    ) -> impl FnMut(&mut Entry<'_>) -> io::Result<()> + '_ {
        move |entry| {
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            if !entry.oversize() {
                into.insert(entry.path().to_string(), bytes);
            }
            Ok(())
        }
    }

    #[test]
    fn scans_an_intact_zip() {
        let dir = temp_dir("zip");
        let path = dir.join("v.zip");
        let mut writer = ArchiveWriter::create(&path, ArchiveFormat::Zip).unwrap();
        writer.add("files/aa/bb-one.txt", b"first entry").unwrap();
        writer.add("files/cc/dd-two.bin", b"second entry").unwrap();
        writer.finish().unwrap();
        let mut found = std::collections::BTreeMap::new();
        let summary = scan(&path, limits(), collect(&mut found)).unwrap();
        assert_eq!(summary.delivered, 2);
        assert_eq!(summary.skipped, Vec::new());
        assert_eq!(found["files/aa/bb-one.txt"], b"first entry");
        assert_eq!(found["files/cc/dd-two.bin"], b"second entry");
    }

    #[test]
    fn scans_an_edited_zip() {
        // Entry removal is a legitimate transit change (protocol §5.5).
        let dir = temp_dir("zip-edited");
        let path = dir.join("v.zip");
        let mut writer = ArchiveWriter::create(&path, ArchiveFormat::Zip).unwrap();
        writer.add("files/aa/bb-keep.txt", b"keep").unwrap();
        writer.add("files/cc/dd-drop.txt", b"drop").unwrap();
        writer.finish().unwrap();
        // Rewrite the archive without the second entry.
        let mut rewriter =
            ArchiveWriter::create(dir.join("edited.zip"), ArchiveFormat::Zip).unwrap();
        let mut archive = zip::ZipArchive::new(File::open(&path).unwrap()).unwrap();
        let mut keep = Vec::new();
        archive
            .by_name("files/aa/bb-keep.txt")
            .unwrap()
            .read_to_end(&mut keep)
            .unwrap();
        rewriter.add("files/aa/bb-keep.txt", &keep).unwrap();
        rewriter.finish().unwrap();
        let mut found = std::collections::BTreeMap::new();
        let summary = scan(&dir.join("edited.zip"), limits(), collect(&mut found)).unwrap();
        assert_eq!(summary.delivered, 1);
        assert_eq!(found.len(), 1);
        assert!(found.contains_key("files/aa/bb-keep.txt"));
    }

    #[test]
    fn scans_an_extracted_directory() {
        let dir = temp_dir("tree");
        let volume = dir.join("agm-x-v1");
        std::fs::create_dir_all(volume.join("payload")).unwrap();
        std::fs::write(volume.join("volume.json"), b"{}").unwrap();
        std::fs::write(volume.join("payload/one.txt"), b"one").unwrap();
        std::fs::create_dir_all(volume.join("meta")).unwrap();
        std::fs::write(volume.join("meta/two.txt"), b"two").unwrap();
        let mut found = std::collections::BTreeMap::new();
        let summary = scan(&volume, limits(), collect(&mut found)).unwrap();
        assert_eq!(summary.delivered, 3);
        assert_eq!(found["volume.json"], b"{}");
        assert_eq!(found["payload/one.txt"], b"one");
        assert_eq!(found["meta/two.txt"], b"two");
        // Paths are relative to the scanned root.
        assert!(found.keys().all(|key| !key.starts_with('/')));
    }

    #[test]
    fn scans_tar_and_tar_gz() {
        let dir = temp_dir("tar");
        let path = dir.join("v.tar");
        let mut writer = ArchiveWriter::create(&path, ArchiveFormat::Tar).unwrap();
        writer.add("files/aa/bb-one.txt", b"tar entry").unwrap();
        writer.finish().unwrap();
        let mut found = std::collections::BTreeMap::new();
        let summary = scan(&path, limits(), collect(&mut found)).unwrap();
        assert_eq!(summary.delivered, 1);
        assert_eq!(found["files/aa/bb-one.txt"], b"tar entry");

        // The same tar, gzipped as a whole (protocol §5.5 accepts it).
        let gz = dir.join("v.tar.gz");
        let mut encoder =
            flate2::write::GzEncoder::new(File::create(&gz).unwrap(), flate2::Compression::fast());
        encoder.write_all(&std::fs::read(&path).unwrap()).unwrap();
        encoder.finish().unwrap();
        let mut found = std::collections::BTreeMap::new();
        let summary = scan(&gz, limits(), collect(&mut found)).unwrap();
        assert_eq!(summary.delivered, 1);
        assert_eq!(found["files/aa/bb-one.txt"], b"tar entry");
    }

    #[test]
    fn traversal_and_odd_paths_are_skipped() {
        let dir = temp_dir("traversal");
        let path = dir.join("evil.zip");
        {
            let file = File::create(&path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            for name in ["../escape.txt", "/absolute.txt", "ok/fine.txt"] {
                writer.start_file(name, options).unwrap();
                writer.write_all(b"x").unwrap();
            }
            writer.finish().unwrap();
        }
        let mut found = std::collections::BTreeMap::new();
        let summary = scan(&path, limits(), collect(&mut found)).unwrap();
        assert_eq!(summary.delivered, 1);
        assert!(found.contains_key("ok/fine.txt"));
        let skipped: Vec<&str> = summary.skipped.iter().map(|(p, _)| p.as_str()).collect();
        assert!(skipped.contains(&"../escape.txt"), "{skipped:?}");
        assert!(skipped.contains(&"/absolute.txt"), "{skipped:?}");
    }

    #[test]
    fn symlinks_in_tar_are_skipped() {
        let dir = temp_dir("symlink");
        let path = dir.join("v.tar");
        {
            let file = File::create(&path).unwrap();
            let mut builder = tar::Builder::new(file);
            let mut header = tar::Header::new_gnu();
            header.set_size(4);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();
            builder
                .append_data(&mut header, "files/aa/bb-real.txt", &b"data"[..])
                .unwrap();
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_mode(0o777);
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_link_name("files/aa/bb-real.txt").unwrap();
            header.set_cksum();
            builder
                .append_data(&mut header, "files/aa/bb-link.txt", &b""[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let mut found = std::collections::BTreeMap::new();
        let summary = scan(&path, limits(), collect(&mut found)).unwrap();
        assert_eq!(summary.delivered, 1);
        assert!(found.contains_key("files/aa/bb-real.txt"));
        assert!(summary.skipped.iter().any(
            |(path, reason)| path == "files/aa/bb-link.txt" && *reason == Skip::NotARegularFile
        ));
    }

    #[test]
    fn oversize_entries_are_not_delivered() {
        let dir = temp_dir("oversize");
        let path = dir.join("v.zip");
        let mut writer = ArchiveWriter::create(&path, ArchiveFormat::Zip).unwrap();
        writer.add("files/aa/bb-big.bin", &vec![0u8; 4096]).unwrap();
        writer.finish().unwrap();
        let mut found = std::collections::BTreeMap::new();
        let summary = scan(
            &path,
            Limits {
                max_entry_bytes: 1024,
            },
            collect(&mut found),
        )
        .unwrap();
        assert_eq!(summary.delivered, 0);
        assert!(found.is_empty());
        assert!(
            summary
                .skipped
                .iter()
                .any(|(_, reason)| *reason == Skip::Oversize)
        );
    }

    #[test]
    fn a_streamed_entry_is_capped_at_the_limit() {
        let dir = temp_dir("stream");
        let path = dir.join("v.zip");
        let mut writer = ArchiveWriter::create(&path, ArchiveFormat::Zip).unwrap();
        writer.add("files/aa/bb-big.bin", &vec![7u8; 5000]).unwrap();
        writer.finish().unwrap();
        let mut total = 0u64;
        let mut oversize = false;
        let summary = scan(
            &path,
            Limits {
                max_entry_bytes: 1000,
            },
            |entry| {
                entry.stream(|chunk| {
                    total += chunk.len() as u64;
                    Ok(())
                })?;
                oversize = entry.oversize();
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(total, 1000, "the reader must stop at the limit");
        assert!(oversize);
        assert_eq!(summary.delivered, 0);
        assert_eq!(summary.bytes, 1000);
    }

    #[test]
    fn a_broken_archive_is_an_error() {
        let dir = temp_dir("broken");
        let path = dir.join("broken.zip");
        std::fs::write(&path, b"this is not a zip file").unwrap();
        let result = scan(&path, limits(), |_| Ok(()));
        assert!(result.is_err());
    }

    #[test]
    fn safe_paths_are_relative_and_simple() {
        assert_eq!(safe_relative_path("a/b.txt").as_deref(), Some("a/b.txt"));
        assert_eq!(safe_relative_path("./a//b.txt").as_deref(), Some("a/b.txt"));
        for bad in [
            "", "/abs", "../up", "a/../b", "a\\b", "a\0b", "C:/x", ".", "..",
        ] {
            assert_eq!(safe_relative_path(bad), None, "{bad:?} accepted");
        }
    }

    #[test]
    fn source_kind_comes_from_the_path() {
        let dir = temp_dir("kind");
        assert_eq!(Source::of(&dir), Source::Directory);
        assert_eq!(Source::of(&dir.join("v.zip")), Source::Zip);
        assert_eq!(Source::of(&dir.join("v.tar")), Source::Tar);
        assert_eq!(Source::of(&dir.join("v.tar.gz")), Source::Tar);
        assert_eq!(Source::of(&dir.join("v.tgz")), Source::Tar);
    }
}
