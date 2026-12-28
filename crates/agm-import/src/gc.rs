//! Garbage collection and the store invariant (protocol §2, §7.4).
//!
//! The main store holds exactly the blobs reachable from the kept roots of
//! the subscribed repositories, minus the missing set, plus the overlay
//! trees of their live roots. [`gc`] restores
//! that by mark and sweep, and [`verify`] checks it by walking every kept
//! root.

use std::collections::BTreeSet;

use agm_core::root::Root;
use agm_core::store::{Hash, StoreReader};
use agm_core::tree::{EntryKind, Node};
use agm_src_cargo::{IndexFile, closure_problems};

use crate::error::Error;
use crate::import::ImportStore;

/// What one garbage-collection run did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    /// Blobs reachable from a kept root, and therefore kept.
    pub kept: usize,
    /// Blobs that were not reachable and were removed.
    pub removed: usize,
    /// How many bytes the removed blobs occupied.
    pub bytes_freed: u64,
    /// Blobs a kept root reaches but the store lacks (they stay in the
    /// missing set; nothing can be done about them here).
    pub already_missing: Vec<Hash>,
    /// Whether a root or tree node could not be read, in which case the
    /// sweep was skipped and nothing was removed.
    pub damaged: bool,
}

/// What one verification run found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VerifyReport {
    /// Repositories checked.
    pub repositories: usize,
    /// Kept roots checked.
    pub roots: usize,
    /// Blobs visited.
    pub blobs: usize,
    /// Problems found, sorted: a kept root that is unreadable, a node that
    /// does not decode or does not hash to its id, a leaf that is neither
    /// present nor in the missing set, totals that disagree with the
    /// root, or an overlay that breaks the closure rule (DESIGN §7.1): a
    /// listed version whose file is not on the site, or a dependency no
    /// listed version meets.
    pub problems: Vec<String>,
}

impl VerifyReport {
    /// Whether the store satisfies the invariant.
    #[must_use]
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }
}

/// What a site holds of one repository, for its have list (protocol §4.4).
#[derive(Debug, PartialEq, Eq)]
pub struct HaveList {
    /// The blobs, sorted.
    pub hashes: Vec<Hash>,
    /// Its kept roots, sorted.
    pub keep: Vec<Hash>,
}

impl ImportStore {
    /// Remove every blob that no kept root reaches (protocol §7.4).
    ///
    /// The marking phase never deletes: a blob a kept root reaches is kept
    /// even when a node cannot be read, so a damaged store is not made
    /// worse. Staging is a separate area and is untouched, and what the
    /// kept roots of staged transitions reach is kept too, so a volume
    /// waiting for its base keeps its structural blobs.
    ///
    /// # Errors
    /// Returns an error if the state or the store cannot be read, or a
    /// blob cannot be removed.
    pub fn gc(&self) -> Result<GcReport, Error> {
        let mut report = GcReport::default();
        let (marked, files) = {
            let blobs = self.store().reader()?;
            self.mark(&blobs, &mut report)?
        };
        // One sorted pass over the store's keys, for the check and the
        // sweep: a probe per file in tree order costs a random read each
        // once the database outgrows its cache (R36).
        let present = self.store().list()?;
        let absent = absent_files(&files, &present);
        if !absent.is_empty() {
            report.damaged = true;
            report.already_missing.extend(absent);
        }
        report.already_missing.sort();
        report.already_missing.dedup();
        report.kept = marked.len();
        if report.damaged {
            // A root or node could not be read, so the reachable set is
            // unknown: deleting anything now could make the damage worse.
            return Ok(report);
        }
        // One transaction for the whole sweep: a commit per blob would
        // cost an fsync and fragment the database (check C5).
        let mut txn = self.store().begin_write()?;
        for hash in present {
            if !marked.contains(&hash) {
                let size = self.store().size(&hash)?.unwrap_or(0);
                txn.remove(&hash)?;
                report.removed += 1;
                report.bytes_freed += size;
            }
        }
        txn.commit()?;
        self.settle(None, true)?;
        Ok(report)
    }

