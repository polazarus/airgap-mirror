//! Core data model of `agm` (DESIGN §11.2).
//!
//! Phase 1a implements the hybrid blob store (protocol §2, DESIGN §3.1),
//! canonical JSON (protocol §1), snapshot roots (protocol §3.1) and tree
//! nodes (protocol §3.2).

pub mod cjson;
pub mod root;
pub mod store;
pub mod tree;
