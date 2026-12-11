//! The `agm import` command: reading a volume directory and applying its
//! transitions (protocol §5.5, §6.1, §6.3 and §7).
//!
//! The archives are only transport; the signed `volume.json` is the
//! authority (protocol §5.5). [`run`] parses it, collects what the volume
//! holds — a payload entry by its listed logical path, a structural entry
//! by the `<hh><h12>` prefix of its path — stages the blobs a kept root
//! reaches, and then applies the transitions one at a time.
//!
//! Reading is the attack surface, so every entry is matched by name, read
//! no further than the manifest's sizes allow, and staged only after its
//! bytes hash to what it claims. An entry that matches nothing is counted
//! and dropped, and an archive that is gone leaves holes rather than
//! failing the volume (protocol §5.5).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::Path;

use agm_archive::reader::{self, Entry, Limits};
use agm_core::root::Root;
use agm_core::store::Hash;
use agm_core::tree::{EntryKind, Node};
use agm_core::volume::{FileKind, Transition, Volume};
use agm_import::import::STAGING_DIR;
use agm_import::{Error as ImportError, ImportStore, staging};

use jiff::Timestamp;

use crate::{NEWEST_SIGNATURE_FILE, SIGNATURE_FILE, VOLUME_FILE};

/// What one import run did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Report {
    /// One line per transition: `<repository> <seq> <tid-or-dash> <status>`.
    pub lines: Vec<String>,
    /// Lines for stderr: a transition that failed, or a result that is
    /// recorded but not live yet.
    pub notes: Vec<String>,
    /// Whether a transition failed for a reason other than waiting for its
    /// base.
    pub failed: bool,
    /// How many transitions moved their repository forward.
    pub applied: u64,
    /// How many transitions the repository is not at a base of.
    pub waiting: u64,
    /// How many blobs the run staged.
    pub staged: u64,
    /// How many entries matched neither a payload file nor a structural
    /// blob, and were dropped.
    pub ignored: u64,
    /// The fingerprint of the trusted signer whose signature was accepted.
    pub signer: Option<String>,
}

impl Report {
    /// Whether no transition failed.
    #[must_use]
    pub fn ok(&self) -> bool {
        !self.failed
    }

    /// The summary line: `applied <n>, waiting <m>, staged <k> blobs`.
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "applied {}, waiting {}, staged {} blobs",
            self.applied, self.waiting, self.staged
        )
    }
}

/// Check `volume.json.sig` beside the manifest against the trust store of
/// the site and the age bound (protocol §9.2), and return what was
/// accepted.
///
/// The signature file is read no further than [`agm_sign::MAX_SIGNATURE`]
/// bytes, since it comes from the same media as the payload. An empty trust
/// store accepts nothing: a site trusts no volume before `agm trust add`.
fn check_signature(
    volume_dir: &Path,
    manifest: &[u8],
    store_dir: &Path,
) -> Result<agm_sign::Verification, String> {
    let path = volume_dir.join(SIGNATURE_FILE);
    let signature = read_bounded(&path, agm_sign::MAX_SIGNATURE).map_err(|error| match error {
        Bounded::Missing => format!("bad-signature: {} is missing", path.display()),
        Bounded::TooLarge => format!(
            "bad-signature: {} is larger than {} bytes",
            path.display(),
            agm_sign::MAX_SIGNATURE
        ),
        Bounded::Io(error) => format!("reading {}: {error}", path.display()),
    })?;
    let trust = crate::read_trust(store_dir)?;
    if trust.fingerprints().is_empty() {
        return Err("untrusted-signer: the trust store is empty; run `agm trust add` first".into());
    }
    agm_sign::verify_volume_signature(&signature, manifest, &trust, &agm_sign::REQUIRED_ALGORITHMS)
        .and_then(|verification| {
            agm_sign::check_age(verification.created, newest_signature(store_dir)?)?;
            Ok(verification)
        })
        .map_err(|error| format!("{}: {error}", signature_code(&error)))
}