    /// The have list of `repository` (protocol §4.4, I14): every blob in
    /// the main store its kept roots reach, roots and tree nodes included,
    /// minus its missing set, sorted; and its kept roots, sorted. The
    /// overlay is not in it: the site derives it, the online side never
    /// built it.
    ///
    /// # Errors
    /// Returns `None` for a repository with no state, and
    /// [`Error::State`] when a kept root or node cannot be read: a damaged
    /// store has no have list until `agm verify` settles it.
    pub fn have(&self, repository: &str) -> Result<Option<HaveList>, Error> {
        let Some(state) = self.state(repository)? else {
            return Ok(None);
        };
        let blobs = self.store().reader()?;
        let missing: BTreeSet<Hash> = state.missing.iter().copied().collect();
        let mut marked = BTreeSet::new();
        let mut absent = Vec::new();
        let mut files = BTreeSet::new();
        let mut damaged = false;
        let mut mark = Mark {
            blobs: &blobs,
            missing: &missing,
            marked: &mut marked,
            absent: &mut absent,
            files: &mut files,
            damaged: &mut damaged,
        };
        for root in &state.keep {
            mark.root(root)?;
        }
        if damaged {
            return Err(Error::State {
                repository: repository.to_string(),
                message: "a kept root or node cannot be read; run `agm verify` first".to_string(),
            });
        }
        drop(blobs);
        // A file the store lacks and the missing set does not name is not
        // held: it is left out, as a hole would be.
        let present = self.store().list()?;
        let lacking: BTreeSet<Hash> = absent_files(&files, &present).into_iter().collect();
        let mut keep = state.keep.clone();
        keep.sort_unstable();
        keep.dedup();
        Ok(Some(HaveList {
            hashes: marked
                .into_iter()
                .filter(|hash| !lacking.contains(hash))
                .collect(),
            keep,
        }))
    }

    /// Check the store invariant (protocol §2, §7.4).
    ///
    /// Every kept root of every subscribed repository is read and walked:
    /// each blob must be present, each node must decode and hash to its
    /// id, every leaf must be present or listed in the missing set, and
    /// the root's totals must match the walk. The walk reads in one
    /// transaction, and the leaves are hashed after it, once each, in hash
    /// order: the order of the database's keys and of `objects/`.
    ///
    /// # Errors
    /// Returns an error if the state cannot be read.
    pub fn verify(&self) -> Result<VerifyReport, Error> {
        let mut report = VerifyReport::default();
        let blobs = self.store().reader()?;
        let mut leaves: BTreeSet<(Hash, u64)> = BTreeSet::new();
        for repository in self.repositories()? {
            let Some(state) = self.state(&repository)? else {
                continue;
            };
            report.repositories += 1;
            let missing: BTreeSet<Hash> = state.missing.iter().copied().collect();
            for root in &state.keep {
                report.roots += 1;
                let mut walk = Walk {
                    blobs: &blobs,
                    missing: &missing,
                    leaves: &mut leaves,
                    report: &mut report,
                    totals: (0, 0),
                };
                if !walk.root(root)? {
                    continue;
                }
                let (files, bytes) = walk.totals;
                if let Some(document) = root_document(&blobs, root)?
                    && (document.files != files || document.bytes != bytes)
                {
                    report.problems.push(format!(
                        "{repository}: root {} totals say {} files and {} bytes, the tree has {files} and {bytes}",
                        root.to_hex(),
                        document.files,
                        document.bytes
                    ));
                }
            }
            if let Some(overlay) = &state.overlay {
                check_overlay(&blobs, &repository, overlay, &missing, &mut report)?;
            }
        }
        check_leaves(&blobs, &leaves, &mut report)?;
        report.problems.extend(self.check_git()?);
        report.problems.sort();
        Ok(report)
    }

