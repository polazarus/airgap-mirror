//! The online fetch engine (decision 39, DESIGN §3.5): one tokio runtime
//! for a whole sync, an [`agm_src_http::Fetcher`] on it, and the limits on
//! what is in flight, per host and over all. With the `http` feature, the
//! HTTPS client, [`client::HttpFetcher`].
//!
//! The engine knows nothing of the store or the online directory: it runs
//! the jobs it is given and returns their results in the order they were
//! given (`agm-online` says what a job does).

#[cfg(feature = "http")]
pub mod client;
pub mod engine;

#[cfg(feature = "http")]
pub use client::HttpFetcher;
pub use engine::{Engine, MAX_IN_FLIGHT, Stream, host_of};