/// The creation time of the newest signature the store accepted, if any.
fn newest_signature(store_dir: &Path) -> Result<Option<Timestamp>, agm_sign::Error> {
    let path = store_dir.join(NEWEST_SIGNATURE_FILE);
    match fs::read_to_string(&path) {
        Ok(text) => text
            .trim()
            .parse::<Timestamp>()
            .map(Some)
            .map_err(|error| agm_sign::Error::Trust(format!("{}: {error}", path.display()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(agm_sign::Error::Trust(format!(
            "{}: {error}",
            path.display()
        ))),
    }
}

/// Advance the store's newest accepted signature time to `created`, if it
/// is newer.
fn record_newest_signature(store_dir: &Path, created: Timestamp) -> Result<(), String> {
    let newest = newest_signature(store_dir).map_err(|error| error.to_string())?;
    if newest.is_some_and(|newest| newest >= created) {
        return Ok(());
    }
    let path = store_dir.join(NEWEST_SIGNATURE_FILE);
    crate::write_atomic(&path, format!("{created}\n").as_bytes())
        .map_err(|error| format!("writing {}: {error}", path.display()))
}

/// The protocol §6.5 code of a rejected signature.
fn signature_code(error: &agm_sign::Error) -> &'static str {
    match error {
        agm_sign::Error::Untrusted
        | agm_sign::Error::NotSignedByCertificate
        | agm_sign::Error::Revoked { .. } => "untrusted-signer",
        agm_sign::Error::PolicyNotMet { .. } => "policy-not-met",
        agm_sign::Error::TooOld { .. } => "signature-too-old",
        _ => "bad-signature",
    }
}

/// Why [`read_bounded`] failed.
enum Bounded {
    /// The file does not exist.
    Missing,
    /// The file is larger than the bound.
    TooLarge,
    /// Reading failed.
    Io(std::io::Error),
}

/// Read the whole file at `path`, refusing one larger than `limit` bytes
/// without reading past `limit + 1`.
fn read_bounded(path: &Path, limit: usize) -> Result<Vec<u8>, Bounded> {
    let file = fs::File::open(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Bounded::Missing
        } else {
            Bounded::Io(error)
        }
    })?;
    let mut bytes = Vec::new();
    let cap = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
    file.take(cap)
        .read_to_end(&mut bytes)
        .map_err(Bounded::Io)?;
    if bytes.len() > limit {
        return Err(Bounded::TooLarge);
    }
    Ok(bytes)
}

/// What one run staged from the volume. Only hashes are kept: every
/// entry is streamed into staging as it is read (protocol §6.2).
#[derive(Debug, Default)]
struct Collected {
    /// Payload blobs: the entries whose bytes hash to a listed file.
    payload: BTreeSet<Hash>,
    /// Structural blobs: the entries whose bytes hash to the `<hh><h12>`
    /// prefix of their path.
    structural: BTreeSet<Hash>,
    /// The structural blobs this run placed in staging, as opposed to ones
    /// an earlier volume left there; only these are taken back when they
    /// turn out not to be reachable.
    placed: BTreeSet<Hash>,
    /// Entries that matched nothing and were not used.
    ignored: u64,
}

/// Import the volume in `volume_dir` into the store in `store_dir`, and
/// report what each transition did.
///
/// `verify` re-reads what was staged before the main store is written, the
/// way `agm export` re-reads the medium it wrote (protocol §5.8); the
/// `--no-verify` flag turns that off.
///
/// Nothing is read from the archives, and nothing is staged, until the
/// signatures over the exact bytes of `volume.json` satisfy the site's
/// trust store (protocol §6.1 check 2, §9.2).
///
/// # Errors
/// Returns the message for stderr when the manifest cannot be read or
/// parsed, its signature is missing or not accepted (the message starts
/// with the protocol §6.5 code), an archive cannot be scanned, a blob
/// cannot be staged or committed, or a repository state cannot be read.
pub(crate) fn run(volume_dir: &Path, store_dir: &Path, verify: bool) -> Result<Report, String> {
    let manifest = volume_dir.join(VOLUME_FILE);
    let bytes =
        fs::read(&manifest).map_err(|error| format!("reading {}: {error}", manifest.display()))?;
    let verification = check_signature(volume_dir, &bytes, store_dir)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| format!("parse-error: {} is not UTF-8", manifest.display()))?;
    let volume =
        Volume::from_cjson(text).map_err(|error| format!("{}: {error}", manifest.display()))?;
    let store = ImportStore::open(store_dir).map_err(|error| error.to_string())?;

    let mut collected = Collected::default();
    let expected = payload_files(&volume);
    scan_payload(volume_dir, &volume, &store, &expected, &mut collected)?;
    scan_structural(volume_dir, &volume, &store, &mut collected)?;

    // A structural blob is authenticated by being reachable from a root in
    // `keep`, not by being listed, so only the reachable ones are used
    // (protocol §5.2, §6.1); the others this run staged are taken back.
    let reachable = reachable(&volume, &collected.structural, &store)?;
    let Collected {
        payload,
        structural,
        placed,
        ignored,
    } = collected;
    for hash in placed.difference(&reachable) {
        if !payload.contains(hash) {
            store
                .unstage(hash)
                .map_err(|error| format!("unstaging {hash}: {error}"))?;
        }
    }
    let structural_hashes: Vec<Hash> = structural.intersection(&reachable).copied().collect();
    let hashes: Vec<Hash> = payload
        .iter()
        .chain(&structural_hashes)
        .copied()
        .collect::<BTreeSet<Hash>>()
        .into_iter()
        .collect();
    let mut report = Report {
        staged: count(hashes.len()),
        ignored,
        signer: Some(verification.fingerprint.clone()),
        ..Report::default()
    };
    if verify {
        verify_staged(&store, &hashes)?;
    }
    // `apply` commits the transition's listed files; a structural blob is
    // not one of them, so moving the reachable ones into the main store is
    // this command's step (protocol §6.3 step 2).
    for hash in &structural_hashes {
        store
            .commit_staged(hash)
            .map_err(|error| format!("committing {hash}: {error}"))?;
    }
    for transition in &volume.transitions {
        apply_transition(&store, &volume, transition, &mut report);
    }
    record_newest_signature(store_dir, verification.created)?;
    Ok(report)
}