    /// Mark every blob a kept root reaches.
    ///
    /// The files reached are returned apart, unchecked: the caller checks
    /// them against the store's list ([`absent_files`]).
    fn mark(
        &self,
        blobs: &StoreReader,
        report: &mut GcReport,
    ) -> Result<(BTreeSet<Hash>, BTreeSet<Hash>), Error> {
        let mut marked: BTreeSet<Hash> = BTreeSet::new();
        let mut absent: Vec<Hash> = Vec::new();
        let mut files: BTreeSet<Hash> = BTreeSet::new();
        for repository in self.repositories()? {
            let Some(state) = self.state(&repository)? else {
                continue;
            };
            let missing: BTreeSet<Hash> = state.missing.iter().copied().collect();
            let mut mark = Mark {
                blobs,
                missing: &missing,
                marked: &mut marked,
                absent: &mut absent,
                files: &mut files,
                damaged: &mut report.damaged,
            };
            for root in &state.keep {
                mark.root(root)?;
            }
            // The live root's overlay and its derived files (protocol §7.3).
            if let Some(overlay) = &state.overlay {
                mark.node(overlay)?;
            }
        }
        // A staged transition that waits for its base or its carries
        // needs the structural blobs its import already committed: what its
        // kept roots reach stays, and what they lack is not damage, since
        // the volume that brings it may still come.
        let mut pending_absent = Vec::new();
        let mut pending_files = BTreeSet::new();
        let mut pending_damaged = false;
        let none = BTreeSet::new();
        let mut mark = Mark {
            blobs,
            missing: &none,
            marked: &mut marked,
            absent: &mut pending_absent,
            files: &mut pending_files,
            damaged: &mut pending_damaged,
        };
        for volume in self.staged_volumes()? {
            for transition in &volume.transitions {
                for root in &transition.keep {
                    mark.root(root)?;
                }
            }
        }
        report.already_missing = absent;
        Ok((marked, files))
    }
}

/// Check the overlay `tree` of `repository` (DESIGN §7.1, A10): every node
/// and file is present, and the index it serves keeps the closure rule:
/// each listed version's `.crate` file is on the site and not a hole, and
/// each of its dependencies is met by a listed version
/// ([`agm_src_cargo::closure_problems`]). Only cargo has overlays yet.
fn check_overlay(
    blobs: &StoreReader,
    repository: &str,
    tree: &Hash,
    missing: &BTreeSet<Hash>,
    report: &mut VerifyReport,
) -> Result<(), Error> {
    let mut files = Vec::new();
    let mut stack = vec![(*tree, String::new())];
    while let Some((hash, prefix)) = stack.pop() {
        report.blobs += 1;
        let Some(bytes) = blobs.get(&hash)? else {
            report
                .problems
                .push(format!("{repository}: overlay node {hash} is missing"));
            continue;
        };
        match Node::decode(&bytes) {
            Ok(Node::Directory(entries)) => {
                for entry in entries {
                    let path = if prefix.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{prefix}/{}", entry.name)
                    };
                    match entry.kind {
                        EntryKind::Tree => stack.push((entry.hash, path)),
                        EntryKind::File => {
                            report.blobs += 1;
                            match blobs.get(&entry.hash)? {
                                Some(bytes) => files.push(IndexFile { path, bytes }),
                                None => report
                                    .problems
                                    .push(format!("{repository}: overlay file {path} is missing")),
                            }
                        }
                    }
                }
            }
            Ok(Node::Bucket { children, .. }) => {
                stack.extend(
                    children
                        .into_iter()
                        .map(|child| (child.hash, prefix.clone())),
                );
            }
            Err(error) => report
                .problems
                .push(format!("{repository}: overlay node {hash}: {error}")),
        }
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    // The check takes a plain predicate; a store error is kept aside and
    // returned after it.
    let failed = std::cell::RefCell::new(None);
    let present = |hash: &Hash| {
        !missing.contains(hash)
            && blobs.contains(hash).unwrap_or_else(|error| {
                failed.borrow_mut().get_or_insert(error);
                false
            })
    };
    let problems = closure_problems(&files, &present);
    if let Some(error) = failed.into_inner() {
        return Err(error.into());
    }
    report.problems.extend(
        problems
            .into_iter()
            .map(|problem| format!("{repository}: {problem}")),
    );
    Ok(())
}

/// The root document of `hash`, if it is present and parses.
fn root_document(blobs: &StoreReader, hash: &Hash) -> Result<Option<Root>, Error> {
    let Some(bytes) = blobs.get(hash)? else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&bytes).map_err(|error| Error::State {
        repository: "-".to_string(),
        message: format!("an unreadable root: {error}"),
    })?;
    Root::from_cjson(text)
        .map(Some)
        .map_err(|error| Error::State {
            repository: "-".to_string(),
            message: format!("an invalid root: {error}"),
        })
}

