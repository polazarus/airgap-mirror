//! Building a snapshot from a list of served files (protocol §3.1–§3.3).
//!
//! A snapshot is a tree of served paths plus a root document that names
//! the tree. [`build_snapshot`] turns the file list of one planning run
//! into that tree: the path is split on `/`, and every segment is one
//! level, so `index.crates.io/config.json` is the entry `config.json`
//! in the directory `index.crates.io` of the top node. Directories are
//! written bottom-up with [`tree::write_node`], which also splits a
//! directory above the bucket threshold, so the tree bytes are a pure
//! function of the file set: the same files in another order give the
//! same snapshot id (protocol §1, DESIGN §11.3).
//!
//! A path ending in `/` is the content served for the directory URL
//! itself, which protocol §3.2 stores as the entry `.` of that
//! directory: `pypi.org/simple/numpy/` is the entry `.` inside
//! `pypi.org/simple/numpy`. That directory is a tree, so
//! `pypi.org/simple/numpy` cannot also be a file.
//!
//! [`SnapshotSpec`] carries no `keep` list: [`Root`] has no such field,
//! because the kept roots are per-repository state (protocol §4.0,
//! §5.1), kept in the history and not part of a snapshot's identity.

use std::collections::BTreeMap;

use crate::root::{self, Kind, Root};
use crate::store::{self, Hash, Store};
use crate::tree::{self, Entry, EntryKind, Node};

/// One file a snapshot serves (protocol §3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotFile {
    /// The served path, starting with the host name, with one tree level
    /// per URL path segment, e.g. `index.crates.io/config.json`. A
    /// trailing `/` makes the file the `.` entry of that directory.
    pub path: String,
    /// The SHA-256 of the content.
    pub hash: Hash,
    /// The content's byte length.
    pub size: u64,
}

/// Everything a snapshot needs besides its tree (protocol §3.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotSpec {
    /// The repository id, e.g. `crates-top5000`.
    pub repository: String,
    /// The repository's source type.
    pub kind: Kind,
    /// The snapshot's sequence number in the repository's history, at
    /// least 1.
    pub seq: u64,
    /// The planning run's reference time, as RFC 3339 UTC (protocol §1).
    pub created: String,
    /// Free text identifying the upstream state.
    pub upstream_point: String,
    /// The root of snapshot `seq - 1`, or `None` for `seq = 1`.
    pub parent: Option<Hash>,
    /// The files the snapshot serves.
    pub files: Vec<SnapshotFile>,
    /// The upstream, when the repository is a view that names one
    /// (decision 38): the root is then `snapshot/2`.
    pub view: Option<crate::root::View>,
}

/// A snapshot-building error.
#[derive(Debug)]
pub enum Error {
    /// A served path that the tree format does not allow (protocol §3.2):
    /// empty, an empty segment, `..`, a `.` that is not the last
    /// segment, a name of more than 255 bytes, a NUL byte, or a file
    /// and a directory that share a name.
    InvalidPath(String),
    /// Two files with the same served path.
    DuplicatePath(String),
    /// A blob the walk needs is not in the store.
    Missing(Hash),
    /// The root blob is not UTF-8 text.
    NotUtf8,
    /// A tree-node error.
    Tree(tree::Error),
    /// A root-document error.
    Root(root::Error),
    /// A store error.
    Store(store::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::InvalidPath(path) => write!(f, "invalid served path {path:?}"),
            Error::DuplicatePath(path) => write!(f, "duplicate served path {path:?}"),
            Error::Missing(hash) => write!(f, "blob {hash} is missing"),
            Error::NotUtf8 => write!(f, "the root blob is not UTF-8"),
            Error::Tree(e) => write!(f, "tree node error: {e}"),
            Error::Root(e) => write!(f, "root error: {e}"),
            Error::Store(e) => write!(f, "store error: {e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Tree(e) => Some(e),
            Error::Root(e) => Some(e),
            Error::Store(e) => Some(e),
            Error::InvalidPath(_)
            | Error::DuplicatePath(_)
            | Error::Missing(_)
            | Error::NotUtf8 => None,
        }
    }
}