/// The payload files of the volume by logical path, with the hash and the
/// size they must have (protocol §5.3).
///
/// A git bundle is left out: importing one is a verify and a fetch, which
/// this command does not do yet, so a bundle stays a hole
/// (protocol §6.3 step 1).
fn payload_files(volume: &Volume) -> BTreeMap<String, (Hash, u64)> {
    let mut files = BTreeMap::new();
    for transition in &volume.transitions {
        for file in &transition.files {
            if file.kind == FileKind::Blob {
                files.insert(file.path.clone(), (file.sha256, file.size));
            }
        }
    }
    files
}

/// Read the payload archives and stage every entry whose bytes hash to a
/// listed payload file (protocol §5.5, §6.1), streaming each one.
///
/// # Errors
/// Returns the message for stderr when an archive cannot be read.
fn scan_payload(
    volume_dir: &Path,
    volume: &Volume,
    store: &ImportStore,
    expected: &BTreeMap<String, (Hash, u64)>,
    collected: &mut Collected,
) -> Result<(), String> {
    // One limit for the whole set, the largest listed size plus one, so an
    // entry that grew in transit is cut off (protocol §5.5).
    let limit = expected
        .values()
        .map(|&(_, size)| size)
        .max()
        .unwrap_or_default()
        .saturating_add(1);
    let limits = Limits {
        max_entry_bytes: limit,
    };
    for archive in &volume.archives {
        let path = volume_dir.join(archive);
        let Some(summary) = scan_archive(&path, limits, |entry| {
            let entry_path = entry.path().to_string();
            let Some(&(hash, size)) = expected.get(&entry_path) else {
                collected.ignored += 1;
                return Ok(());
            };
            let Some(incoming) = receive_entry(store, entry)? else {
                collected.ignored += 1;
                return Ok(());
            };
            if entry.oversize() || incoming.size() != size || incoming.hash() != hash {
                // Altered bytes are never stored: dropping `incoming`
                // removes them, and the file is a hole (protocol §6.1).
                collected.ignored += 1;
                return Ok(());
            }
            incoming.keep().map_err(std::io::Error::other)?;
            collected.payload.insert(hash);
            Ok(())
        })?
        else {
            continue;
        };
        collected.ignored += count(summary.skipped.len());
    }
    Ok(())
}

/// Read the structural archives and stage every entry whose bytes hash to
/// the `<hh><h12>` prefix of its own path (protocol §6.1).
///
/// # Errors
/// Returns the message for stderr when an archive cannot be read.
fn scan_structural(
    volume_dir: &Path,
    volume: &Volume,
    store: &ImportStore,
    collected: &mut Collected,
) -> Result<(), String> {
    for meta in &volume.meta {
        let path = volume_dir.join(&meta.file);
        let limits = Limits {
            max_entry_bytes: meta.max_blob.saturating_add(1),
        };
        let Some(summary) = scan_archive(&path, limits, |entry| {
            let Some(prefix) = structural_prefix(entry.path()) else {
                collected.ignored += 1;
                return Ok(());
            };
            let Some(incoming) = receive_entry(store, entry)? else {
                collected.ignored += 1;
                return Ok(());
            };
            let hash = incoming.hash();
            if entry.oversize() || !hash.to_hex().starts_with(&prefix) {
                collected.ignored += 1;
                return Ok(());
            }
            if incoming.keep().map_err(std::io::Error::other)? {
                collected.placed.insert(hash);
            }
            collected.structural.insert(hash);
            Ok(())
        })?
        else {
            continue;
        };
        collected.ignored += count(summary.skipped.len());
    }
    Ok(())
}