/// The marking walk of GC.
struct Mark<'a, 'r> {
    /// The store, in one read transaction.
    blobs: &'a StoreReader<'r>,
    /// The repository's missing set.
    missing: &'a BTreeSet<Hash>,
    /// Every blob reached so far.
    marked: &'a mut BTreeSet<Hash>,
    /// Roots and nodes reached but not present.
    absent: &'a mut Vec<Hash>,
    /// Files reached, not in the missing set: checked present afterwards,
    /// against the store's sorted list, not probed one by one in tree
    /// order (R36).
    files: &'a mut BTreeSet<Hash>,
    /// Whether a root or node could not be read.
    damaged: &'a mut bool,
}

impl Mark<'_, '_> {
    fn root(&mut self, root: &Hash) -> Result<(), Error> {
        if !self.marked.insert(*root) {
            return Ok(());
        }
        let Some(document) = root_document(self.blobs, root)? else {
            self.absent.push(*root);
            *self.damaged = true;
            return Ok(());
        };
        self.node(&document.tree)
    }

    fn node(&mut self, node: &Hash) -> Result<(), Error> {
        if !self.marked.insert(*node) {
            return Ok(());
        }
        let Some(bytes) = self.blobs.get(node)? else {
            self.absent.push(*node);
            *self.damaged = true;
            return Ok(());
        };
        let Ok(node) = Node::decode(&bytes) else {
            // A node that does not decode leaves its children unknown.
            *self.damaged = true;
            return Ok(());
        };
        match node {
            Node::Directory(entries) => {
                for entry in entries {
                    match entry.kind {
                        EntryKind::File => {
                            if self.missing.contains(&entry.hash) {
                                continue;
                            }
                            if self.marked.insert(entry.hash) {
                                self.files.insert(entry.hash);
                            }
                        }
                        EntryKind::Tree => self.node(&entry.hash)?,
                    }
                }
            }
            Node::Bucket { children, .. } => {
                for child in children {
                    self.node(&child.hash)?;
                }
            }
        }
        Ok(())
    }
}

/// The files of `files` that `present`, the store's sorted list, lacks: a
/// merge of two sorted sequences.
fn absent_files(files: &BTreeSet<Hash>, present: &[Hash]) -> Vec<Hash> {
    let mut absent = Vec::new();
    let mut present = present.iter().peekable();
    for file in files {
        while present.next_if(|hash| *hash < file).is_some() {}
        if present.peek() != Some(&file) {
            absent.push(*file);
        }
    }
    absent
}

/// The walk of one kept root by `verify`.
struct Walk<'a, 'r> {
    /// The store, in one read transaction.
    blobs: &'a StoreReader<'r>,
    /// The repository's missing set.
    missing: &'a BTreeSet<Hash>,
    /// The leaves to hash after the walk, with the size the tree gives.
    leaves: &'a mut BTreeSet<(Hash, u64)>,
    /// The report.
    report: &'a mut VerifyReport,
    /// The files and bytes of the leaves walked.
    totals: (u64, u64),
}

impl Walk<'_, '_> {
    /// Walk the root; `false` if it is missing or unreadable.
    fn root(&mut self, root: &Hash) -> Result<bool, Error> {
        let Some(bytes) = self.blobs.get(root)? else {
            self.problem(format!("root {} is missing", root.to_hex()));
            return Ok(false);
        };
        self.report.blobs += 1;
        if Hash::of(&bytes) != *root {
            self.problem(format!("root {} does not hash to its id", root.to_hex()));
        }
        let Some(document) = root_document(self.blobs, root)? else {
            self.problem(format!("root {} is unreadable", root.to_hex()));
            return Ok(false);
        };
        self.node(&document.tree)?;
        Ok(true)
    }

    fn problem(&mut self, problem: String) {
        self.report.problems.push(problem);
    }

