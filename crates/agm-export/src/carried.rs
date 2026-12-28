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
/// §3.3): every leaf the root's kind declares, `Kind::is_structural`
/// (`agm_core::served`), `.agm-` leaves among them. They travel
/// in `meta/` beside the tree, never as payload, so a scanner removing
/// payload files makes holes and never breaks the snapshot.
///
/// # Errors
/// Returns an error for a root or tree node the source does not hold or
/// that does not parse.
pub fn declared_structural(source: &dyn BlobSource, root: Hash) -> Result<BTreeSet<Hash>, Error> {
    let root = read_root(source, root)?;
    let mut declared = BTreeSet::new();
    // (node, its path: the host first, then the names below it). A node is
    // walked once per path, since the rule may differ by path.
    let mut stack: Vec<(Hash, Vec<String>)> = vec![(root.tree, Vec::new())];
    while let Some((hash, path)) = stack.pop() {
        for child in children(source, hash)? {
            match child {
                Child::Bucket(hash) => stack.push((hash, path.clone())),
                Child::Dir { hash, name } => {
                    let mut below = path.clone();
                    below.push(name);
                    stack.push((hash, below));
                }
                Child::Leaf { hash, name, .. } => {
                    let structural = match path.split_first() {
                        Some((host, names)) => {
                            let mut names = names.to_vec();
                            names.push(name);
                            root.kind.is_structural(host, &names)
                        }
                        // A leaf at the top level: only `agm`'s own.
                        None => agm_core::served::is_hidden(&name),
                    };
                    if structural {
                        declared.insert(hash);
                    }
                }
            }
        }
    }
    Ok(declared)
}

/// Every leaf of `root`, as its path (the host first), hash and size, sorted
/// by path.
///
/// # Errors
/// Returns an error for a root or tree node the source does not hold or
/// that does not parse.
pub fn leaves(source: &dyn BlobSource, root: Hash) -> Result<Vec<(String, Hash, u64)>, Error> {
    let mut found = Vec::new();
    let mut stack = vec![(read_root(source, root)?.tree, String::new())];
    while let Some((hash, prefix)) = stack.pop() {
        for child in children(source, hash)? {
            match child {
                Child::Bucket(hash) => stack.push((hash, prefix.clone())),
                Child::Dir { hash, name } => stack.push((hash, format!("{prefix}{name}/"))),
                Child::Leaf { hash, name, size } => {
                    found.push((format!("{prefix}{name}"), hash, size));
                }
            }
        }
    }
    found.sort();
    Ok(found)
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
    carried(source, keep, &present, &present, declared)
}

/// The payload files a recovery transition carries (protocol §4.5, I14):
/// every leaf reachable from `keep` that is not a `declared` structural
/// blob and that the site's have list does not hold. Every node is walked,
/// held or not: a site holding a node may lack its leaves (its holes), and
/// those are carried again.
///
/// # Errors
/// As [`carried_files`].
pub fn carried_files_beside(
    source: &dyn BlobSource,
    keep: &[Hash],
    have: &BTreeSet<Hash>,
    declared: &BTreeSet<Hash>,
) -> Result<Vec<File>, Error> {
    carried(source, keep, &BTreeSet::new(), have, declared)
}

/// Strike from `unknown` every hash the trees of `roots` reach: the roots,
/// their nodes and the leaves they name, read or not (protocol §4.5,
/// I14). A root or node the source cannot read is passed over: what only
/// it reaches stays unknown. Stops once `unknown` is empty.
///
/// # Errors
/// Returns an error when the source cannot be read.
pub fn account(
    source: &dyn BlobSource,
    roots: &[Hash],
    unknown: &mut BTreeSet<Hash>,
) -> Result<(), Error> {
    let mut seen = BTreeSet::new();
    for root in roots {
        if unknown.is_empty() {
            break;
        }
        if !seen.insert(*root) {
            continue;
        }
        let tree = match read_root(source, *root) {
            Ok(document) => document.tree,
            Err(Error::MissingBlob(_) | Error::Root { .. } | Error::RootNotUtf8(_)) => continue,
            Err(error) => return Err(error),
        };
        unknown.remove(root);
        let mut stack = vec![tree];
        while let Some(hash) = stack.pop() {
            if !seen.insert(hash) {
                continue;
            }
            let children = match children(source, hash) {
                Ok(children) => children,
                Err(Error::MissingBlob(_) | Error::Tree { .. }) => continue,
                Err(error) => return Err(error),
            };
            unknown.remove(&hash);
            for child in children {
                match child {
                    Child::Dir { hash, .. } | Child::Bucket(hash) => stack.push(hash),
                    Child::Leaf { hash, .. } => {
                        unknown.remove(&hash);
                    }
                }
            }
        }
    }
    Ok(())
}

/// [`carried_files`] with the nodes whose subtree is skipped and the
/// leaves that are not carried given apart.
fn carried(
    source: &dyn BlobSource,
    keep: &[Hash],
    present: &BTreeSet<Hash>,
    held: &BTreeSet<Hash>,
    declared: &BTreeSet<Hash>,
) -> Result<Vec<File>, Error> {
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
                        if held.contains(&hash) || declared.contains(&hash) {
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
        let name = kind.payload_name(&path);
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