/// Stream one archive entry into staging.
///
/// An entry that cannot be read to its end, such as one whose ZIP checksum
/// fails, was altered in transit: it is `None`, a hole, and the rest of
/// the archive is still read (protocol §5.5). Only a failure to write
/// staging is an error.
///
/// # Errors
/// Returns an error if staging cannot be written.
fn receive_entry(
    store: &ImportStore,
    entry: &mut Entry<'_>,
) -> std::io::Result<Option<agm_import::Incoming>> {
    let mut watched = Watched {
        inner: entry,
        failed: false,
    };
    match store.receive(&mut watched) {
        Ok(incoming) => Ok(Some(incoming)),
        Err(_) if watched.failed => Ok(None),
        Err(error) => Err(std::io::Error::other(error)),
    }
}

/// A reader that remembers whether its source failed, to tell a damaged
/// entry from a staging write error.
struct Watched<'a, 'b> {
    /// The entry being read.
    inner: &'a mut Entry<'b>,
    /// Whether a read from it failed.
    failed: bool,
}

impl Read for Watched<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf).inspect_err(|_| self.failed = true)
    }
}

/// Scan one archive; a file that is not there is an archive that was lost
/// or quarantined in transit, whose entries all become holes
/// (protocol §5.5 case 4).
///
/// # Errors
/// Returns the message for stderr when the archive cannot be read.
fn scan_archive(
    path: &Path,
    limits: Limits,
    sink: impl FnMut(&mut Entry<'_>) -> std::io::Result<()>,
) -> Result<Option<reader::Summary>, String> {
    match reader::scan(path, limits, sink) {
        Ok(summary) => Ok(Some(summary)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("reading {}: {error}", path.display())),
    }
}

/// Every root, tree node and leaf reachable from the transitions' kept
/// roots, taking the blobs the volume staged and those the store already
/// has (protocol §6.1, §6.3 step 4). Nodes are read one at a time.
///
/// # Errors
/// Returns the message for stderr when the main store cannot be read.
fn reachable(
    volume: &Volume,
    structural: &BTreeSet<Hash>,
    store: &ImportStore,
) -> Result<BTreeSet<Hash>, String> {
    let mut seen = BTreeSet::new();
    let mut stack: Vec<Hash> = volume
        .transitions
        .iter()
        .flat_map(|transition| transition.keep.iter().copied())
        .collect();
    while let Some(hash) = stack.pop() {
        if !seen.insert(hash) {
            continue;
        }
        let Some(bytes) = held(structural, store, &hash)? else {
            // A structural blob that is neither in the volume nor in the
            // store: its subtree is unknown until a later volume brings it.
            continue;
        };
        if let Ok(text) = std::str::from_utf8(&bytes)
            && let Ok(root) = Root::from_cjson(text)
        {
            stack.push(root.tree);
            continue;
        }
        let Ok(node) = Node::decode(&bytes) else {
            // A leaf, and nothing is below it.
            continue;
        };
        match node {
            Node::Directory(entries) => {
                for entry in entries {
                    if entry.kind == EntryKind::File {
                        seen.insert(entry.hash);
                    } else {
                        stack.push(entry.hash);
                    }
                }
            }
            Node::Bucket { children, .. } => {
                stack.extend(children.into_iter().map(|child| child.hash));
            }
        }
    }
    Ok(seen)
}

/// The bytes of the structural blob `hash`: from what the volume staged,
/// or else from the main store. A large payload leaf is never read: the
/// walk only asks for roots and nodes, and for leaves it knows only the
/// hash.
///
/// # Errors
/// Returns the message for stderr when staging or the main store cannot
/// be read.
fn held(
    structural: &BTreeSet<Hash>,
    store: &ImportStore,
    hash: &Hash,
) -> Result<Option<Vec<u8>>, String> {
    if structural.contains(hash) {
        return store.read_staged(hash).map_err(|error| error.to_string());
    }
    store.store().get(hash).map_err(|error| error.to_string())
}

/// The `<hh><h12>` of a structural logical path `meta/<hh>/<h12>-<name>`,
/// or `None` when the path does not have that shape (protocol §5.2, §6.1).
fn structural_prefix(path: &str) -> Option<String> {
    let mut segments = path.split('/');
    if segments.next()? != "meta" {
        return None;
    }
    let shard = segments.next()?;
    let name = segments.next()?;
    if segments.next().is_some() {
        return None;
    }
    let prefix = name.split_once('-')?.0;
    if shard.len() != 2 || prefix.len() != 12 {
        return None;
    }
    let hex = format!("{shard}{prefix}");
    if !hex.bytes().all(is_lower_hex) {
        return None;
    }
    Some(hex)
}

/// Whether `byte` is a lowercase hex digit.
const fn is_lower_hex(byte: u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'a'..=b'f')
}