    fn node(&mut self, node: &Hash) -> Result<(), Error> {
        let Some(bytes) = self.blobs.get(node)? else {
            self.problem(format!("tree node {} is missing", node.to_hex()));
            return Ok(());
        };
        self.report.blobs += 1;
        if Hash::of(&bytes) != *node {
            self.problem(format!(
                "tree node {} does not hash to its id",
                node.to_hex()
            ));
            return Ok(());
        }
        let node = match Node::decode(&bytes) {
            Ok(node) => node,
            Err(e) => {
                self.problem(format!("tree node {} does not decode: {e}", node.to_hex()));
                return Ok(());
            }
        };
        match node {
            Node::Directory(entries) => {
                for entry in entries {
                    match entry.kind {
                        EntryKind::File => {
                            self.totals.0 += 1;
                            self.totals.1 += entry.size;
                            if !self.missing.contains(&entry.hash) {
                                self.leaves.insert((entry.hash, entry.size));
                            }
                        }
                        EntryKind::Tree => self.node(&entry.hash)?,
                    }
                }
            }
            Node::Bucket { children, .. } => {
                for child in children {
                    self.node(&child.hash)?;
                }
            }
        }
        Ok(())
    }
}

/// Hash every leaf once, streamed, in hash order, and check it against the
/// size the trees give it.
fn check_leaves(
    blobs: &StoreReader,
    leaves: &BTreeSet<(Hash, u64)>,
    report: &mut VerifyReport,
) -> Result<(), Error> {
    // The same hash under two sizes is hashed once.
    let mut last: Option<(Hash, Option<u64>)> = None;
    for &(hash, size) in leaves {
        let actual_size = match last {
            Some((previous, actual)) if previous == hash => actual,
            _ => {
                let actual = hash_leaf(blobs, &hash, report)?;
                last = Some((hash, actual));
                actual
            }
        };
        if let Some(actual) = actual_size
            && actual != size
        {
            report.problems.push(format!(
                "leaf {} is {actual} bytes, the tree says {size}",
                hash.to_hex()
            ));
        }
    }
    Ok(())
}

