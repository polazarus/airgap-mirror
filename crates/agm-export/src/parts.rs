//! Payload files cut into parts for ISO 9660 media (protocol §5.8).
//!
//! ISO 9660 cannot hold a file of 4 GiB or more in one extent, so on ISO
//! media such a file travels as plain files beside each other:
//! `<logical path>.part001`, `.part002`, …, each of the part size but the
//! last. Nothing about the parts is signed: the joined bytes are checked
//! against the `size` and `sha256` that `volume.json` lists, so a missing
//! or damaged part makes the whole file a hole.
//!
//! A part is opaque to a scanner, so the receiving side joins parts before
//! scanning (`agm join`), or the importer joins them as it stages the file.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// The suffix of a part, before its number.
const PART: &str = ".part";

/// The digits of a part number, at least.
const DIGITS: usize = 3;

/// The name of part `index` (from 1) of `path`.
#[must_use]
pub fn part_path(path: &str, index: u32) -> String {
    format!("{path}{PART}{index:0DIGITS$}")
}

/// The file a part belongs to and its number, if `path` names a part.
#[must_use]
pub fn split_part(path: &str) -> Option<(&str, u32)> {
    let cut = path.rfind(PART)?;
    let digits = &path[cut + PART.len()..];
    if digits.len() < DIGITS || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let index: u32 = digits.parse().ok()?;
    (index >= 1 && part_path(&path[..cut], index) == path).then_some((&path[..cut], index))
}

/// How many parts of `part_size` bytes a file of `size` bytes needs.
#[must_use]
pub fn count(size: u64, part_size: u64) -> u64 {
    size.div_ceil(part_size.max(1)).max(1)
}

/// The parts of `path` found on disk, in order, as long as they run
/// 1, 2, … without a gap; `None` when there is no part 1.
#[must_use]
pub fn find(path: &Path) -> Option<Vec<PathBuf>> {
    let text = path.to_string_lossy();
    let mut found = Vec::new();
    for index in 1.. {
        let part = PathBuf::from(part_path(&text, index));
        if !part.is_file() {
            break;
        }
        found.push(part);
    }
    (!found.is_empty()).then_some(found)
}

/// The parts read one after the other, as the joined file.
pub struct Joined {
    parts: std::vec::IntoIter<PathBuf>,
    current: Option<fs::File>,
}

impl Joined {
    /// A reader over `parts`, opened one at a time.
    #[must_use]
    pub fn new(parts: Vec<PathBuf>) -> Self {
        Self {
            parts: parts.into_iter(),
            current: None,
        }
    }
}

impl Read for Joined {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.current.is_none() {
                match self.parts.next() {
                    Some(path) => self.current = Some(fs::File::open(path)?),
                    None => return Ok(0),
                }
            }
            let read = self.current.as_mut().map_or(Ok(0), |file| file.read(buf))?;
            if read > 0 || buf.is_empty() {
                return Ok(read);
            }
            self.current = None;
        }
    }
}

/// A writer that cuts what it is given into `<path>.partNNN.tmp` files of
/// `part_size` bytes; [`Cutter::finish`] renames them into place.
pub(crate) struct Cutter {
    path: String,
    part_size: u64,
    written: u64,
    current: Option<fs::File>,
    temporaries: Vec<(PathBuf, PathBuf)>,
}

impl Cutter {
    pub(crate) fn new(path: &Path, part_size: u64) -> Self {
        Self {
            path: path.to_string_lossy().into_owned(),
            part_size: part_size.max(1),
            written: 0,
            current: None,
            temporaries: Vec::new(),
        }
    }

    fn next_part(&mut self) -> io::Result<()> {
        let index = u32::try_from(self.temporaries.len() + 1).map_err(io::Error::other)?;
        let part = PathBuf::from(part_path(&self.path, index));
        let mut temporary = part.clone().into_os_string();
        temporary.push(".tmp");
        let temporary = PathBuf::from(temporary);
        self.current = Some(fs::File::create(&temporary)?);
        self.temporaries.push((temporary, part));
        Ok(())
    }

    /// Sync every part and rename it into place, and remove any part a
    /// previous, longer cut left beyond the last.
    pub(crate) fn finish(mut self) -> io::Result<()> {
        if self.temporaries.is_empty() {
            self.next_part()?;
        }
        drop(self.current.take());
        for (temporary, part) in &self.temporaries {
            fs::File::open(temporary)?.sync_all()?;
            fs::rename(temporary, part)?;
        }
        let next = u32::try_from(self.temporaries.len() + 1).map_err(io::Error::other)?;
        for index in next.. {
            let stale = PathBuf::from(part_path(&self.path, index));
            if fs::remove_file(&stale).is_err() {
                break;
            }
        }
        Ok(())
    }

    /// Remove the temporary parts after a failure.
    pub(crate) fn abandon(mut self) {
        drop(self.current.take());
        for (temporary, _) in &self.temporaries {
            let _ = fs::remove_file(temporary);
        }
    }
}

impl Write for Cutter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.current.is_none() || self.written == self.part_size {
            self.next_part()?;
            self.written = 0;
        }
        let room = usize::try_from(self.part_size - self.written).unwrap_or(usize::MAX);
        let take = buf.len().min(room);
        let file = self
            .current
            .as_mut()
            .ok_or_else(|| io::Error::other("no part"))?;
        file.write_all(&buf[..take])?;
        self.written += take as u64;
        Ok(take)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.current.as_mut().map_or(Ok(()), Write::flush)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_names_round_trip() {
        assert_eq!(part_path("files/ab/x-a.iso", 1), "files/ab/x-a.iso.part001");
        assert_eq!(part_path("a", 1234), "a.part1234");
        assert_eq!(
            split_part("files/ab/x-a.iso.part002"),
            Some(("files/ab/x-a.iso", 2))
        );
        assert_eq!(split_part("a.part1234"), Some(("a", 1234)));
        assert_eq!(split_part("a.part000"), None);
        assert_eq!(split_part("a.part01"), None);
        assert_eq!(split_part("a.part0001"), None, "not the canonical spelling");
        assert_eq!(split_part("a.part"), None);
        assert_eq!(split_part("a.iso"), None);
        assert_eq!((count(10, 4), count(8, 4), count(0, 4)), (3, 2, 1));
    }

    #[test]
    fn a_cut_file_joins_back() {
        let dir = std::env::temp_dir().join(format!("agm-parts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.bin");
        let bytes: Vec<u8> = (0..10_000u32).map(|n| (n % 251) as u8).collect();
        // A longer, earlier cut left a fourth part behind.
        fs::write(
            PathBuf::from(part_path(&path.to_string_lossy(), 4)),
            b"stale",
        )
        .unwrap();
        let mut cutter = Cutter::new(&path, 4096);
        for chunk in bytes.chunks(1000) {
            cutter.write_all(chunk).unwrap();
        }
        cutter.finish().unwrap();
        let parts = find(&path).unwrap();
        assert_eq!(parts.len(), 3);
        let sizes: Vec<u64> = parts
            .iter()
            .map(|p| fs::metadata(p).unwrap().len())
            .collect();
        assert_eq!(sizes, [4096, 4096, 1808]);
        let mut joined = Vec::new();
        Joined::new(parts).read_to_end(&mut joined).unwrap();
        assert_eq!(joined, bytes);
        // A gap ends the run.
        fs::remove_file(PathBuf::from(part_path(&path.to_string_lossy(), 2))).unwrap();
        assert_eq!(find(&path).unwrap().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
