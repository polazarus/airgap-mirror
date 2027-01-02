//! The online side of `agm` (DESIGN §3.5, §11.2): the configuration, the
//! online directory, the two-phase sync of each upstream and its views,
//! planning snapshots and exporting channel releases, and the online
//! store's retention and verification.
//!
//! The `agm` binary parses arguments, calls this library and prints what it
//! returns; errors are typed ([`Error`]) and become messages there.

pub mod answer;
pub mod apt;
pub mod candidate;
pub mod cargo;
pub mod catch_up;
pub mod check;
pub mod config;
mod db_dump;
pub mod dir;
mod error;
pub mod gc;
mod git;
mod git_bundle;
pub mod git_lfs;
mod github_release;
use agm_core::glob;
mod http;
mod kind;
mod pypi;
mod pypi_plan;
pub mod record;
pub mod recovery;
pub mod release;
mod rustup;
pub mod statements;
pub mod sync;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod upstream;
mod uv;
pub mod verify;
pub mod widen;
pub mod wishes;

pub use agm_fetch::Engine;
pub use config::Config;
pub use dir::Online;
pub use error::{Error, FetchFailure};
