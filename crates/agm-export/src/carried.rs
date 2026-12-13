//! What a transition must carry (protocol §5.1, §5.3).
//!
//! ```text
//! carried = reachable(keep) − ⋂ over allowed bases x of reachable(root_x)
//! ```
//!
//! Only what each base root itself reaches counts as present: a site at
//! `#x` may hold other roots too, but which ones depends on how it got there
//! (a release, a seed, a catch-up), so they are never relied on. A `null`
//! base reaches nothing, so a transition that allows one carries everything.
//!
//! A tree node that every base reaches has its whole subtree in every base
//! too, so a walk stops there without descending.

use std::collections::{BTreeMap, BTreeSet};

use agm_core::naming::{self, Category};
use agm_core::root::{Kind, Root};
use agm_core::store::Hash;
use agm_core::tree::{EntryKind, Node};
use agm_core::volume::{Base, File, FileKind};

use crate::error::Error;
use crate::source::BlobSource;

/// Every blob `root` reaches: the root, its tree nodes and every leaf.
///
/// # Errors
/// Returns an error for a blob the source does not hold, or a root or tree
/// node that does not parse.
pub fn reachable(source: &dyn BlobSource, root: Hash) -> Result<BTreeSet<Hash>, Error> {
    walk(source, root, true)
}

/// The structural blobs `root` reaches: the root and its tree nodes,
/// without the leaves (DESIGN §3.5, `metadata_retention`).
///
/// # Errors
/// Returns an error for a root or tree node the source does not hold or
/// that does not parse.
pub fn structure(source: &dyn BlobSource, root: Hash) -> Result<BTreeSet<Hash>, Error> {
    walk(source, root, false)
}

fn walk(source: &dyn BlobSource, root: Hash, leaves: bool) -> Result<BTreeSet<Hash>, Error> {
    let mut seen = BTreeSet::from([root]);
    let tree = read_root(source, root)?.tree;
    let mut stack = vec![tree];
    while let Some(hash) = stack.pop() {
        if !seen.insert(hash) {
            continue;
        }
        for child in children(source, hash)? {
            match child {
                Child::Dir { hash, .. } | Child::Bucket(hash) => stack.push(hash),
                Child::Leaf { hash, .. } => {
                    if leaves {
                        seen.insert(hash);
                    }
                }
            }
        }
    }
    Ok(seen)
}

/// The leaves of `root` that its source declares structural (protocol §2,
/// §3.3): every `.agm-` leaf (`.agm-names`, `.agm-refs`), and every leaf
/// below a host [`declares_host`] names for the root's kind. They travel
/// in `meta/` beside the tree, never as payload, so a scanner removing
/// payload files makes holes and never breaks the snapshot.
///
/// # Errors
/// Returns an error for a root or tree node the source does not hold or
/// that does not parse.
pub fn declared_structural(source: &dyn BlobSource, root: Hash) -> Result<BTreeSet<Hash>, Error> {
    let root = read_root(source, root)?;
    let mut declared = BTreeSet::new();
    // (node, whether every leaf below it is declared)
    let mut stack = vec![(root.tree, false)];
    let mut seen = BTreeSet::new();
    while let Some((hash, all)) = stack.pop() {
        if !seen.insert((hash, all)) {
            continue;
        }
        let top = hash == root.tree;
        for child in children(source, hash)? {
            match child {
                Child::Bucket(hash) => stack.push((hash, all)),
                Child::Dir { hash, name } => {
                    // The top level of a tree is the host names (§3.2); a
                    // bucket at the top keeps `top` false, but hosts are
                    // far fewer than a bucket's threshold.
                    stack.push((hash, all || (top && declares_host(root.kind, &name))));
                }
                Child::Leaf { hash, name, .. } => {
                    if all || name.starts_with(".agm-") {
                        declared.insert(hash);
                    }
                }
            }
        }
    }
    Ok(declared)
}

/// Whether every leaf below `host` is a raw upstream index the source
/// type declares structural (protocol §3.3). For `cargo`, the sparse
/// index host: `config.json` and the index files. The `.crate` files are
/// on the download host, which `base_url` may move, so the rule names the
/// index host rather than the download one. apt brings its own rule
/// (`dists/` on each host) in phase 2b.
#[must_use]
pub fn declares_host(kind: Kind, host: &str) -> bool {
    match kind {
        Kind::Cargo => host == "index.crates.io",
        _ => false,
    }
}

/// The blobs every allowed base already reaches: the intersection of
/// [`reachable`] over the base roots, or nothing when a base is `null`.
///
/// # Errors
/// Returns an error when a base root or one of its nodes cannot be read.
pub fn present_in_bases(
    source: &dyn BlobSource,
    bases: &[Option<Base>],
) -> Result<BTreeSet<Hash>, Error> {
    let mut present: Option<BTreeSet<Hash>> = None;
    for base in bases {
        let Some(base) = base else {
            return Ok(BTreeSet::new());
        };
        let reached = reachable(source, base.root)?;
        present = Some(match present {
            None => reached,
            Some(so_far) => so_far.intersection(&reached).copied().collect(),
        });
        if present.as_ref().is_some_and(BTreeSet::is_empty) {
            break;
        }
    }
    Ok(present.unwrap_or_default())
}

