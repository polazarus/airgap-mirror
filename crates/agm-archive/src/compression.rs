//! Entry compression decisions (protocol §5.4).
//!
//! The decisions are pure: no deflate is performed here. The coarse
//! entry decision ([`should_store`] / [`needs_sample`]) covers the
//! static rules (already compressed by magic bytes, or smaller than
//! [`SMALL_LIMIT`]); the sample and whole-entry rules are separate
//! pure helpers ([`sample_compresses_enough`], [`full_deflate_smaller`])
//! that take the measured sample and deflated bytes.
//!
//! The writer combines them: an entry is stored if [`should_store`]
//! is true, if the sample does not shrink below [`SAMPLE_FRACTION`],
//! or if the deflated whole entry is not smaller than the input.

/// Entries under this many bytes are stored (protocol §5.4 rule 2).
pub const SMALL_LIMIT: usize = 512;

/// At most this many bytes of an entry are sampled (protocol §5.4 rule 3).
pub const SAMPLE_LIMIT: usize = 64 * 1024;

/// A deflated sample must shrink below this fraction of the sample.
pub const SAMPLE_FRACTION: (u64, u64) = (9, 10);

/// Deflate level used for samples and whole entries (protocol §5.4 notes).
pub const DEFLATE_LEVEL: u8 = 1;

/// The MIME types whose contents are already compressed
/// (protocol §5.4 rule 1). Detection is delegated to the `infer`
/// crate; this allow-list is ours.
const COMPRESSED_MIMES: &[&str] = &[
    "application/gzip",
    "application/x-xz",
    "application/zstd",
    "application/x-bzip2",
    "application/zip",
    "application/x-7z-compressed",
    "application/x-unix-archive",
    "application/vnd.debian.binary-package",
    "application/x-rpm",
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "application/font-woff",
    "video/mp4",
    "video/x-matroska",
];

/// Whether `data` is already compressed (protocol §5.4 rule 1).
///
/// Detection uses the `infer` crate and an explicit allow-list of
/// already-compressed MIME types; other recognized types (tar, ELF,
/// PDF, ...) are not compressed.
#[must_use]
pub fn is_already_compressed(data: &[u8]) -> bool {
    match infer::get(data) {
        Some(kind) => COMPRESSED_MIMES.contains(&kind.mime_type()),
        None => false,
    }
}

/// Whether the entry must be stored (protocol §5.4 rules 1–2).
///
/// This is the coarse decision: an entry that is already compressed
/// (magic bytes) or smaller than [`SMALL_LIMIT`] is stored.
#[must_use]
pub fn should_store(data: &[u8]) -> bool {
    is_already_compressed(data) || data.len() < SMALL_LIMIT
}

/// Whether the entry may be sampled for deflate (protocol §5.4).
/// This is the complement of [`should_store`].
#[must_use]
pub fn needs_sample(data: &[u8]) -> bool {
    !should_store(data)
}

/// Whether the deflated sample shrinks below [`SAMPLE_FRACTION`] of the
/// sample (protocol §5.4 rule 3).
///
/// `sample` is the original sample (the first [`SAMPLE_LIMIT`] bytes of
/// the entry) and `deflated` its deflate output.
#[must_use]
pub fn sample_compresses_enough(sample: &[u8], deflated: &[u8]) -> bool {
    // "below 90 %" means deflated * 10 < sample * 9.
    let deflated_scaled = deflated.len() as u64 * SAMPLE_FRACTION.1;
    let sample_scaled = sample.len() as u64 * SAMPLE_FRACTION.0;
    deflated_scaled < sample_scaled
}