/// Re-read every staged blob and check it against its hash, the way
/// `agm export` re-reads the medium it wrote (protocol §5.8, §6.2).
///
/// # Errors
/// Returns the message for stderr when a staged blob cannot be read or
/// does not hash to its name.
fn verify_staged(store: &ImportStore, hashes: &[Hash]) -> Result<(), String> {
    let staging = store.root.join(STAGING_DIR);
    for hash in hashes {
        let path = staging::blob_path(&staging, hash);
        let (actual, _size) = fs::File::open(&path)
            .and_then(Hash::of_reader)
            .map_err(|error| format!("reading {}: {error}", path.display()))?;
        if actual != *hash {
            return Err(format!("the staged copy of {hash} hashes to {actual}"));
        }
    }
    Ok(())
}

/// Apply one transition and record its line (protocol §6.3).
///
/// A transition that fails for a reason other than waiting for its base
/// prints its error and no status line, since none of the three statuses
/// is true of it; the run then fails.
fn apply_transition(
    store: &ImportStore,
    volume: &Volume,
    transition: &Transition,
    report: &mut Report,
) {
    let repository = &transition.repository;
    let seq = transition.result.seq;
    let tid = tid_or_dash(transition);
    // The state before the apply says whether the transition could move
    // the repository forward at all (protocol §6.3).
    let before = match store.state(repository) {
        Ok(state) => state.map_or(0, |state| state.seq),
        Err(error) => {
            report.failed = true;
            report
                .notes
                .push(format!("{repository} {seq} {tid}: {error}"));
            return;
        }
    };
    let status = match store.apply(volume, transition) {
        Ok(applied) => {
            if seq > before {
                report.applied += 1;
                if !applied.activated {
                    // The result is recorded, not live: a structural blob
                    // is still missing (protocol §6.3 step 4).
                    report.notes.push(format!(
                        "{repository} {seq} {tid}: the result root is held until its structural data is present"
                    ));
                }
                "applied"
            } else {
                // A replay or an older volume, which never rolls the
                // repository back (protocol §6.3).
                "ignored"
            }
        }
        Err(ImportError::WaitingForBase(_)) => {
            report.waiting += 1;
            "waiting"
        }
        Err(error) => {
            report.failed = true;
            report
                .notes
                .push(format!("{repository} {seq} {tid}: {error}"));
            return;
        }
    };
    report
        .lines
        .push(format!("{repository} {seq} {tid} {status}"));
}

/// The transition id, or `-` when the transition is not valid enough to
/// have one (protocol §4.2.2).
fn tid_or_dash(transition: &Transition) -> String {
    transition.tid().unwrap_or_else(|_| "-".to_string())
}

