//! Core data model of `agm` (DESIGN §11.2).
//!
//! Phase 1a implements the hybrid blob store (protocol §2, DESIGN §3.1),
//! canonical JSON (protocol §1), snapshot roots (protocol §3.1), tree
//! nodes (protocol §3.2), building a snapshot from its served files
//! (protocol §3.1–§3.3), `volume.json` (protocol §5.3), readable volume
//! file names (protocol §5.2, §5.8), git ref lists and have lists
//! (protocol §3.4, §4.4), and the tier-1 report (protocol §4.3).

mod backend;

pub mod build;
pub mod carry;
pub mod cjson;
pub mod crockford;
pub mod fsio;
pub mod glob;
pub mod have;
pub mod history;
pub mod lines;
pub mod naming;
pub mod refs;
pub mod report;
pub mod root;
pub mod served;
pub mod store;
pub mod tree;
pub mod trust;
pub mod url;
pub mod volume;