/// Whether the deflated whole entry is smaller than the input
/// (protocol §5.4: if the result is still not smaller than the input,
/// the exporter rewinds and stores the entry instead).
#[must_use]
pub fn full_deflate_smaller(data: &[u8], deflated: &[u8]) -> bool {
    deflated.len() < data.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_match_protocol() {
        assert_eq!(SMALL_LIMIT, 512);
        assert_eq!(SAMPLE_LIMIT, 64 * 1024);
        assert_eq!(SAMPLE_FRACTION, (9, 10));
        assert_eq!(DEFLATE_LEVEL, 1);
    }

    #[test]
    fn detects_already_compressed_magics() {
        let mut deb = b"!<arch>\n".to_vec();
        deb.extend_from_slice(b"deb  ");
        deb.resize(100, 0);
        let mut rpm = vec![0xED, 0xAB, 0xEE, 0xDB];
        rpm.resize(100, 0);
        let webp: Vec<u8> = {
            let mut w = b"RIFF".to_vec();
            w.extend_from_slice(&[0, 0, 0, 0]);
            w.extend_from_slice(b"WEBP");
            w
        };
        let magics: Vec<Vec<u8>> = vec![
            vec![0x1f, 0x8b, 0x08, 0x00],                                     // gzip
            vec![0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00],                         // xz
            vec![0x28, 0xb5, 0x2f, 0xfd],                                     // zstd
            b"BZh9".to_vec(),                                                 // bzip2
            b"PK\x03\x04".to_vec(),                                           // zip
            b"!<arch>\n".to_vec(),                                            // ar
            b"\x89PNG\r\n\x1a\n".to_vec(),                                    // png
            vec![0xff, 0xd8, 0xff, 0x00],                                     // jpeg
            b"GIF8".to_vec(),                                                 // gif
            webp,                                                             // webp
            vec![0x77, 0x4F, 0x46, 0x32, 0x00, 0x01, 0x00, 0x00],             // woff2
            vec![0, 0, 0, 0, b'f', b't', b'y', b'p', b'a', b'v', b'c', b'1'], // mp4
            rpm,                                                              // rpm
            deb,                                                              // deb
            vec![0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c],                         // 7z
        ];
        for data in magics {
            assert!(is_already_compressed(&data), "magic not detected: {data:?}");
        }
    }

    #[test]
    fn text_and_empty_are_not_already_compressed() {
        assert!(!is_already_compressed(b"hello world"));
        assert!(!is_already_compressed(b""));
        assert!(!is_already_compressed(b"PK\x01\x02 not a zip"));
        // tar and ELF are recognized but not compressed.
        let tar = b"ustar\x0000".to_vec();
        assert!(!is_already_compressed(&tar));
        let elf = vec![0x7f, b'E', b'L', b'F', 0x01, 0x01, 0x01, 0x00];
        assert!(!is_already_compressed(&elf));
    }

    #[test]
    fn already_compressed_entries_are_stored() {
        let gz = [0x1f, 0x8b, 0x08, 0x00];
        assert!(should_store(&gz));
        assert!(!needs_sample(&gz));
    }

    #[test]
    fn small_entries_are_stored() {
        assert!(should_store(b"hello"));
        assert!(should_store(&vec![b'x'; 511][..]));
        assert!(!should_store(&vec![b'x'; 512][..]));
        assert!(needs_sample(&vec![b'x'; 512][..]));
    }

    #[test]
    fn needs_sample_is_complement_of_should_store() {
        for len in [0usize, 1, 100, 512, 600, 5000] {
            let data = vec![b'x'; len];
            assert_eq!(needs_sample(&data), !should_store(&data));
        }
    }

    #[test]
    fn sample_compresses_enough_rule() {
        let sample = vec![0u8; 1024];
        let much_smaller = vec![0u8; 100];
        assert!(sample_compresses_enough(&sample, &much_smaller));
        // 921 bytes is below 90 % of 1024 (1024 * 9 / 10 = 921.6)
        let just_below = vec![0u8; 921];
        assert!(sample_compresses_enough(&sample, &just_below));
        let not_below = vec![0u8; 922];
        assert!(!sample_compresses_enough(&sample, &not_below));
        let bigger = vec![0u8; 1000];
        assert!(!sample_compresses_enough(&sample, &bigger));
    }

    #[test]
    fn whole_entry_deflate_smaller_rule() {
        let data = vec![0u8; 1000];
        assert!(full_deflate_smaller(&data, &vec![0u8; 999][..]));
        assert!(!full_deflate_smaller(&data, &vec![0u8; 1000][..]));
        assert!(!full_deflate_smaller(&data, &vec![0u8; 1001][..]));
    }
}