impl From<tree::Error> for Error {
    fn from(e: tree::Error) -> Self {
        Error::Tree(e)
    }
}

impl From<root::Error> for Error {
    fn from(e: root::Error) -> Self {
        Error::Root(e)
    }
}

impl From<store::Error> for Error {
    fn from(e: store::Error) -> Self {
        Error::Store(e)
    }
}

/// The leaf totals of a tree: the file count and the sum of their bytes.
#[derive(Debug, Default)]
struct Totals {
    files: u64,
    bytes: u64,
}

/// One entry of a directory that is still being built.
enum Item {
    /// A file leaf.
    File {
        /// The hash of the content.
        hash: Hash,
        /// The content's byte length.
        size: u64,
    },
    /// A directory below this one.
    Dir(Pending),
}

/// A directory that is still being built, keyed by entry name.
type Pending = BTreeMap<String, Item>;

/// Build the tree and the root of one snapshot and return the root hash.
///
/// The tree is built from `spec.files`, one node per directory, bottom-up
/// with [`tree::write_node`]. Leaves are not written: they are the served
/// files, which the store holds already or which arrive as holes
/// (protocol §7.1.1). The root document is written last, since its hash
/// is the snapshot id.
///
/// # Errors
/// Returns [`Error::InvalidPath`] for a path the tree format does not
/// allow, [`Error::DuplicatePath`] for two files with the same path, and
/// an error if a node or the root cannot be written.
pub fn build_snapshot(store: &Store, spec: &SnapshotSpec) -> Result<Hash, Error> {
    let (tree, totals) = tree_of(store, &spec.files)?;
    let document = Root {
        repository: spec.repository.clone(),
        kind: spec.kind,
        seq: spec.seq,
        created: spec.created.clone(),
        upstream_point: spec.upstream_point.clone(),
        parent: spec.parent,
        tree,
        files: totals.files,
        bytes: totals.bytes,
        view: spec.view.clone(),
    };
    let text = document.to_cjson()?;
    let id = Hash::of(text.as_bytes());
    store.insert(&id, text.as_bytes())?;
    Ok(id)
}

/// Build the tree of `files` alone, without a root document, and return
/// the hash of its top node: an overlay tree (protocol §2, §7.3) is such a
/// tree, in the same node format as a snapshot's. As for
/// [`build_snapshot`], the leaves are not written.
///
/// # Errors
/// As [`build_snapshot`].
pub fn build_tree(store: &Store, files: &[SnapshotFile]) -> Result<Hash, Error> {
    Ok(tree_of(store, files)?.0)
}

/// The tree of `files`, written bottom-up, and its totals.
fn tree_of(store: &Store, files: &[SnapshotFile]) -> Result<(Hash, Totals), Error> {
    // Sorted, so that a path conflict is reported the same way whatever
    // the order of the input.
    let mut files: Vec<&SnapshotFile> = files.iter().collect();
    files.sort_by(|left, right| left.path.cmp(&right.path));
    let mut top: Pending = Pending::new();
    for file in files {
        let segments = split_path(&file.path)?;
        insert_path(&mut top, &segments, file)?;
    }
    write_dir(store, top)
}

/// Count the file leaves below a snapshot root and sum their sizes.
///
/// The caller compares the result with the root's `files` and `bytes`
/// (protocol §3.1: the totals are checked at activation). A leaf that is
/// not in the store is not an error: it is a hole of a partial snapshot
/// (protocol §3.3).
///
/// # Errors
/// Returns [`Error::Missing`] if the root or a tree node is not in the
/// store, an error if a node does not decode or the root does not parse,
/// and [`Error::NotUtf8`] if the root blob is not text.
pub fn verify_snapshot(store: &Store, root: &Hash) -> Result<(u64, u64), Error> {
    let document = read_root(store, root)?;
    let mut totals = Totals::default();
    walk_node(store, &document.tree, &mut totals)?;
    Ok((totals.files, totals.bytes))
}

