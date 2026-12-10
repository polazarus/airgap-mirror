//! Readable file names inside a volume (protocol §5.2, §5.8).
//!
//! Scanners and file-type policies look at names, so every blob in a
//! volume has exactly one readable name with a familiar extension. The
//! logical path is
//!
//! - `files/<hh>/<h12>-<name>` for a payload blob, or
//! - `meta/<hh>/<h12>-<name>` for a structural blob,
//!
//! where `<hh>` is the first two hex digits of the blob hash and `<h12>`
//! the next twelve. The name is the last segment of the blob's first
//! served path, sanitised for exFAT, NTFS and ISO 9660 + Joliet.

use crate::store::Hash;

/// How a payload travels: byte-exact, or as a git bundle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    /// A payload blob: `files/…`.
    Payload,
    /// A structural blob: `meta/…`.
    Structural,
}

impl Category {
    fn directory(self) -> &'static str {
        match self {
            Category::Payload => "files",
            Category::Structural => "meta",
        }
    }
}

/// The longest file name, in characters (Joliet).
pub const MAX_FILE_NAME: usize = 64;

/// The longest path inside a volume, in characters.
pub const MAX_PATH: usize = 200;

/// The deepest path inside a volume, in levels.
pub const MAX_DEPTH: usize = 8;

/// The longest extraction-directory prefix a path must still fit with.
pub const MAX_EXTRACTION_PREFIX: usize = 40;

/// The characters a name may consist of (protocol §5.8).
fn is_allowed(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-')
}

/// The names Windows reserves, case-insensitively (protocol §5.2).
const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// The logical path of `hash` in a volume (protocol §5.2).
///
/// `raw_name` is the last segment of the blob's first served path;
/// `source_extension` is the source type's default extension (without the
/// dot), used when the name has none; `is_text` says whether the content
/// is valid UTF-8 text, which decides between `.txt` and `.bin` for a
/// name without an extension and without a source default.
#[must_use]
pub fn logical_path(
    category: Category,
    hash: &Hash,
    raw_name: &str,
    source_extension: Option<&str>,
    is_text: bool,
) -> String {
    let hex = hash.to_hex();
    let name = readable_name(raw_name, source_extension, is_text);
    let prefix = format!("{}-", &hex[2..14]);
    let file_name = fit_with_extension(&prefix, &name);
    format!("{}/{}/{file_name}", category.directory(), &hex[..2])
}

/// The logical path of a git bundle in a volume (protocol §5.2):
/// `git/<hh>/<h12>-<repo>.bundle`, where `<repo>` is the last path segment
/// of the repository, e.g. `tokio` for `github.com/tokio-rs/tokio`.
#[must_use]
pub fn git_bundle_path(hash: &Hash, repo: &str) -> String {
    let hex = hash.to_hex();
    let last = repo.rsplit('/').next().unwrap_or(repo);
    let last = last.strip_suffix(".git").unwrap_or(last);
    let name = readable_name(last, Some("bundle"), false);
    let prefix = format!("{}-", &hex[2..14]);
    format!("git/{}/{}", &hex[..2], fit_with_extension(&prefix, &name))
}
#[must_use]
pub fn readable_name(raw_name: &str, source_extension: Option<&str>, is_text: bool) -> String {
    let segment = raw_name.rsplit('/').next().unwrap_or_default();
    // Characters outside the allowed set become `_`; this also replaces
    // percent escapes and spaces.
    let mut name: String = segment
        .chars()
        .map(|c| match c {
            c if c.is_ascii() && is_allowed(c as u8) => c,
            _ => '_',
        })
        .collect();
    // Trailing dots and spaces are not allowed on NTFS.
    while name.ends_with('.') || name.ends_with(' ') {
        name.pop();
    }
    if name.is_empty() {
        name.push('_');
    }
    if has_extension(&name) {
        return escape_reserved(&name);
    }
    let extension = match source_extension {
        Some(extension) => extension.trim_start_matches('.').to_string(),
        None if is_text => "txt".to_string(),
        None => "bin".to_string(),
    };
    let extension: String = extension
        .chars()
        .filter(|c| c.is_ascii() && is_allowed(*c as u8))
        .collect();
    if extension.is_empty() {
        name.push_str(".bin");
    } else {
        name.push('.');
        name.push_str(&extension);
    }
    escape_reserved(&name)
}

