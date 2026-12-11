//! Media profiles (protocol §5.8): what a volume must satisfy to go on
//! exFAT, NTFS or an ISO 9660 image, and how big it may be.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use agm_core::naming::is_volume_path;
use agm_core::volume::Volume;

use crate::error::Error;
use crate::{WriteOptions, parts};

/// The largest file ISO 9660 holds in one extent, exclusive.
pub const ISO_MAX_FILE: u64 = 4 << 30;

/// The size of the parts a file of [`ISO_MAX_FILE`] or more is cut into.
pub const ISO_PART_SIZE: u64 = 2 << 30;

/// What ZIP framing and the last entry may add to an archive beyond its
/// cut, counted generously.
const ARCHIVE_SLACK: u64 = 64 << 20;

/// The named ISO capacities, in bytes of user data.
pub const ISO_CAPACITIES: [(&str, u64); 6] = [
    ("cd", 737_280_000),
    ("dvd", 4_700_372_992),
    ("dvd-dl", 8_543_666_176),
    ("bd25", 25_025_314_816),
    ("bd50", 50_050_629_632),
    ("bd100", 100_103_356_416),
];

/// A transfer medium (protocol §5.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Media {
    /// An exFAT file system, up to its free space.
    Exfat,
    /// An NTFS file system, up to its free space.
    Ntfs,
    /// An ISO 9660 image of this many bytes.
    Iso {
        /// The image's capacity in bytes.
        capacity: u64,
    },
}

impl Media {
    /// Parse `exfat`, `ntfs`, or `iso:<capacity>`, the capacity a name of
    /// [`ISO_CAPACITIES`] or a size `parse_size` reads.
    ///
    /// # Errors
    /// Returns a message for an unknown profile or capacity.
    pub fn parse(
        text: &str,
        parse_size: impl Fn(&str) -> Result<u64, String>,
    ) -> Result<Self, String> {
        match text.to_ascii_lowercase().as_str() {
            "exfat" => Ok(Self::Exfat),
            "ntfs" => Ok(Self::Ntfs),
            "iso" => Err("give the capacity: iso:cd, iso:dvd, iso:dvd-dl, iso:bd25, iso:bd50, iso:bd100 or iso:<size>".into()),
            _ => {
                let capacity = text
                    .get(..4)
                    .filter(|prefix| prefix.eq_ignore_ascii_case("iso:"))
                    .map(|_| &text[4..])
                    .ok_or_else(|| format!("unknown media {text:?}: exfat, ntfs or iso:<capacity>"))?;
                let capacity = match ISO_CAPACITIES
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(capacity))
                {
                    Some(&(_, bytes)) => bytes,
                    None => parse_size(capacity)?,
                };
                Ok(Self::Iso { capacity })
            }
        }
    }

    /// The bytes one volume may hold on this medium: an ISO's capacity
    /// less 2% for its directories (ISO 9660, Joliet and Rock Ridge), or
    /// the file system's `free` space less 1% and at least 64 MiB.
    #[must_use]
    pub fn volume_bytes(self, free: u64) -> u64 {
        match self {
            Self::Iso { capacity } => capacity - capacity / 50,
            Self::Exfat | Self::Ntfs => free.saturating_sub((free / 100).max(64 << 20)),
        }
    }

    /// Whether the volume size follows from the free space at the
    /// destination.
    #[must_use]
    pub fn sized_by_free_space(self) -> bool {
        !matches!(self, Self::Iso { .. })
    }

    /// Set what the medium needs in `options`: the parts and the media
    /// checks for ISO.
    pub fn apply(self, options: &mut WriteOptions) {
        options.media = Some(self);
        if let Self::Iso { .. } = self {
            options.part_from = ISO_MAX_FILE;
            options.part_size = ISO_PART_SIZE;
        }
    }
}

impl fmt::Display for Media {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exfat => f.write_str("exfat"),
            Self::Ntfs => f.write_str("ntfs"),
            Self::Iso { capacity } => write!(f, "iso:{capacity}"),
        }
    }
}

