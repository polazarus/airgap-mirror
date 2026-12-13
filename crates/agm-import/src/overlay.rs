//! Overlay trees (protocol §2, §7.3; A8).
//!
//! A repository whose source declares filtered paths (protocol §3.3) is
//! served through an overlay: derived files, stored as blobs, under a tree
//! in the snapshot node format. [`build`] makes the overlay of a root for
//! the site's missing set, before that root goes live, so a filtered path
//! is never live without it.
//!
//! For `cargo`, the overlay holds the filtered sparse index: each raw
//! index file of the snapshot, cut to the versions the site can install
//! ([`agm_src_cargo::filter_index`]), at the same path. `config.json` is
//! not filtered and stays the snapshot's. Other source types have no
//! overlay yet.

use std::collections::BTreeSet;

use agm_core::build::{SnapshotFile, build_tree};
use agm_core::root::{Kind, Root};
use agm_core::store::{Hash, Store};
use agm_core::tree::{EntryKind, Node};
use agm_src_cargo::{IndexFile, filter_index};

use crate::error::Error;

/// The host of the crates.io sparse index (protocol §3.3).
const CARGO_INDEX_HOST: &str = "index.crates.io";

/// Build the overlay of `root` for the missing set `missing`, store its
/// blobs and nodes, and return its tree; `None` when the root's source
/// type has no filtered path, or when the root is not in the store yet.
/// Whether such a root may be live is the importer's check (protocol §7.1);
/// the overlay is built again once it arrives.
///
/// # Errors
/// Returns [`Error::Overlay`] when the root does not parse, or a tree
/// node is not in the store or does not parse, and a store error if a
/// blob cannot be written. An index file that is not in the store is a
/// hole: its crate is left out of the overlay.
pub fn build(store: &Store, root: &Hash, missing: &BTreeSet<Hash>) -> Result<Option<Hash>, Error> {
    let fail = |message: String| Error::Overlay {
        root: *root,
        message,
    };
    let Some(bytes) = store.get(root)? else {
        return Ok(None);
    };
    let text =
        std::str::from_utf8(&bytes).map_err(|_| fail("the root is not UTF-8".to_string()))?;
    let document = Root::from_cjson(text).map_err(|error| fail(error.to_string()))?;
    if document.kind != Kind::Cargo {
        return Ok(None);
    }
    let mut index = Vec::new();
    let mut present = BTreeSet::new();
    let mut stack = vec![(document.tree, String::new())];
    while let Some((hash, prefix)) = stack.pop() {
        let bytes = store
            .get(&hash)?
            .ok_or_else(|| fail(format!("the tree node {hash} is not in the store")))?;
        let node = Node::decode(&bytes).map_err(|error| fail(format!("{hash}: {error}")))?;
        match node {
            Node::Directory(entries) => {
                for entry in entries {
                    let path = if prefix.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{prefix}/{}", entry.name)
                    };
                    match entry.kind {
                        EntryKind::Tree => stack.push((entry.hash, path)),
                        EntryKind::File => {
                            if is_index_file(&path, &entry.name) {
                                // An index file that is a hole lists
                                // nothing: the crate is not served.
                                if let Some(bytes) = store.get(&entry.hash)? {
                                    index.push(IndexFile { path, bytes });
                                }
                            } else if !missing.contains(&entry.hash)
                                && store.contains(&entry.hash)?
                            {
                                present.insert(entry.hash);
                            }
                        }
                    }
                }
            }
            Node::Bucket { children, .. } => {
                stack.extend(
                    children
                        .into_iter()
                        .map(|child| (child.hash, prefix.clone())),
                );
            }
        }
    }
    // Sorted by path, so the input of the filter does not depend on the
    // walk order.
    index.sort_by(|left, right| left.path.cmp(&right.path));
    let mut files = Vec::new();
    for file in filter_index(&index, &present) {
        let hash = store.insert(&Hash::of(&file.bytes), &file.bytes)?;
        files.push(SnapshotFile {
            path: file.path,
            hash,
            size: file.bytes.len() as u64,
        });
    }
    let tree = build_tree(store, &files).map_err(|error| fail(error.to_string()))?;
    Ok(Some(tree))
}

/// Whether the leaf at `path` is a raw index file the overlay filters:
/// below the index host, and neither `config.json` nor an `.agm-` leaf.
fn is_index_file(path: &str, name: &str) -> bool {
    path.starts_with(&format!("{CARGO_INDEX_HOST}/"))
        && name != "config.json"
        && !name.starts_with(".agm-")
}