/// Whether `name` has an extension: a dot that is not the first character
/// and is followed by at least one character.
fn has_extension(name: &str) -> bool {
    match name.rfind('.') {
        Some(index) => index > 0 && index + 1 < name.len(),
        None => false,
    }
}

/// Prefix Windows reserved names with `_` (protocol §5.2).
fn escape_reserved(name: &str) -> String {
    let stem = name.split('.').next().unwrap_or(name);
    if RESERVED
        .iter()
        .any(|reserved| reserved.eq_ignore_ascii_case(stem))
    {
        format!("_{name}")
    } else {
        name.to_string()
    }
}

/// Cut `<prefix><name>` to [`MAX_FILE_NAME`], keeping the extension.
fn fit_with_extension(prefix: &str, name: &str) -> String {
    let full = format!("{prefix}{name}");
    if full.chars().count() <= MAX_FILE_NAME {
        return full;
    }
    // Split the trailing extension, if any.
    let (stem, extension) = match name.rfind('.') {
        Some(index) if index > 0 => (&name[..index], &name[index..]),
        _ => (name, ""),
    };
    let room = MAX_FILE_NAME.saturating_sub(prefix.len() + extension.len());
    let mut stem: String = stem.chars().take(room).collect();
    stem = stem.trim_end_matches('.').to_string();
    format!("{prefix}{stem}{extension}")
}