/// Read and parse the root document `root` (protocol §3.1).
fn read_root(store: &Store, root: &Hash) -> Result<Root, Error> {
    let bytes = store.get(root)?.ok_or(Error::Missing(*root))?;
    let text = std::str::from_utf8(&bytes).map_err(|_| Error::NotUtf8)?;
    Ok(Root::from_cjson(text)?)
}

/// Add the leaf totals of the node `node` and of everything below it.
fn walk_node(store: &Store, node: &Hash, totals: &mut Totals) -> Result<(), Error> {
    let bytes = store.get(node)?.ok_or(Error::Missing(*node))?;
    match Node::decode(&bytes)? {
        Node::Directory(entries) => {
            for entry in entries {
                match entry.kind {
                    EntryKind::File => {
                        totals.files += 1;
                        totals.bytes += entry.size;
                    }
                    EntryKind::Tree => walk_node(store, &entry.hash, totals)?,
                }
            }
        }
        Node::Bucket { children, .. } => {
            for child in children {
                walk_node(store, &child.hash, totals)?;
            }
        }
    }
    Ok(())
}

/// Split a served path into its entry names (protocol §3.2).
///
/// A trailing `/` becomes the `.` entry of the directory, which is the
/// only place where `.` is allowed.
fn split_path(path: &str) -> Result<Vec<&str>, Error> {
    let mut segments: Vec<&str> = path.split('/').collect();
    let last = segments.len().saturating_sub(1);
    if path.ends_with('/')
        && let Some(segment) = segments.last_mut()
    {
        *segment = ".";
    }
    for (index, segment) in segments.iter().enumerate() {
        let misplaced_dot = *segment == "." && index != last;
        if misplaced_dot || !tree::is_valid_name(segment) {
            return Err(Error::InvalidPath(path.to_string()));
        }
    }
    Ok(segments)
}

/// Store one file under the directory `pending`, creating directories as
/// needed.
fn insert_path(pending: &mut Pending, segments: &[&str], file: &SnapshotFile) -> Result<(), Error> {
    let Some((name, rest)) = segments.split_first() else {
        return Err(Error::InvalidPath(file.path.clone()));
    };
    if rest.is_empty() {
        return match pending.get(*name) {
            Some(Item::File { .. }) => Err(Error::DuplicatePath(file.path.clone())),
            Some(Item::Dir(_)) => Err(Error::InvalidPath(file.path.clone())),
            None => {
                pending.insert(
                    (*name).to_string(),
                    Item::File {
                        hash: file.hash,
                        size: file.size,
                    },
                );
                Ok(())
            }
        };
    }
    match pending
        .entry((*name).to_string())
        .or_insert_with(|| Item::Dir(Pending::new()))
    {
        Item::File { .. } => Err(Error::InvalidPath(file.path.clone())),
        Item::Dir(children) => insert_path(children, rest, file),
    }
}