/// A count as a `u64`.
fn count(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

#[allow(clippy::missing_panics_doc, reason = "tests assert, which fail loudly")]
#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;

    use jiff::Timestamp;

    use crate::NEWEST_SIGNATURE_FILE;
    use std::path::Path;

    use agm_core::build::{SnapshotFile, SnapshotSpec, build_snapshot};
    use agm_core::naming::{self, Category};
    use agm_core::root::{Kind, Root};
    use agm_core::store::{Hash, Store};
    use agm_core::tree::{self, Entry};
    use agm_core::volume::{Base, File, FileKind, Transition};
    use agm_export::{BuiltVolume, VolumePlan, WriteOptions, write_volume};
    use agm_import::ImportStore;

    use super::run;

    const CREATED: &str = "2026-12-08T19:47:50Z";
    const BUNDLE: &str = "20261208T1947Z-3f2a9c1e";
    const REPOSITORY: &str = "crates-top5000";
    const PAYLOAD: &[u8] = b"crate bytes";
    const INDEX: &[u8] = b"Package: serde\nVersion: 1.0.210\n";

    /// A temporary directory of the test, cleaned first.
    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agm-cli-import-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    /// A byte length as a `u64`.
    fn length(bytes: &[u8]) -> u64 {
        u64::try_from(bytes.len()).expect("fits in a u64")
    }

    /// An online store holding one tiny snapshot, and the volume exported
    /// from it: one payload file and one structural index, so the volume
    /// has both kinds of archive (protocol §5.2).
    fn exported(dir: &Path) -> (BuiltVolume, Hash, Hash) {
        exported_with(dir, PAYLOAD)
    }

    /// As [`exported`], with `bytes` as the crate file.
    fn exported_with(dir: &Path, bytes: &[u8]) -> (BuiltVolume, Hash, Hash) {
        let store = Store::open(&dir.join("online")).expect("open the online store");
        let payload = Hash::of(bytes);
        store.insert(&payload, bytes).expect("insert the payload");
        let index = Hash::of(INDEX);
        store.insert(&index, INDEX).expect("insert the index");
        // The tree is written with `write_node` and the snapshot over the
        // same files with `build_snapshot`; the tree bytes are a function
        // of the file set, so the snapshot names the nodes written here.
        let host = tree::write_node(
            &store,
            vec![
                Entry::file("Packages", index, length(INDEX)),
                Entry::file("serde-1.0.210.crate", payload, length(bytes)),
            ],
        )
        .expect("write the host directory");
        let tree_hash = tree::write_node(
            &store,
            vec![Entry::tree(
                "index.crates.io",
                host,
                length(INDEX).saturating_add(length(bytes)),
            )],
        )
        .expect("write the top tree");
        let root = build_snapshot(
            &store,
            &SnapshotSpec {
                repository: REPOSITORY.to_string(),
                kind: Kind::Cargo,
                seq: 1,
                created: CREATED.to_string(),
                upstream_point: "index".to_string(),
                parent: None,
                files: vec![
                    SnapshotFile {
                        path: "index.crates.io/Packages".to_string(),
                        hash: index,
                        size: length(INDEX),
                    },
                    SnapshotFile {
                        path: "index.crates.io/serde-1.0.210.crate".to_string(),
                        hash: payload,
                        size: length(bytes),
                    },
                ],
            },
        )
        .expect("build the snapshot");
        let text = store
            .get(&root)
            .expect("read the root")
            .expect("the root is stored");
        let document =
            Root::from_cjson(std::str::from_utf8(&text).expect("the root is text")).expect("parse");
        assert_eq!(
            document.tree, tree_hash,
            "the snapshot names the tree write_node wrote"
        );

        let path = naming::logical_path(
            Category::Payload,
            &payload,
            "serde-1.0.210.crate",
            None,
            false,
        );
        let plan = VolumePlan {
            bundle: BUNDLE.to_string(),
            volume: 1,
            volumes: 1,
            created: CREATED.to_string(),
            transitions: vec![Transition {
                repository: REPOSITORY.to_string(),
                bases: vec![None],
                result: Base { seq: 1, root },
                keep: vec![root],
                needs: Vec::new(),
                files: vec![File {
                    kind: FileKind::Blob,
                    path,
                    sha256: payload,
                    size: length(bytes),
                    repo: None,
                    prerequisites: Vec::new(),
                    tips: Vec::new(),
                }],
            }],
            structural: BTreeSet::from([root, tree_hash, index]),
        };
        let built = write_volume(&plan, &store, &dir.join("media"), &WriteOptions::default())
            .expect("write the volume");
        crate::test_signing::sign(&built.path);
        (built, root, payload)
    }

    #[test]
    fn a_large_payload_streams_into_a_file() {
        // Larger than `inline_max` (64 KiB), so the store keeps it under
        // `objects/`; it travels archive → staging → store in chunks.
        let bytes: Vec<u8> = (0..3 * 1024 * 1024 + 7)
            .map(|index: u32| (index.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        let dir = temp_dir("large");
        let (built, _root, payload) = exported_with(&dir, &bytes);
        let site = dir.join("site");
        crate::test_signing::trust(&site);
        let report = run(&built.path, &site, true).expect("import the volume");
        assert!(report.ok(), "{:?}", report.notes);
        let hex = payload.to_hex();
        let object = site
            .join(agm_import::import::STORE_DIR)
            .join(agm_core::store::OBJECTS_DIR)
            .join(&hex[..2])
            .join(&hex[2..]);
        assert_eq!(fs::read(&object).expect("the payload is a file"), bytes);
        // Nothing half-received is left behind.
        let incoming = site.join(super::STAGING_DIR).join("incoming");
        let left = fs::read_dir(&incoming).map_or(0, Iterator::count);
        assert_eq!(left, 0, "temporary files left in {}", incoming.display());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_altered_payload_leaves_nothing_staged() {
        let dir = temp_dir("altered");
        let (built, _root, payload) = exported(&dir);
        // Rewrite every payload archive entry with other bytes of the same
        // length: the archive still reads, but the hash does not match.
        for archive in &built.manifest.archives {
            let path = built.path.join(archive);
            let mut data = fs::read(&path).expect("read the archive");
            if let Some(at) = data
                .windows(PAYLOAD.len())
                .position(|window| window == PAYLOAD)
            {
                data[at] ^= 0x20;
                fs::write(&path, data).expect("write the archive");
            }
        }
        let site = dir.join("site");
        crate::test_signing::trust(&site);
        let report = run(&built.path, &site, true).expect("the import runs");
        let staging = site.join(super::STAGING_DIR);
        assert!(
            !agm_import::staging::blob_path(&staging, &payload).exists(),
            "altered bytes were staged"
        );
        assert!(report.ignored > 0, "the altered entry is ignored");
        let incoming = staging.join("incoming");
        assert_eq!(fs::read_dir(&incoming).map_or(0, Iterator::count), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_volume_roundtrips_from_export_to_import() {
        let dir = temp_dir("roundtrip");
        let (built, root, payload) = exported(&dir);
        let tid = built.manifest.transitions[0]
            .tid()
            .expect("the transition has a tid");

        // The volume imports into a fresh store that trusts its signer: the
        // transition applies, its root is live and its payload file is in
        // the store.
        let site = dir.join("site");
        crate::test_signing::trust(&site);
        let report = run(&built.path, &site, true).expect("import the volume");
        assert!(report.ok(), "{:?}", report.notes);
        assert_eq!(
            report.signer.as_deref(),
            Some(crate::test_signing::key().fingerprint().as_str())
        );
        assert_eq!(report.summary(), "applied 1, waiting 0, staged 5 blobs");
        assert_eq!(report.lines, vec![format!("{REPOSITORY} 1 {tid} applied")]);
        assert_eq!(report.ignored, 0, "every entry of the volume is used");
        {
            let imported = ImportStore::open(&site).expect("open the site");
            let state = imported
                .state(REPOSITORY)
                .expect("read the state")
                .expect("the repository has a state");
            assert_eq!(state.repository, REPOSITORY);
            assert_eq!(state.seq, 1);
            assert_eq!(state.root, Some(root));
            assert_eq!(state.live, Some(root));
            assert_eq!(state.keep, vec![root]);
            assert_eq!(state.missing, Vec::new());
            assert!(
                imported
                    .store()
                    .contains(&payload)
                    .expect("contains the payload")
            );
            assert!(imported.store().contains(&root).expect("contains the root"));
            let verification = imported.verify().expect("verify the store");
            assert!(verification.ok(), "{:?}", verification.problems);
        }

        // A second import of the same volume is a replay: nothing moves and
        // nothing is lost (protocol §6.3).
        let again = run(&built.path, &site, true).expect("import again");
        assert!(again.ok(), "{:?}", again.notes);
        assert_eq!(again.summary(), "applied 0, waiting 0, staged 5 blobs");
        assert_eq!(again.lines, vec![format!("{REPOSITORY} 1 {tid} ignored")]);
        {
            let imported = ImportStore::open(&site).expect("reopen the site");
            let state = imported
                .state(REPOSITORY)
                .expect("read the state")
                .expect("the repository has a state");
            assert_eq!(state.seq, 1);
            assert_eq!(state.live, Some(root));
            assert_eq!(state.missing, Vec::new());
        }

        // A volume whose payload archive was lost still applies: the file
        // becomes a hole, and the root goes live because its structural
        // data is complete (protocol §5.5 case 4, §7.1).
        fs::remove_file(built.path.join("payload/0001.zip")).expect("remove the payload archive");
        let holes = dir.join("site-without-payload");
        crate::test_signing::trust(&holes);
        let report = run(&built.path, &holes, true).expect("import the partial volume");
        assert!(report.ok(), "{:?}", report.notes);
        assert_eq!(report.summary(), "applied 1, waiting 0, staged 4 blobs");
        let without = ImportStore::open(&holes).expect("open the site");
        let state = without
            .state(REPOSITORY)
            .expect("read the state")
            .expect("the repository has a state");
        assert_eq!(state.seq, 1);
        assert_eq!(state.root, Some(root));
        assert_eq!(state.live, Some(root), "a hole does not hold the root back");
        assert_eq!(state.missing, vec![payload]);
        assert!(
            !without
                .store()
                .contains(&payload)
                .expect("contains the payload")
        );
        let verification = without.verify().expect("verify the store");
        assert!(verification.ok(), "{:?}", verification.problems);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_verify_imports_without_reading_the_staged_copies() {
        let dir = temp_dir("no-verify");
        let (built, root, _payload) = exported(&dir);
        let site = dir.join("site");
        crate::test_signing::trust(&site);
        let report = run(&built.path, &site, false).expect("import the volume");
        assert!(report.ok(), "{:?}", report.notes);
        assert_eq!(report.summary(), "applied 1, waiting 0, staged 5 blobs");
        let imported = ImportStore::open(&site).expect("open the site");
        let state = imported
            .state(REPOSITORY)
            .expect("read the state")
            .expect("the repository has a state");
        assert_eq!(state.live, Some(root));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_manifest_that_does_not_parse_is_refused() {
        let dir = temp_dir("bad-manifest");
        let volume = dir.join("agm-20261208T1947Z-3f2a9c1e-v1");
        fs::create_dir_all(&volume).expect("create the volume directory");
        fs::write(volume.join(super::VOLUME_FILE), r#"{"agm":"volume/1"}"#)
            .expect("write the manifest");
        // Signed and trusted, so the refusal is the parser's, not the
        // signature check's.
        crate::test_signing::sign(&volume);
        let site = dir.join("site");
        crate::test_signing::trust(&site);
        let error = run(&volume, &site, true).expect_err("refused");
        assert!(error.contains("volume.json"), "{error}");
        assert!(!error.starts_with("bad-signature"), "{error}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Assert that importing `volume` into `site` is refused with `code`,
    /// and that nothing was staged or applied (protocol §6.1).
    fn assert_refused(volume: &Path, site: &Path, code: &str) {
        let error = run(volume, site, true).expect_err("the volume is refused");
        assert!(error.starts_with(&format!("{code}: ")), "{error}");
        let store = ImportStore::open(site).expect("open the site");
        assert_eq!(store.state(REPOSITORY).expect("read the state"), None);
        let staging = site.join(super::STAGING_DIR);
        let staged = fs::read_dir(&staging).map_or(0, |entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.path().is_file())
                .count()
        });
        assert_eq!(staged, 0, "nothing is staged from a refused volume");
    }

    #[test]
    fn an_unsigned_volume_is_refused() {
        let dir = temp_dir("unsigned");
        let (built, _root, _payload) = exported(&dir);
        fs::remove_file(built.path.join(crate::SIGNATURE_FILE)).expect("remove the signature");
        let site = dir.join("site");
        crate::test_signing::trust(&site);
        assert_refused(&built.path, &site, "bad-signature");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_volume_by_an_untrusted_signer_is_refused() {
        let dir = temp_dir("untrusted");
        let (built, _root, _payload) = exported(&dir);
        let other = agm_sign::SigningKey::generate("Other <other@example.com>")
            .expect("generate another key");
        let site = dir.join("site");
        crate::test_signing::trust_only(&site, &other);
        assert_refused(&built.path, &site, "untrusted-signer");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_manifest_changed_after_signing_is_refused() {
        let dir = temp_dir("tampered");
        let (built, _root, _payload) = exported(&dir);
        let manifest = built.path.join(super::VOLUME_FILE);
        let text = fs::read_to_string(&manifest).expect("read the manifest");
        let tampered = text.replacen(REPOSITORY, "crates-top5001", 1);
        assert_ne!(text, tampered, "the manifest names the repository");
        fs::write(&manifest, tampered).expect("tamper with the manifest");
        let site = dir.join("site");
        crate::test_signing::trust(&site);
        let error = run(&built.path, &site, true).expect_err("the volume is refused");
        assert!(
            error.starts_with("bad-signature: ") || error.starts_with("untrusted-signer: "),
            "{error}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_signature_older_than_the_age_bound_is_refused() {
        let dir = temp_dir("too-old");
        let (built, _root, _payload) = exported(&dir);
        let site = dir.join("site");
        crate::test_signing::trust(&site);
        // The site already accepted a volume signed 91 days from now, so a
        // signature made today is beyond the bound (protocol §9.2).
        let newest = Timestamp::now() + jiff::SignedDuration::from_hours(91 * 24);
        fs::write(site.join(NEWEST_SIGNATURE_FILE), format!("{newest}\n"))
            .expect("record a newer signature");
        assert_refused(&built.path, &site, "signature-too-old");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_import_advances_the_newest_signature_time() {
        let dir = temp_dir("newest");
        let (built, _root, _payload) = exported(&dir);
        let site = dir.join("site");
        crate::test_signing::trust(&site);
        run(&built.path, &site, true).expect("import the volume");
        let read = |site: &Path| -> Timestamp {
            fs::read_to_string(site.join(NEWEST_SIGNATURE_FILE))
                .expect("the time is recorded")
                .trim()
                .parse()
                .expect("RFC 3339")
        };
        let first = read(&site);
        // An older time never replaces a newer one.
        let later = first + jiff::SignedDuration::from_hours(1);
        fs::write(site.join(NEWEST_SIGNATURE_FILE), format!("{later}\n")).expect("write");
        run(&built.path, &site, true).expect("import again");
        assert_eq!(read(&site), later);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_trust_store_accepts_nothing() {
        let dir = temp_dir("no-trust");
        let (built, _root, _payload) = exported(&dir);
        assert_refused(&built.path, &dir.join("site"), "untrusted-signer");
        let _ = fs::remove_dir_all(&dir);
    }
}
