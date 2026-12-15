//! The compressions the sync reads an index in (DESIGN §11.1): xz and gz,
//! and none. bz2 is never decoded: only Debian's translations use it, and
//! they are carried, not read.

use std::fmt;
use std::io::Read;

/// The most bytes one index may decompress to: Debian's and Ubuntu's
/// largest `Packages` are under 100 MiB (`docs/refs/apt.md` §1.2).
pub const MAX_INDEX: u64 = 1 << 30;

/// Why an index could not be decompressed.
#[derive(Debug)]
pub enum DecompressError {
    /// The path names a compression this crate does not read.
    Unsupported(String),
    /// The data is not valid in its compression.
    Corrupt(String),
    /// It decompresses to more than the limit.
    TooLarge(u64),
}

impl fmt::Display for DecompressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecompressError::Unsupported(path) => {
                write!(f, "{path}: not a compression agm reads (xz, gz or none)")
            }
            DecompressError::Corrupt(error) => write!(f, "not valid compressed data: {error}"),
            DecompressError::TooLarge(limit) => {
                write!(f, "decompresses to more than {limit} bytes")
            }
        }
    }
}

impl std::error::Error for DecompressError {}

/// The bytes of the index stored at `path`, decompressed by its extension
/// (`.xz`, `.gz`, or none), at most `limit` of them.
///
/// # Errors
/// [`DecompressError`] for another extension, damaged data or more than
/// `limit` bytes.
pub fn decompress(path: &str, bytes: &[u8], limit: u64) -> Result<Vec<u8>, DecompressError> {
    let file = path.rsplit('/').next().unwrap_or(path);
    let reader: Box<dyn Read + '_> = match file.rsplit_once('.').map(|(_, ext)| ext) {
        Some("xz") => Box::new(lzma_rust2::XzReader::new(bytes, true)),
        Some("gz") => Box::new(flate2::read::MultiGzDecoder::new(bytes)),
        Some("bz2" | "lzma" | "zst" | "lz4") => {
            return Err(DecompressError::Unsupported(path.to_string()));
        }
        _ => Box::new(bytes),
    };
    let mut out = Vec::new();
    reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|error| DecompressError::Corrupt(error.to_string()))?;
    if out.len() as u64 > limit {
        return Err(DecompressError::TooLarge(limit));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn gz(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn gz_and_plain_decompress_within_the_limit() {
        let text = b"Package: curl\n".repeat(100);
        assert_eq!(decompress("Packages.gz", &gz(&text), 10_000).unwrap(), text);
        assert_eq!(decompress("main/Packages", &text, 10_000).unwrap(), text);
        assert!(matches!(
            decompress("Packages.gz", &gz(&text), 1_000),
            Err(DecompressError::TooLarge(1_000))
        ));
        assert!(matches!(
            decompress("Packages.gz", b"not gzip", 1_000),
            Err(DecompressError::Corrupt(_))
        ));
        assert!(matches!(
            decompress("Translation-de.bz2", b"", 1_000),
            Err(DecompressError::Unsupported(_))
        ));
    }

    /// `printf 'Package: curl\n' | xz -9`: the xz decoder reads what
    /// xz-utils writes.
    #[test]
    fn xz_from_xz_utils_decompresses() {
        let xz: &[u8] = include_bytes!("../tests/fixtures/hello.xz");
        assert_eq!(
            decompress("Packages.xz", xz, 1_000).unwrap(),
            b"Package: curl\n"
        );
        assert!(matches!(
            decompress("Packages.xz", &xz[..xz.len() - 4], 1_000),
            Err(DecompressError::Corrupt(_))
        ));
    }
}