/// Write the directory `pending` and everything below it, returning the
/// node hash and the leaf totals.
fn write_dir(store: &Store, pending: Pending) -> Result<(Hash, Totals), Error> {
    let mut entries = Vec::with_capacity(pending.len());
    let mut totals = Totals::default();
    for (name, item) in pending {
        match item {
            Item::File { hash, size } => {
                totals.files += 1;
                totals.bytes += size;
                entries.push(Entry::file(name, hash, size));
            }
            Item::Dir(children) => {
                let (hash, below) = write_dir(store, children)?;
                totals.files += below.files;
                totals.bytes += below.bytes;
                entries.push(Entry::tree(name, hash, below.bytes));
            }
        }
    }
    let hash = tree::write_node(store, entries)?;
    Ok((hash, totals))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(byte: u8) -> Hash {
        Hash::of(&[byte])
    }

    fn file(path: &str, byte: u8, size: u64) -> SnapshotFile {
        SnapshotFile {
            path: path.to_string(),
            hash: hash(byte),
            size,
        }
    }

    fn spec(files: Vec<SnapshotFile>) -> SnapshotSpec {
        SnapshotSpec {
            repository: "pypi-top".to_string(),
            kind: Kind::Pypi,
            seq: 1,
            created: "2026-12-08T19:47:50Z".to_string(),
            upstream_point: "fetch 2026-12-08".to_string(),
            parent: None,
            files,
            view: None,
        }
    }

    fn root_document(store: &Store, root: &Hash) -> Root {
        let bytes = store.get(root).unwrap().expect("the root blob");
        Root::from_cjson(std::str::from_utf8(&bytes).unwrap()).unwrap()
    }

    fn directory(store: &Store, node: &Hash) -> Vec<Entry> {
        let bytes = store.get(node).unwrap().expect("a node blob");
        match Node::decode(&bytes).unwrap() {
            Node::Directory(entries) => entries,
            Node::Bucket { .. } => panic!("expected a directory node"),
        }
    }

    fn child(store: &Store, node: &Hash, name: &str) -> Entry {
        directory(store, node)
            .into_iter()
            .find(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("no entry {name:?}"))
    }

    #[test]
    fn two_files_under_one_host() {
        let store = Store::open_in_memory().unwrap();
        let spec = spec(vec![
            file("index.crates.io/config.json", 1, 10),
            file("static.crates.io/crates/a/a-1.0.0.crate", 2, 500),
        ]);
        let root = build_snapshot(&store, &spec).unwrap();
        assert!(store.contains(&root).unwrap());
        let document = root_document(&store, &root);
        assert_eq!(document.files, 2);
        assert_eq!(document.bytes, 510);
        // The top node has one entry per host, with the bytes below it.
        let hosts = directory(&store, &document.tree);
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].name, "index.crates.io");
        assert_eq!(hosts[0].kind, EntryKind::Tree);
        assert_eq!(hosts[0].size, 10);
        assert_eq!(hosts[1].name, "static.crates.io");
        assert_eq!(hosts[1].size, 500);
        let index = child(&store, &hosts[0].hash, "config.json");
        assert_eq!(index.kind, EntryKind::File);
        assert_eq!(index.hash, hash(1));
        assert_eq!(index.size, 10);
        // The deeper path is a chain of one-entry directories.
        let crates = child(&store, &hosts[1].hash, "crates");
        let a = child(&store, &crates.hash, "a");
        let leaf = child(&store, &a.hash, "a-1.0.0.crate");
        assert_eq!(leaf.hash, hash(2));
        assert_eq!(leaf.size, 500);
    }

    #[test]
    fn the_order_of_the_files_does_not_change_the_root() {
        let files = vec![
            file("index.crates.io/config.json", 1, 10),
            file("index.crates.io/.agm-names", 2, 20),
            file("static.crates.io/crates/a/a-1.0.0.crate", 3, 500),
        ];
        let store_a = Store::open_in_memory().unwrap();
        let store_b = Store::open_in_memory().unwrap();
        let mut reversed = files.clone();
        reversed.reverse();
        let root_a = build_snapshot(&store_a, &spec(files)).unwrap();
        let root_b = build_snapshot(&store_b, &spec(reversed)).unwrap();
        assert_eq!(root_a, root_b);
        // Every node of the first tree is in the second store, byte for
        // byte, not just the root.
        let document = root_document(&store_a, &root_a);
        let mut stack = vec![document.tree];
        while let Some(node) = stack.pop() {
            let bytes = store_a.get(&node).unwrap().expect("a node blob");
            assert_eq!(store_b.get(&node).unwrap().as_deref(), Some(&bytes[..]));
            match Node::decode(&bytes).unwrap() {
                Node::Directory(entries) => stack.extend(
                    entries
                        .into_iter()
                        .filter(|entry| entry.kind == EntryKind::Tree)
                        .map(|entry| entry.hash),
                ),
                Node::Bucket { children, .. } => {
                    stack.extend(children.into_iter().map(|child| child.hash));
                }
            }
        }
    }

    #[test]
    fn a_trailing_slash_is_the_dot_entry() {
        let store = Store::open_in_memory().unwrap();
        let root = build_snapshot(&store, &spec(vec![file("pypi.org/simple/x/", 7, 42)])).unwrap();
        let document = root_document(&store, &root);
        assert_eq!(document.files, 1);
        assert_eq!(document.bytes, 42);
        let pypi = child(&store, &document.tree, "pypi.org");
        let simple = child(&store, &pypi.hash, "simple");
        let project = child(&store, &simple.hash, "x");
        assert_eq!(project.kind, EntryKind::Tree);
        let entries = directory(&store, &project.hash);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, ".");
        assert_eq!(entries[0].hash, hash(7));
        assert_eq!(entries[0].size, 42);
    }

    #[test]
    fn paths_the_tree_format_forbids_are_rejected() {
        let store = Store::open_in_memory().unwrap();
        let long = "x".repeat(tree::MAX_NAME + 1);
        for path in [
            "",
            "/",
            "index.crates.io//config.json",
            "index.crates.io/./config.json",
            "index.crates.io/../config.json",
            "../index.crates.io",
            "index.crates.io/..",
            "index.crates.io/config\0.json",
            &format!("index.crates.io/{long}"),
        ] {
            let err = build_snapshot(&store, &spec(vec![file(path, 1, 1)])).unwrap_err();
            assert!(
                matches!(err, Error::InvalidPath(ref rejected) if rejected == path),
                "{path:?} was accepted"
            );
        }
    }

    #[test]
    fn a_file_cannot_share_a_name_with_a_directory() {
        let store = Store::open_in_memory().unwrap();
        for files in [
            vec![
                file("pypi.org/simple/numpy", 1, 1),
                file("pypi.org/simple/numpy/", 2, 2),
            ],
            vec![
                file("pypi.org/simple/numpy/", 1, 1),
                file("pypi.org/simple/numpy", 2, 2),
            ],
            vec![file("pypi.org", 1, 1), file("pypi.org/simple/x/", 2, 2)],
        ] {
            let err = build_snapshot(&store, &spec(files)).unwrap_err();
            assert!(matches!(err, Error::InvalidPath(_)), "got {err}");
        }
    }

    #[test]
    fn duplicate_paths_are_rejected() {
        let store = Store::open_in_memory().unwrap();
        let files = vec![
            file("index.crates.io/config.json", 1, 1),
            file("index.crates.io/config.json", 2, 2),
        ];
        let err = build_snapshot(&store, &spec(files)).unwrap_err();
        assert!(matches!(
            err,
            Error::DuplicatePath(path) if path == "index.crates.io/config.json"
        ));
        // The `.` entry is a path like any other.
        let files = vec![
            file("pypi.org/simple/x/", 1, 1),
            file("pypi.org/simple/x/", 2, 2),
        ];
        let err = build_snapshot(&store, &spec(files)).unwrap_err();
        assert!(matches!(err, Error::DuplicatePath(_)));
    }

    #[test]
    fn verify_returns_the_totals_the_root_records() {
        let store = Store::open_in_memory().unwrap();
        let spec = spec(vec![
            file("pypi.org/simple/x/", 1, 7),
            file("pypi.org/pypi/x/json", 2, 100),
            file("files.pythonhosted.org/packages/x.tar.gz", 3, 1000),
        ]);
        let root = build_snapshot(&store, &spec).unwrap();
        assert!(store.contains(&root).unwrap());
        let document = root_document(&store, &root);
        let totals = verify_snapshot(&store, &root).unwrap();
        assert_eq!(totals, (3, 1107));
        assert_eq!(totals, (document.files, document.bytes));
    }

    #[test]
    fn verify_reports_a_root_that_is_not_in_the_store() {
        let store = Store::open_in_memory().unwrap();
        let absent = hash(9);
        let err = verify_snapshot(&store, &absent).unwrap_err();
        assert!(matches!(err, Error::Missing(hash) if hash == absent));
    }

    #[test]
    fn invalid_root_fields_are_rejected() {
        let store = Store::open_in_memory().unwrap();
        let mut spec = spec(vec![file("index.crates.io/config.json", 1, 1)]);
        // `seq = 1` requires a `null` parent, which the root checks.
        spec.parent = Some(hash(1));
        let err = build_snapshot(&store, &spec).unwrap_err();
        assert!(matches!(err, Error::Root(_)), "got {err}");
    }
}
