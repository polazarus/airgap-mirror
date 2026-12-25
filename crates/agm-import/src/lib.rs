//! Import core: staging, applying transitions and activation
//! (protocol §2, §4.1, §6.2, §6.3 and §7).
//!
//! An [`ImportStore`] is one offline site's store below a root directory:
//!
//! ```text
//! <root>/
//!   store/store.redb              blobs and repository histories (agm-core)
//!   store/objects/<hh>/<hex>      the large blobs
//!   staging/blobs/                blobs that are verified but not applied yet:
//!                                 a store of their own, small blobs written in batches
//!   staging/incoming/             large blobs being received
//!   staging/volumes/              the manifests of staged volumes
//!   state/<repository>.json       one repository state document each
//! ```
//!
//! [`ImportStore::stage_blob`] copies a verified blob into staging only, so a volume
//! that has not been applied leaves the repository untouched.
//! [`ImportStore::commit_staged`] moves one staged blob into the main store, and
//! [`ImportStore::apply`] commits a whole transition: every staged payload file it
//! lists, the repository history it extends and (after the commit) the
//! state document, in that order, so a crash cannot leave a blob without
//! its history or the reverse; the state document follows the commit.
//!
//! [`apply`] refuses a transition that does not start from one of the
//! repository's current bases, and ignores a replay or an older volume, so
//! a replay never rolls a repository back. [`ImportStore::activate`] makes any kept root
//! live, which is how a rollback (protocol §7.2) works; the live root is
//! kept separate from the last applied root because a root that is not
//! usable yet is held back.
//!
//! The crate is not site specific: the same root directory serves every
//! site that subscribes to the same repositories, and no clock is read.

pub use agm_core::cjson;

pub mod error;
pub mod staging;
pub mod state;

mod fsutil;
pub mod gc;
pub mod git;
pub mod import;
pub mod overlay;

pub use error::Error;
pub use import::{Applied, ImportStore, Pruned};
pub use staging::Incoming;
pub use state::{HoleRecord, RepoState};
