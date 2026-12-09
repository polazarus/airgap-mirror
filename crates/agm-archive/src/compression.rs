//! Entry compression decisions (protocol §5.4).
//!
//! The decisions are pure: no deflate is performed here. The coarse
//! entry decision ([`should_store`] / [`should_deflate`]) covers the
//! static rules (already compressed by magic bytes, or smaller than
//! [`SMALL_LIMIT`]); the sample and whole-entry rules are separate
//! pure helpers ([`sample_shrinks_below_90`], [`full_deflate_smaller`])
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

/// Magic prefixes of formats whose contents are already compressed.
const MAGIC_PREFIXES: &[&[u8]] = &[
    b"\x1f\x8b".as_slice(),           // gzip
    b"\xfd7zXZ\x00".as_slice(),       // xz
    b"\x28\xb5\x2f\xfd".as_slice(),   // zstd
    b"BZh".as_slice(),                // bzip2
    b"PK\x03\x04".as_slice(),         // zip
    b"PK\x05\x06".as_slice(),         // zip (empty archive)
    b"PK\x07\x08".as_slice(),         // zip (spanned)
    b"7z\xbc\xaf\x27\x1c".as_slice(), // 7z
    b"!<arch>".as_slice(),            // ar
    b"\xed\xa0\x8e\xdb".as_slice(),   // rpm
    b"\x89PNG\r\n\x1a\n".as_slice(),  // png
    b"\xff\xd8\xff".as_slice(),       // jpeg
    b"GIF8".as_slice(),               // gif
    b"wOF2".as_slice(),               // woff2
];

/// Whether `data` has `magic` at `offset`.
fn has_at(data: &[u8], offset: usize, magic: &[u8]) -> bool {
    data.len() >= offset + magic.len() && data[offset..].starts_with(magic)
}

/// Whether the data is a WebP (RIFF container with WEBP at offset 8).
fn is_webp(data: &[u8]) -> bool {
    has_at(data, 0, b"RIFF") && has_at(data, 8, b"WEBP")
}

/// Whether the data is an MP4 or MKV (`ftyp` at offset 4).
fn is_media(data: &[u8]) -> bool {
    has_at(data, 4, b"ftyp")
}

/// Whether `data` starts with the magic bytes of an already-compressed
/// format (protocol §5.4 rule 1). Detection is by magic bytes, not by
/// name.
#[must_use]
pub fn is_already_compressed(data: &[u8]) -> bool {
    if MAGIC_PREFIXES.iter().any(|m| data.starts_with(m)) {
        return true;
    }
    is_webp(data) || is_media(data)
}

/// Whether the entry must be stored (protocol §5.4 rules 1–2).
///
/// This is the coarse decision: an entry that is already compressed
/// (magic bytes) or smaller than [`SMALL_LIMIT`] is stored.
#[must_use]
pub fn should_store(data: &[u8]) -> bool {
    is_already_compressed(data) || data.len() < SMALL_LIMIT
}

/// Whether the entry may be deflated (protocol §5.4). This is the
/// complement of [`should_store`].
#[must_use]
pub fn should_deflate(data: &[u8]) -> bool {
    !should_store(data)
}

/// Whether the deflated sample shrinks below [`SAMPLE_FRACTION`] of the
/// sample (protocol §5.4 rule 3).
///
/// `sample` is the original sample (the first [`SAMPLE_LIMIT`] bytes of
/// the entry) and `deflated` its deflate output.
#[must_use]
pub fn sample_shrinks_below_90(sample: &[u8], deflated: &[u8]) -> bool {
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
        let magics: Vec<Vec<u8>> = vec![
            vec![0x1f, 0x8b, 0x08, 0x00],                                     // gzip
            vec![0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00],                         // xz
            vec![0x28, 0xb5, 0x2f, 0xfd],                                     // zstd
            b"BZh9".to_vec(),                                                 // bzip2
            b"PK\x03\x04".to_vec(),                                           // zip
            b"!<arch>\n".to_vec(),                                            // ar
            b"\x89PNG\r\n\x1a\n".to_vec(),                                    // png
            vec![0xff, 0xd8, 0xff],                                           // jpeg
            b"GIF8".to_vec(),                                                 // gif
            b"wOF2".to_vec(),                                                 // woff2
            vec![0x52, 0x49, 0x46, 0x46, 0, 0, 0, 0, 0x57, 0x45, 0x42, 0x50], // webp
            vec![0, 0, 0, 0, b'f', b't', b'y', b'p'],                         // mp4/mkv
            vec![0xed, 0xa0, 0x8e, 0xdb],                                     // rpm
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
    }

    #[test]
    fn already_compressed_entries_are_stored() {
        let gz = [0x1f, 0x8b, 0x08, 0x00];
        assert!(should_store(&gz));
        assert!(!should_deflate(&gz));
    }

    #[test]
    fn small_entries_are_stored() {
        assert!(should_store(b"hello"));
        assert!(should_store(&vec![b'x'; 511][..]));
        assert!(!should_store(&vec![b'x'; 512][..]));
        assert!(should_deflate(&vec![b'x'; 512][..]));
    }

    #[test]
    fn should_deflate_is_complement_of_should_store() {
        for len in [0usize, 1, 100, 512, 600, 5000] {
            let data = vec![b'x'; len];
            assert_eq!(should_deflate(&data), !should_store(&data));
        }
    }

    #[test]
    fn sample_shrinks_below_90_rule() {
        let sample = vec![0u8; 1024];
        let much_smaller = vec![0u8; 100];
        assert!(sample_shrinks_below_90(&sample, &much_smaller));
        // 922 bytes is not below 90 % of 1024 (1024 * 9 / 10 = 921.6)
        let just_below = vec![0u8; 921];
        assert!(sample_shrinks_below_90(&sample, &just_below));
        let not_below = vec![0u8; 922];
        assert!(!sample_shrinks_below_90(&sample, &not_below));
        let bigger = vec![0u8; 1000];
        assert!(!sample_shrinks_below_90(&sample, &bigger));
    }

    #[test]
    fn whole_entry_deflate_smaller_rule() {
        let data = vec![0u8; 1000];
        assert!(full_deflate_smaller(&data, &vec![0u8; 999][..]));
        assert!(!full_deflate_smaller(&data, &vec![0u8; 1000][..]));
        assert!(!full_deflate_smaller(&data, &vec![0u8; 1001][..]));
    }
}