/// The payload files a transition must carry, sorted by logical path: every
/// leaf reachable from `keep` that is not a `declared` structural blob and
/// that not every allowed base already reaches (protocol §5.1, §5.3).
///
/// A blob served under several paths is carried once, named after its
/// smallest path. Blobs named as alternatives in a repair (protocol §4.5)
/// are the caller's to remove.
///
/// # Errors
/// Returns an error when a kept root, a base root or one of their nodes
/// cannot be read.
pub fn carried_files(
    source: &dyn BlobSource,
    keep: &[Hash],
    bases: &[Option<Base>],
    declared: &BTreeSet<Hash>,
) -> Result<Vec<File>, Error> {
    let present = present_in_bases(source, bases)?;
    // hash -> (served path, size, source type), keeping the smallest path.
    let mut leaves: BTreeMap<Hash, (String, u64, Kind)> = BTreeMap::new();
    let mut roots = keep.to_vec();
    roots.sort_unstable();
    roots.dedup();
    let mut walked = BTreeSet::new();
    for root in roots {
        if present.contains(&root) {
            continue;
        }
        let document = read_root(source, root)?;
        let kind = document.kind;
        let mut stack = vec![(document.tree, String::new())];
        while let Some((hash, prefix)) = stack.pop() {
            if present.contains(&hash) || !walked.insert(hash) {
                continue;
            }
            for child in children(source, hash)? {
                match child {
                    Child::Bucket(hash) => stack.push((hash, prefix.clone())),
                    Child::Dir { hash, name } => stack.push((hash, format!("{prefix}/{name}"))),
                    Child::Leaf { hash, name, size } => {
                        if present.contains(&hash) || declared.contains(&hash) {
                            continue;
                        }
                        let path = format!("{prefix}/{name}");
                        leaves
                            .entry(hash)
                            .and_modify(|(known, _, known_kind)| {
                                if path < *known {
                                    known.clone_from(&path);
                                    *known_kind = kind;
                                }
                            })
                            .or_insert((path, size, kind));
                    }
                }
            }
        }
    }
    let mut files = Vec::with_capacity(leaves.len());
    for (hash, (path, size, kind)) in leaves {
        let name = payload_name(kind, &path);
        let name = name.as_str();
        let is_text = if name.contains('.') {
            false
        } else {
            let bytes = source.blob(&hash)?.ok_or(Error::MissingBlob(hash))?;
            std::str::from_utf8(&bytes).is_ok()
        };
        files.push(File {
            kind: FileKind::Blob,
            path: naming::logical_path(Category::Payload, &hash, name, None, is_text),
            sha256: hash,
            size,
            repo: None,
            prerequisites: Vec::new(),
            tips: Vec::new(),
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

/// The readable name of the payload file served at `path` (protocol §5.2):
/// its last path segment, except where a source type serves files under
/// a fixed last segment. For `cargo`, Cargo asks for
/// `crates/<name>/<version>/download`, which is named `<name>-<version>.crate`,
/// the name crates.io gives the file.
fn payload_name(kind: Kind, path: &str) -> String {
    let segments: Vec<&str> = path.split('/').collect();
    if kind == Kind::Cargo
        && let [.., "crates", name, version, "download"] = segments.as_slice()
    {
        return format!("{name}-{version}.crate");
    }
    segments.last().copied().unwrap_or_default().to_string()
}

/// One child of a tree node, as a walk sees it.
enum Child {
    /// A directory entry that is a tree: one more path segment.
    Dir {
        /// The node's hash.
        hash: Hash,
        /// The entry name, the path segment.
        name: String,
    },
    /// A child of a bucket node: the same directory, split (protocol §3.2).
    Bucket(Hash),
    /// A file leaf.
    Leaf {
        /// Its hash.
        hash: Hash,
        /// Its entry name.
        name: String,
        /// Its size.
        size: u64,
    },
}

/// The children of the node `hash`.
fn children(source: &dyn BlobSource, hash: Hash) -> Result<Vec<Child>, Error> {
    let bytes = source.blob(&hash)?.ok_or(Error::MissingBlob(hash))?;
    let node = Node::decode(&bytes).map_err(|source| Error::Tree { hash, source })?;
    Ok(match node {
        Node::Directory(entries) => entries
            .into_iter()
            .map(|entry| match entry.kind {
                EntryKind::Tree => Child::Dir {
                    hash: entry.hash,
                    name: entry.name,
                },
                EntryKind::File => Child::Leaf {
                    hash: entry.hash,
                    name: entry.name,
                    size: entry.size,
                },
            })
            .collect(),
        Node::Bucket { children, .. } => children
            .into_iter()
            .map(|child| Child::Bucket(child.hash))
            .collect(),
    })
}

/// Read and parse the root `hash`.
fn read_root(source: &dyn BlobSource, hash: Hash) -> Result<Root, Error> {
    let bytes = source.blob(&hash)?.ok_or(Error::MissingBlob(hash))?;
    let text = std::str::from_utf8(&bytes).map_err(|_| Error::RootNotUtf8(hash))?;
    Root::from_cjson(text).map_err(|source| Error::Root { hash, source })
}
