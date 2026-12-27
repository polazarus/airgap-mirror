//! The site side of `agm` (DESIGN §11.2, R67): what runs on an offline
//! site and on the media between, as a library the binary calls and prints.
//!
//! - setting a site up (`site`: `agm init`, its CA, `agm serve`, the
//!   wishlist from an access log), its trust store, groups and policy
//!   (`trust`) and the trust chain volumes carry (`trust_chain`);
//! - importing volumes (`import`), from a landing directory (`watch`),
//!   checked against an operator's digest (`volume`);
//! - the store's repositories (`state`: subscriptions, status, holes,
//!   activation), what holes break (`holes`) and the validity of apt
//!   suites (`validity`);
//! - the static tree and its web server configuration (`static_tree`,
//!   `web_config`), the bootstrap directory and self-update (`bootstrap`);
//! - media: copies, parts and ISO images (`copy`, `media`), and backups of
//!   the store (`backup`).
//!
//! Errors are typed ([`Error`]); the binary turns them into messages.

pub mod access_log;
pub mod backup;
pub mod bootstrap;
pub mod copy;
mod error;
pub mod holes;
pub mod import;
pub mod imports;
pub mod media;
pub mod report;
pub mod review;
pub mod scan;
pub mod site;
pub mod state;
pub mod static_tree;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod trust;
pub mod trust_chain;
pub mod validity;
pub mod volume;
pub mod watch;
pub mod web_config;
pub mod wish;

pub use error::Error;

/// The trust store document below the offline store directory.
pub const TRUST_FILE: &str = "trust.json";

/// The manifest of a volume: the file `volume.json.sig` signs (protocol §9.1).
pub const VOLUME_FILE: &str = "volume.json";

/// The largest [`VOLUME_FILE`] read by default: 4 GiB, about 25 million
/// files at 160 bytes each (protocol §6.1, R77). `agm import
/// --max-manifest` sets another.
pub const DEFAULT_MAX_MANIFEST: u64 = 4 << 30;

/// The bytes of the [`VOLUME_FILE`] in `volume_dir`, refused unread past
/// `limit` (protocol §6.1, AGENTS.md: every read from transfer media is
/// bounded).
///
/// # Errors
/// Returns the message: `parse-error` when the file is larger than
/// `limit`, or why it cannot be read.
pub fn read_manifest(volume_dir: &std::path::Path, limit: u64) -> Result<Vec<u8>, String> {
    use agm_core::fsio::{BoundedError, read_bounded};
    let path = volume_dir.join(VOLUME_FILE);
    read_bounded(&path, limit).map_err(|error| match error {
        BoundedError::TooLarge { limit } => format!(
            "parse-error: {} is larger than {limit} bytes (--max-manifest)",
            path.display()
        ),
        BoundedError::Missing => format!("reading {}: no such file", path.display()),
        BoundedError::Io(error) => format!("reading {}: {error}", path.display()),
    })
}

/// Copy the [`VOLUME_FILE`] in `volume_dir` to `to`, refused past `limit`
/// as [`read_manifest`] refuses it, and synced: the import checks and
/// reads this copy, which the medium cannot change under it (R74).
///
/// # Errors
/// As [`read_manifest`], and why the copy cannot be written.
pub fn copy_manifest(
    volume_dir: &std::path::Path,
    to: &std::path::Path,
    limit: u64,
) -> Result<u64, String> {
    use agm_core::fsio::{BoundedError, copy_bounded};
    let path = volume_dir.join(VOLUME_FILE);
    copy_bounded(&path, to, limit).map_err(|error| match error {
        BoundedError::TooLarge { limit } => format!(
            "parse-error: {} is larger than {limit} bytes (--max-manifest)",
            path.display()
        ),
        BoundedError::Missing => format!("reading {}: no such file", path.display()),
        BoundedError::Io(error) => format!("copying {}: {error}", path.display()),
    })
}

/// The [`VOLUME_FILE`] at `path` parsed strictly as a stream, never past
/// `limit` bytes (R74).
///
/// # Errors
/// Returns the message: why the file cannot be opened, or why it does
/// not parse, a read past `limit` among the reasons.
pub fn parse_manifest(
    path: &std::path::Path,
    limit: u64,
) -> Result<agm_core::volume::Volume, String> {
    let file = std::fs::File::open(path)
        .map_err(|error| format!("reading {}: {error}", path.display()))?;
    let reader =
        std::io::BufReader::with_capacity(1 << 16, agm_core::fsio::Bounded::new(file, limit));
    agm_core::volume::Volume::from_reader(reader)
        .map_err(|error| format!("{}: {error}", path.display()))
}

/// The detached signature of [`VOLUME_FILE`], beside it on the medium.
pub const SIGNATURE_FILE: &str = "volume.json.sig";

/// The creation time of the newest volume signature the store accepted,
/// as RFC 3339 UTC, for the age bound (protocol §9.2).
pub const NEWEST_SIGNATURE_FILE: &str = "newest-signature";