/// Refuse a volume whose files would break protocol §5.8 on `media`,
/// before anything is written.
///
/// The manifest's own checks already hold every path to the length, depth
/// and character rules; this adds what depends on the medium: no two
/// paths that differ only in case, part names within the rules, and on
/// ISO no file of 4 GiB or more.
pub(crate) fn check(manifest: &Volume, options: &WriteOptions, media: Media) -> Result<(), Error> {
    let refuse = |reason: String| Err(Error::Media { media, reason });
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    let paths = manifest
        .transitions
        .iter()
        .flat_map(|transition| transition.files.iter().map(|file| file.path.as_str()))
        .chain(manifest.archives.iter().map(String::as_str))
        .chain(manifest.meta.iter().map(|meta| meta.file.as_str()));
    for path in paths {
        if let Some(other) = seen.insert(path.to_ascii_lowercase(), path)
            && other != path
        {
            return refuse(format!("{other} and {path} differ only in case"));
        }
    }
    if options.part_from > 0 {
        for transition in &manifest.transitions {
            for file in &transition.files {
                if file.size < options.part_from {
                    continue;
                }
                let index =
                    u32::try_from(parts::count(file.size, options.part_size)).map_err(|_| {
                        Error::Media {
                            media,
                            reason: format!("{} needs too many parts", file.path),
                        }
                    })?;
                let last = parts::part_path(&file.path, index);
                if !is_volume_path(&last) {
                    return refuse(format!("the part name {last} breaks the path rules"));
                }
            }
        }
    }
    if let Media::Iso { .. } = media {
        let archive_bound = if options.max_archive_bytes == 0 || options.loose_above == 0 {
            u64::MAX
        } else {
            options
                .max_archive_bytes
                .saturating_add(options.loose_above)
                .saturating_add(ARCHIVE_SLACK)
        };
        if archive_bound > ISO_MAX_FILE {
            return refuse(format!(
                "an archive could reach 4 GiB: keep archive_size plus loose_above under {}",
                ISO_MAX_FILE - ARCHIVE_SLACK
            ));
        }
        if options.part_from == 0 || options.part_from > ISO_MAX_FILE {
            return refuse("files of 4 GiB or more would not be cut into parts".into());
        }
    }
    Ok(())
}

/// Check a written volume directory: on ISO, every file is under 4 GiB.
///
/// # Errors
/// Returns [`Error::Media`] naming a file of 4 GiB or more, or an I/O
/// error when the directory cannot be read.
pub fn check_written(dir: &Path, media: Media) -> Result<(), Error> {
    if !matches!(media, Media::Iso { .. }) {
        return Ok(());
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in std::fs::read_dir(&next)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.len() >= ISO_MAX_FILE {
                return Err(Error::Media {
                    media,
                    reason: format!("{} is 4 GiB or more", entry.path().display()),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(text: &str) -> Result<u64, String> {
        text.strip_suffix("MB")
            .and_then(|n| n.parse::<u64>().ok())
            .map(|n| n * 1_000_000)
            .ok_or_else(|| format!("bad size {text}"))
    }

    #[test]
    fn profiles_parse() {
        assert_eq!(Media::parse("exFAT", size), Ok(Media::Exfat));
        assert_eq!(Media::parse("ntfs", size), Ok(Media::Ntfs));
        assert_eq!(
            Media::parse("iso:dvd", size),
            Ok(Media::Iso {
                capacity: 4_700_372_992
            })
        );
        assert_eq!(
            Media::parse("iso:650MB", size),
            Ok(Media::Iso {
                capacity: 650_000_000
            })
        );
        assert!(Media::parse("iso", size).is_err());
        assert!(Media::parse("fat32", size).is_err());
        assert!(Media::parse("iso:floppy", size).is_err());
    }

    #[test]
    fn volume_sizes_leave_room_for_the_file_system() {
        let cd = Media::Iso {
            capacity: 737_280_000,
        };
        assert_eq!(cd.volume_bytes(0), 722_534_400);
        assert_eq!(Media::Exfat.volume_bytes(1 << 30), (1 << 30) - (64 << 20));
        assert_eq!(
            Media::Ntfs.volume_bytes(1_000 << 30),
            (1_000 << 30) - (10 << 30)
        );
        assert_eq!(Media::Exfat.volume_bytes(1 << 20), 0);
    }
}