/// Hash one leaf and return its size when it hashes to its id.
fn hash_leaf(
    blobs: &StoreReader,
    hash: &Hash,
    report: &mut VerifyReport,
) -> Result<Option<u64>, Error> {
    // Streamed: a leaf can be larger than memory.
    let Some(blob) = blobs.open_blob(hash)? else {
        report.problems.push(format!(
            "leaf {} is neither present nor in the missing set",
            hash.to_hex()
        ));
        return Ok(None);
    };
    report.blobs += 1;
    match Hash::of_reader(blob) {
        Ok((actual, _)) if actual != *hash => {
            report
                .problems
                .push(format!("leaf {} does not hash to its id", hash.to_hex()));
            Ok(None)
        }
        Ok((_, size)) => Ok(Some(size)),
        Err(error) => {
            report
                .problems
                .push(format!("leaf {} cannot be read: {error}", hash.to_hex()));
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import::ImportStore;
    use agm_core::root::Kind;
    use agm_core::tree::{self, Entry};
    use agm_core::volume::{Base, File, FileKind, Transition};

    #[test]
    fn absent_files_are_found_by_a_merge_with_the_sorted_list() {
        let hash = |n: u8| Hash::of(&[n]);
        let mut present: Vec<Hash> = [1, 2, 4, 6].map(hash).to_vec();
        present.sort();
        let files: std::collections::BTreeSet<Hash> =
            [1, 3, 4, 5, 7].map(hash).into_iter().collect();
        let mut expected: Vec<Hash> = [3, 5, 7].map(hash).to_vec();
        expected.sort();
        assert_eq!(super::absent_files(&files, &present), expected);
        assert_eq!(super::absent_files(&files, &[]).len(), 5);
        assert_eq!(
            super::absent_files(&std::collections::BTreeSet::new(), &present),
            Vec::new()
        );
    }

    fn temp_root(tag: &str) -> agm_testutil::TestDir {
        agm_testutil::TestDir::new(&format!("gc-{tag}"))
    }

    fn hash(byte: u8) -> Hash {
        Hash::from_bytes([byte; 32])
    }

    /// Build a one-file tree in the store and a root document over it.
    fn build_snapshot(site: &ImportStore, payload: &[u8], name: &str) -> (Hash, Hash) {
        let leaf = Hash::of(payload);
        let root_doc = Root {
            repository: "r".to_string(),
            kind: Kind::Http,
            seq: 1,
            created: "2026-12-08T19:47:50Z".to_string(),
            upstream_point: "test".to_string(),
            parent: None,
            tree: Hash::of(b"placeholder"),
            files: 1,
            bytes: payload.len() as u64,
            view: None,
        };
        let tree_hash = tree::write_node(
            site.store(),
            vec![Entry::file(name, leaf, payload.len() as u64)],
        )
        .expect("write the tree");
        let mut document = root_doc;
        document.tree = tree_hash;
        let text = document.to_cjson().expect("root cjson");
        let root = Hash::of(text.as_bytes());
        site.store()
            .insert(&root, text.as_bytes())
            .expect("root blob");
        (root, leaf)
    }

    fn apply_seed(store_handle: &ImportStore, snapshot: Hash, blob: Hash, size: u64) -> Transition {
        let transition = Transition {
            repository: "r".to_string(),
            bases: vec![None],
            result: Base {
                seq: 1,
                root: snapshot,
            },
            keep: vec![snapshot],
            needs: vec![],
            files: vec![File {
                kind: FileKind::Blob,
                path: "files/aa/bb-payload.bin".to_string(),
                sha256: blob,
                size,
                repo: None,
                prerequisites: vec![],
                tips: vec![],
            }],
        };
        let volume = agm_core::volume::Volume {
            bundle: "20261208T1947Z-3f2a9c1e".to_string(),
            volume: 1,
            volumes: 1,
            created: "2026-12-08T19:47:50Z".to_string(),
            transitions: vec![transition.clone()],
            meta: vec![],
            archives: vec![],
            trust: vec![],
            totals: agm_core::volume::Totals {
                blobs: 1,
                bytes: size,
            },
        };
        store_handle.apply(&volume, &transition).expect("apply");
        transition
    }

    fn fixture(tag: &str) -> (agm_testutil::TestDir, ImportStore) {
        let root = temp_root(tag);
        let site = ImportStore::open(&root).expect("open");
        (root, site)
    }

    #[test]
    fn gc_keeps_what_the_kept_roots_reach() {
        let (_root, site) = fixture("keep");
        let payload = b"reachable bytes";
        let (root, leaf) = build_snapshot(&site, payload, "payload.bin");
        site.stage_blob(&leaf, payload).expect("stage the leaf");
        apply_seed(&site, root, leaf, payload.len() as u64);
        // An unreachable blob of the same size.
        let stray = b"unreachable!!";
        let stray_hash = Hash::of(stray);
        site.store().insert(&stray_hash, stray).expect("stray");

        let report = site.gc().expect("gc");
        assert_eq!(report.removed, 1);
        assert_eq!(report.bytes_freed, stray.len() as u64);
        assert!(report.kept >= 3, "root, node and leaf are kept");
        assert!(site.store().contains(&root).expect("root"));
        assert!(site.store().contains(&leaf).expect("leaf"));
        assert!(!site.store().contains(&stray_hash).expect("stray gone"));
        assert_eq!(report.already_missing, Vec::new());
    }

    #[test]
    fn gc_keeps_a_blob_whose_node_is_unreadable() {
        let (_root, site) = fixture("damaged");
        let payload = b"payload";
        let (root, leaf) = build_snapshot(&site, payload, "payload.bin");
        site.stage_blob(&leaf, payload).expect("stage the leaf");
        apply_seed(&site, root, leaf, payload.len() as u64);
        // Corrupt the tree node: gc must not delete what it cannot see
        // through, and must not make the damage worse.
        let document = root_document(&site.store().reader().expect("reader"), &root)
            .expect("root")
            .expect("some root");
        site.store()
            .remove(&document.tree)
            .expect("remove the node");
        let report = site.gc().expect("gc");
        assert!(
            report.damaged,
            "a missing node means the mark is incomplete"
        );
        assert!(report.already_missing.contains(&document.tree));
        assert_eq!(report.removed, 0, "nothing is deleted from a damaged store");
        assert!(site.store().contains(&leaf).expect("leaf kept"));
    }

    #[test]
    fn verify_catches_a_corrupted_leaf() {
        let (root_dir, site) = fixture("verify-corrupt");
        // Larger than the inline limit, so the leaf is a file to damage.
        let payload = vec![7u8; 100_000];
        let (root, leaf) = build_snapshot(&site, &payload, "payload.bin");
        site.stage_blob(&leaf, &payload).expect("stage the leaf");
        apply_seed(&site, root, leaf, payload.len() as u64);
        assert!(site.verify().expect("verify").ok());
        let hex = leaf.to_hex();
        let path = root_dir
            .join("store/objects")
            .join(&hex[..2])
            .join(&hex[2..]);
        let mut bytes = std::fs::read(&path).expect("the leaf is a file");
        bytes[50_000] ^= 1;
        std::fs::write(&path, bytes).expect("damage the leaf");
        let report = site.verify().expect("verify");
        assert_eq!(
            report.problems,
            vec![format!("leaf {hex} does not hash to its id")]
        );
    }

    #[test]
    fn verify_accepts_an_intact_store() {
        let (_root, site) = fixture("verify-ok");
        let payload = b"intact payload";
        let (root, leaf) = build_snapshot(&site, payload, "payload.bin");
        site.stage_blob(&leaf, payload).expect("stage the leaf");
        apply_seed(&site, root, leaf, payload.len() as u64);
        let report = site.verify().expect("verify");
        assert!(report.ok(), "{:?}", report.problems);
        assert_eq!(report.repositories, 1);
        assert_eq!(report.roots, 1);
        assert!(report.blobs >= 3);
    }

    #[test]
    fn verify_accepts_a_leaf_that_is_in_the_missing_set() {
        let (_root, site) = fixture("verify-hole");
        let payload = b"never delivered";
        let leaf = Hash::of(payload);
        let (root, _) = build_snapshot(&site, payload, "payload.bin");
        // Apply without staging the leaf: it becomes a hole.
        apply_seed(&site, root, leaf, payload.len() as u64);
        let state = site.state("r").expect("state").expect("some state");
        assert_eq!(state.missing, vec![leaf]);
        let report = site.verify().expect("verify");
        assert!(report.ok(), "{:?}", report.problems);
    }

    #[test]
    fn verify_reports_wrong_totals() {
        let (_root, site) = fixture("verify-totals");
        let payload = b"payload";
        let (root, leaf) = build_snapshot(&site, payload, "payload.bin");
        site.stage_blob(&leaf, payload).expect("stage the leaf");
        apply_seed(&site, root, leaf, payload.len() as u64);
        // Rewrite the root document with a wrong file count under its hash.
        let document = root_document(&site.store().reader().expect("reader"), &root)
            .expect("root")
            .expect("some root");
        let mut broken = document;
        broken.files = 99;
        let text = broken.to_cjson().expect("cjson");
        let new_root = Hash::of(text.as_bytes());
        site.store()
            .insert(&new_root, text.as_bytes())
            .expect("insert");
        let mut state = site.state("r").expect("state").expect("some state");
        state.keep = vec![new_root];
        state.root = Some(new_root);
        state.live = Some(new_root);
        crate::state::save(
            &site.root.join(crate::import::STATE_DIR),
            &crate::state::Document::from_repo(&state, &[]),
        )
        .expect("save");
        let report = site.verify().expect("verify");
        assert!(
            report
                .problems
                .iter()
                .any(|problem| problem.contains("totals say")),
            "{:?}",
            report.problems
        );
    }

    #[test]
    fn an_empty_store_verifies_and_gcs_to_nothing() {
        let (_root, site) = fixture("empty");
        let report = site.verify().expect("verify");
        assert!(report.ok());
        assert_eq!(report.repositories, 0);
        let report = site.gc().expect("gc");
        assert_eq!(report.removed, 0);
    }

    #[test]
    fn an_unused_hash_helper_is_not_dead() {
        // Keep the helper used by future fixtures.
        assert_eq!(hash(0x01).to_hex().len(), 64);
    }
}
