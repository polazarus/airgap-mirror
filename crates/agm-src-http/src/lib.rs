//! The generic HTTP source: conditional and resumable downloads, and the
//! fetch index (DESIGN §11.3; protocol §3.3).
//!
//! All I/O goes through the [`Fetcher`] trait, so this crate holds no
//! network code and its tests need no server. [`fetch`] and
//! [`fetch_resumable`] verify SHA-256 hashes and handle `304 Not
//! Modified`; [`FetchIndex`] records what the online side has mirrored and
//! can be written and read as CJSON.

pub mod downloads;
pub mod index;

pub use downloads::{
    Body, BoxBody, FetchError, FetchSpec, Fetched, Fetcher, GithubRequest, Headers, LfsRequest,
    ReadBody, fetch, fetch_resumable, read_body,
};
pub use index::Error as FetchIndexError;
pub use index::{Error, FORMAT, FetchIndex, IndexEntry};