/// Whether `path` is an acceptable path inside a volume: at most
/// [`MAX_PATH`] characters, at most [`MAX_DEPTH`] levels, ASCII
/// `[A-Za-z0-9._+-]` per segment, no empty or dot segments, no reserved
/// name, and no trailing dot or space.
#[must_use]
pub fn is_volume_path(path: &str) -> bool {
    if path.is_empty() || path.chars().count() > MAX_PATH {
        return false;
    }
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() > MAX_DEPTH {
        return false;
    }
    segments.iter().all(|segment| {
        !segment.is_empty()
            && segment.bytes().all(is_allowed)
            && !segment.ends_with('.')
            && !segment.starts_with('.')
            && !RESERVED.iter().any(|reserved| {
                reserved.eq_ignore_ascii_case(segment.split('.').next().unwrap_or(segment))
            })
    }) && path.chars().count().saturating_add(MAX_EXTRACTION_PREFIX) <= MAX_PATH
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash() -> Hash {
        // 0011 2233 4455 6677 …
        let mut bytes = [0u8; 32];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::try_from(i).unwrap_or(0).wrapping_mul(0x11);
        }
        Hash::from_bytes(bytes)
    }

    #[test]
    fn payload_paths_use_the_hash_prefix_and_readable_name() {
        let path = logical_path(
            Category::Payload,
            &hash(),
            "serde-1.0.210.crate",
            None,
            false,
        );
        assert_eq!(path, "files/00/112233445566-serde-1.0.210.crate");
        let path = logical_path(
            Category::Structural,
            &hash(),
            "InRelease",
            Some("txt"),
            true,
        );
        assert_eq!(path, "meta/00/112233445566-InRelease.txt");
    }

    #[test]
    fn names_are_sanitised_for_ntfs_and_exfat() {
        assert_eq!(
            readable_name("libc-0.2.1.crate", None, false),
            "libc-0.2.1.crate"
        );
        assert_eq!(readable_name("with space", None, true), "with_space.txt");
        assert_eq!(readable_name("a:b*c?", None, true), "a_b_c_.txt");
        assert_eq!(readable_name("café", None, true), "caf_.txt");
        assert_eq!(readable_name("trailing...", None, true), "trailing.txt");
        // Dots and spaces in odd places never leave a trailing dot, and
        // every character stays in the allowed set.
        let odd = readable_name("dot.space. . ", None, false);
        assert!(odd.bytes().all(is_allowed), "{odd}");
        assert!(!odd.ends_with('.') && !odd.ends_with(' '), "{odd}");
        assert_eq!(readable_name("", None, true), "_.txt");
        assert_eq!(readable_name("dir/", None, true), "_.txt");
    }

    #[test]
    fn reserved_names_are_prefixed() {
        assert_eq!(readable_name("CON", None, true), "_CON.txt");
        assert_eq!(readable_name("con.txt", None, true), "_con.txt");
        assert_eq!(readable_name("NUL", None, false), "_NUL.bin");
        assert_eq!(readable_name("com1.log", None, false), "_com1.log");
        assert_eq!(readable_name("console.txt", None, true), "console.txt");
    }

    #[test]
    fn missing_extensions_come_from_the_source_or_the_content() {
        // The source type's default wins.
        assert_eq!(readable_name("config", Some("json"), true), "config.json");
        // Otherwise text or binary decides.
        assert_eq!(readable_name("Packages", None, true), "Packages.txt");
        assert_eq!(readable_name("blob", None, false), "blob.bin");
        // An existing extension is kept.
        assert_eq!(readable_name("Packages.gz", None, true), "Packages.gz");
        // A leading dot is not an extension separator, so the name gets
        // the content extension like any other.
        assert_eq!(readable_name(".agm-names", None, true), ".agm-names.txt");
    }

    #[test]
    fn git_bundles_use_the_repository_name() {
        let path = git_bundle_path(&hash(), "github.com/tokio-rs/tokio");
        assert_eq!(path, "git/00/112233445566-tokio.bundle");
        // A `.git` suffix and an odd name are normalised like any other.
        let path = git_bundle_path(&hash(), "git.example.org/team/repo.git");
        assert_eq!(path, "git/00/112233445566-repo.bundle");
        let path = git_bundle_path(&hash(), "host/with space");
        assert_eq!(path, "git/00/112233445566-with_space.bundle");
        assert!(is_volume_path(&path), "{path} rejected");
    }

    #[test]
    fn long_names_are_cut_keeping_the_extension() {
        let long = format!("{}.crate", "x".repeat(100));
        // `readable_name` keeps the whole served name; the 64-character
        // limit applies to `<h12>-<name>` in the logical path.
        let name = readable_name(&long, None, false);
        assert!(name.to_lowercase().ends_with(".crate"));
        let path = logical_path(Category::Payload, &hash(), &long, None, false);
        let file_name = path.rsplit('/').next().unwrap();
        assert_eq!(file_name.chars().count(), MAX_FILE_NAME);
        assert!(file_name.to_lowercase().ends_with(".crate"));
    }

    #[test]
    fn paths_fit_media_limits() {
        let long = format!("{}.crate", "y".repeat(200));
        let path = logical_path(Category::Payload, &hash(), &long, None, false);
        assert!(path.chars().count() <= MAX_PATH);
        assert!(path.split('/').count() <= MAX_DEPTH);
        assert!(is_volume_path(&path), "{path} rejected");
        assert!(is_volume_path("files/00/112233445566-name.crate"));
        assert!(is_volume_path("meta/0001.zip"));
    }

    #[test]
    fn volume_paths_reject_escapes_and_odd_shapes() {
        for bad in [
            "",
            "/abs",
            "a//b",
            "a/../b",
            "a/./b",
            "a\\b",
            "with space",
            "CON",
            "dir/NUL.txt",
            "trailing./x",
            ".hidden/x",
            &"x".repeat(170),
        ] {
            assert!(!is_volume_path(bad), "{bad:?} accepted");
        }
        // Too many levels.
        let deep = "a/b/c/d/e/f/g/h/i";
        assert!(!is_volume_path(deep));
    }
}
