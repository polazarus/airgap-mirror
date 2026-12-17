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
pub mod media;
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

pub use error::Error;

/// The trust store document below the offline store directory.
pub const TRUST_FILE: &str = "trust.json";

/// The manifest of a volume: the file `volume.json.sig` signs (protocol §9.1).
pub const VOLUME_FILE: &str = "volume.json";

/// The detached signature of [`VOLUME_FILE`], beside it on the medium.
pub const SIGNATURE_FILE: &str = "volume.json.sig";

/// The creation time of the newest volume signature the store accepted,
/// as RFC 3339 UTC, for the age bound (protocol §9.2).
pub const NEWEST_SIGNATURE_FILE: &str = "newest-signature";
