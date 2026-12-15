//! Tests of the volume writer against protocol §5.2, §5.3 and §5.5.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use agm_archive::options::{ArchiveFormat, Layout};
use agm_archive::reader::{self, Limits};
use agm_archive::writer::ArchiveWriter;
use agm_core::naming::{self, Category};
use agm_core::root::{Kind, Root};
use agm_core::store::{Hash, Store};
use agm_core::tree::{Entry, Node};
use agm_core::volume::{Base, File, FileKind, Transition, Volume};

use crate::{
    BlobSource, Error, VolumePlan, WriteOptions, carried_files, present_in_bases, read_back,
    write_volume,
};

const BUNDLE: &str = "20261208T1947Z-3f2a9c1e";
const CREATED: &str = "2026-12-08T19:47:50Z";
const REPOSITORY: &str = "crates-top5000";

/// An in-memory blob source.
#[derive(Debug, Default)]
struct Memory {
    blobs: BTreeMap<Hash, Vec<u8>>,
}

impl Memory {
    /// Store `bytes` and return their hash.
    fn put(&mut self, bytes: &[u8]) -> Hash {
        let hash = Hash::of(bytes);
        self.blobs.insert(hash, bytes.to_vec());
        hash
    }

    /// Forget the blob `hash`.
    fn remove(&mut self, hash: &Hash) {
        self.blobs.remove(hash);
    }
}

impl BlobSource for Memory {
    fn blob(&self, hash: &Hash) -> Result<Option<Vec<u8>>, Error> {
        Ok(self.blobs.get(hash).cloned())
    }

    fn blobs(&self) -> Result<Vec<Hash>, Error> {
        Ok(self.blobs.keys().copied().collect())
    }
}

/// A plan and the source its blobs are in.
struct Fixture {
    source: Memory,
    plan: VolumePlan,
    /// The logical paths of the payload files, in plan order.
    payload: Vec<String>,
}

/// Build a plan over one root and one tree that holds `files` as payload
/// leaves and `Packages` as a structural index leaf.
fn fixture(files: &[(&str, &[u8])]) -> Fixture {
    let mut source = Memory::default();
    let mut entries = Vec::new();
    let mut plan_files = Vec::new();
    let mut payload_paths = Vec::new();
    for (name, bytes) in files {
        let blob_hash = source.put(bytes);
        let size = u64::try_from(bytes.len()).unwrap();
        let path = naming::logical_path(Category::Payload, &blob_hash, name, None, false);
        entries.push(Entry::file(*name, blob_hash, size));
        plan_files.push(File {
            kind: FileKind::Blob,
            path: path.clone(),
            sha256: blob_hash,
            size,
            repo: None,
            prerequisites: Vec::new(),
            tips: Vec::new(),
        });
        payload_paths.push(path);
    }
    let index = b"Package: serde\nVersion: 1.0.210\n";
    let index_hash = source.put(index);
    entries.push(Entry::file(
        "Packages",
        index_hash,
        u64::try_from(index.len()).unwrap(),
    ));
    entries.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
    let tree = source.put(&Node::Directory(entries).encode().unwrap());
    let root = Root {
        repository: REPOSITORY.to_string(),
        kind: Kind::Cargo,
        seq: 1,
        created: CREATED.to_string(),
        upstream_point: "index".to_string(),
        parent: None,
        tree,
        files: u64::try_from(files.len()).unwrap(),
        bytes: 0,
        view: None,
    };
    let root_hash = source.put(root.to_cjson().unwrap().as_bytes());
    assert_eq!(root.id().unwrap(), root_hash);
    let transition = Transition {
        repository: REPOSITORY.to_string(),
        bases: vec![None],
        result: Base {
            seq: 1,
            root: root_hash,
        },
        keep: vec![root_hash],
        needs: Vec::new(),
        files: plan_files,
    };
    // Roots and tree nodes are structural wherever they are reached; the
    // `Packages` index file is structural only because its source declares
    // it (protocol §2).
    let structural = BTreeSet::from([root_hash, tree, index_hash]);
    Fixture {
        source,
        plan: VolumePlan {
            bundle: BUNDLE.to_string(),
            volume: 1,
            volumes: 1,
            created: CREATED.to_string(),
            transitions: vec![transition],
            structural,
            trust: Vec::new(),
        },
        payload: payload_paths,
    }
}

/// Build a snapshot root whose tree holds `leaves`, and return the root
/// hash and the tree hash. The leaves must be sorted by name.
fn root_with(
    source: &mut Memory,
    seq: u64,
    parent: Option<Hash>,
    leaves: &[(&str, Hash, u64)],
) -> (Hash, Hash) {
    let entries = leaves
        .iter()
        .map(|(name, hash, size)| Entry::file(*name, *hash, *size))
        .collect();
    let tree = source.put(&Node::Directory(entries).encode().unwrap());
    let root = Root {
        repository: REPOSITORY.to_string(),
        kind: Kind::Cargo,
        seq,
        created: CREATED.to_string(),
        upstream_point: "index".to_string(),
        parent,
        tree,
        files: u64::try_from(leaves.len()).unwrap(),
        bytes: 0,
        view: None,
    };
    (source.put(root.to_cjson().unwrap().as_bytes()), tree)
}

/// A payload file at the logical path its hash gives it.
fn payload_file(name: &str, hash: Hash, size: u64) -> File {
    File {
        kind: FileKind::Blob,
        path: naming::logical_path(Category::Payload, &hash, name, None, false),
        sha256: hash,
        size,
        repo: None,
        prerequisites: Vec::new(),
        tips: Vec::new(),
    }
}

/// A fresh temporary directory for one test.
fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agm-export-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// The entries of one archive, as logical path and bytes, sorted by path.
fn entries(path: &Path, max_entry_bytes: u64) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    reader::scan(path, Limits { max_entry_bytes }, |entry| {
        let entry_path = entry.path().to_string();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        out.push((entry_path, bytes));
        Ok(())
    })
    .unwrap();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[test]
fn writes_the_volume_layout_of_protocol_5_2() {
    let case = fixture(&[("serde-1.0.210.crate", b"crate bytes")]);
    let dir = temp_dir("layout");
    let built = write_volume(
        case.plan.clone(),
        &case.source,
        &dir,
        &WriteOptions::default(),
    )
    .unwrap();

    // The volume is one directory, `dir/agm-<bundle>-v<k>/`.
    assert_eq!(built.path, dir.join(format!("agm-{BUNDLE}-v1")));
    assert_eq!(
        built.path.file_name().unwrap(),
        "agm-20261208T1947Z-3f2a9c1e-v1"
    );
    assert!(built.path.is_dir());

    // `volume.json` parses strictly and says what was written.
    let text = std::fs::read_to_string(built.path.join("volume.json")).unwrap();
    let manifest = Volume::from_cjson(&text).unwrap();
    assert_eq!(manifest, built.manifest);
    assert_eq!(manifest.bundle, BUNDLE);
    assert_eq!((manifest.volume, manifest.volumes), (1, 1));
    assert_eq!(manifest.created, CREATED);
    assert_eq!(manifest.transitions, case.plan.transitions);
    assert!(manifest.trust.is_empty(), "trust is empty");
    assert_eq!(manifest.archives, vec!["payload/0001.zip".to_string()]);
    assert_eq!(manifest.totals.blobs, 1);
    assert_eq!(manifest.totals.bytes, 11);
    assert_eq!(manifest.meta.len(), 1);
    assert_eq!(manifest.meta[0].file, "meta/0001.zip");
    assert_eq!(manifest.meta[0].blobs, 3);

    // The archives are where the manifest says, under their final names.
    assert!(built.path.join("payload/0001.zip").is_file());
    assert!(built.path.join("meta/0001.zip").is_file());
    assert!(!built.path.join("payload/0001.zip.tmp").exists());
    assert!(!built.path.join(".tmp-volume.json").exists());

    // `README.txt` explains the directory and asks not to edit it.
    let readme = std::fs::read_to_string(built.path.join("README.txt")).unwrap();
    assert!(readme.contains("volume"), "{readme}");
    assert!(readme.contains("Do not edit"), "{readme}");

    // The payload archive holds the file at its logical path.
    let payload = entries(&built.path.join("payload/0001.zip"), 1 << 30);
    assert_eq!(payload.len(), 1);
    assert_eq!(payload[0].0, case.payload[0]);
    assert_eq!(payload[0].1, b"crate bytes");

    // The meta archive holds the root, the tree node and the index leaf,
    // and nothing that is payload.
    let meta = entries(&built.path.join("meta/0001.zip"), 1 << 30);
    assert_eq!(meta.len(), 3, "{meta:?}");
    assert!(meta.iter().all(|(path, _)| path.starts_with("meta/")));
    assert!(
        meta.iter()
            .any(|(path, _)| path.ends_with("-snapshot.json")),
        "{meta:?}"
    );
    assert!(
        meta.iter().any(|(path, _)| path.ends_with("-tree.bin")),
        "{meta:?}"
    );
    assert!(
        meta.iter()
            .any(|(path, _)| path.ends_with("-Packages.json")),
        "{meta:?}"
    );
    assert!(!meta.iter().any(|(path, _)| *path == case.payload[0]));

    // Reading back verifies the payload files.
    let read = read_back(&built).unwrap();
    assert_eq!(read.checked, 1);
    assert!(read.missing.is_empty(), "{:?}", read.missing);
    assert!(read.bad.is_empty(), "{:?}", read.bad);

    // The same plan and the same blobs give the same bytes: nothing here
    // reads a clock.
    let again = temp_dir("layout-again");
    let second = write_volume(
        case.plan.clone(),
        &case.source,
        &again,
        &WriteOptions::default(),
    )
    .unwrap();
    for file in ["volume.json", "payload/0001.zip", "meta/0001.zip"] {
        assert_eq!(
            std::fs::read(built.path.join(file)).unwrap(),
            std::fs::read(second.path.join(file)).unwrap(),
            "{file} is not deterministic"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&again);
}

#[test]
fn a_missing_payload_blob_is_an_error() {
    let mut case = fixture(&[("serde-1.0.210.crate", b"crate bytes")]);
    let hash = case.plan.transitions[0].files[0].sha256;
    case.source.remove(&hash);
    let dir = temp_dir("missing-payload");
    let err = write_volume(
        case.plan.clone(),
        &case.source,
        &dir,
        &WriteOptions::default(),
    )
    .unwrap_err();
    assert!(
        matches!(err, Error::MissingBlob(missing) if missing == hash),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_missing_structural_blob_is_an_error() {
    let mut case = fixture(&[("serde-1.0.210.crate", b"crate bytes")]);
    let root = case.plan.transitions[0].keep[0];
    case.source.remove(&root);
    let dir = temp_dir("missing-structural");
    let err = write_volume(
        case.plan.clone(),
        &case.source,
        &dir,
        &WriteOptions::default(),
    )
    .unwrap_err();
    assert!(
        matches!(err, Error::MissingBlob(missing) if missing == root),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn payload_archives_are_split_by_max_archive_bytes() {
    let case = fixture(&[
        ("a.crate", b"first payload"),
        ("b.crate", b"second payload!"),
    ]);
    let dir = temp_dir("split");
    let options = WriteOptions {
        archive: ArchiveFormat::Zip,
        max_archive_bytes: 13,
        ..WriteOptions::default()
    };
    let built = write_volume(case.plan.clone(), &case.source, &dir, &options).unwrap();
    assert_eq!(
        built.manifest.archives,
        vec![
            "payload/0001.zip".to_string(),
            "payload/0002.zip".to_string()
        ]
    );
    for archive in &built.manifest.archives {
        let path = built.path.join(archive);
        assert!(path.is_file(), "{archive}");
        assert_eq!(entries(&path, 1 << 30).len(), 1, "{archive}");
    }
    let read = read_back(&built).unwrap();
    assert_eq!(read.checked, 2);
    assert!(read.missing.is_empty() && read.bad.is_empty());

    // The default limit keeps a small volume in one archive.
    let one = temp_dir("split-one");
    let built = write_volume(
        case.plan.clone(),
        &case.source,
        &one,
        &WriteOptions::default(),
    )
    .unwrap();
    assert_eq!(built.manifest.archives.len(), 1);
    assert_eq!(
        entries(&built.path.join("payload/0001.zip"), 1 << 30).len(),
        2
    );

    // The format decides the archive names, and tar reads back the same.
    let tar = temp_dir("split-tar");
    let options = WriteOptions {
        archive: ArchiveFormat::Tar,
        ..WriteOptions::default()
    };
    let built = write_volume(case.plan.clone(), &case.source, &tar, &options).unwrap();
    assert_eq!(
        built.manifest.archives,
        vec!["payload/0001.tar".to_string()]
    );
    assert_eq!(built.manifest.meta[0].file, "meta/0001.tar");
    let read = read_back(&built).unwrap();
    assert_eq!(read.checked, 2);
    assert!(read.missing.is_empty() && read.bad.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&one);
    let _ = std::fs::remove_dir_all(&tar);
}

#[test]
fn read_back_reports_files_that_are_missing_or_altered() {
    let case = fixture(&[("serde-1.0.210.crate", b"crate bytes")]);
    let dir = temp_dir("read-back");
    let built = write_volume(
        case.plan.clone(),
        &case.source,
        &dir,
        &WriteOptions::default(),
    )
    .unwrap();
    let archive = built.path.join("payload/0001.zip");

    // An archive without the file: its logical path is missing.
    let mut writer = ArchiveWriter::create(&archive, ArchiveFormat::Zip).unwrap();
    writer
        .add("files/00/README.txt", b"nothing to see")
        .unwrap();
    writer.finish().unwrap();
    let read = read_back(&built).unwrap();
    assert_eq!(read.checked, 0);
    assert_eq!(read.missing, vec![case.payload[0].clone()]);
    assert_eq!(read.bad, Vec::<String>::new());

    // An entry at the right path with other bytes of the same length.
    let mut writer = ArchiveWriter::create(&archive, ArchiveFormat::Zip).unwrap();
    writer.add(&case.payload[0], b"crate bytez").unwrap();
    writer.finish().unwrap();
    let read = read_back(&built).unwrap();
    assert_eq!(read.checked, 0);
    assert_eq!(read.missing, Vec::<String>::new());
    assert_eq!(read.bad, vec![case.payload[0].clone()]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_payload_blob_a_base_supplies_is_not_structural() {
    let mut source = Memory::default();
    let shared = b"shared payload";
    let shared_hash = source.put(shared);
    let shared_size = u64::try_from(shared.len()).unwrap();
    let fresh = b"only in B";
    let fresh_hash = source.put(fresh);
    let fresh_size = u64::try_from(fresh.len()).unwrap();

    // A is a seed transition from nothing (`bases = [null]`) in an earlier
    // volume of the bundle, and it carries the shared payload.
    let (root_a, tree_a) = root_with(
        &mut source,
        1,
        None,
        &[("serde-1.0.210.crate", shared_hash, shared_size)],
    );
    let a = Transition {
        repository: REPOSITORY.to_string(),
        bases: vec![None],
        result: Base {
            seq: 1,
            root: root_a,
        },
        keep: vec![root_a],
        needs: Vec::new(),
        files: vec![payload_file(
            "serde-1.0.210.crate",
            shared_hash,
            shared_size,
        )],
    };
    let a_plan = VolumePlan {
        bundle: BUNDLE.to_string(),
        volume: 1,
        volumes: 2,
        created: CREATED.to_string(),
        transitions: vec![a],
        structural: BTreeSet::from([root_a, tree_a]),
        trust: Vec::new(),
    };
    let a_dir = temp_dir("shared-base-a");
    write_volume(a_plan.clone(), &source, &a_dir, &WriteOptions::default()).unwrap();

    // B starts from A and keeps A as its fallback. It reaches the shared
    // payload again, but every allowed base already has it, so this volume
    // does not carry it (protocol §5.1).
    let (root_b, tree_b) = root_with(
        &mut source,
        2,
        Some(root_a),
        &[
            ("fresh-1.0.0.crate", fresh_hash, fresh_size),
            ("serde-1.0.210.crate", shared_hash, shared_size),
        ],
    );
    let b = Transition {
        repository: REPOSITORY.to_string(),
        bases: vec![Some(Base {
            seq: 1,
            root: root_a,
        })],
        result: Base {
            seq: 2,
            root: root_b,
        },
        keep: vec![root_b, root_a],
        needs: Vec::new(),
        files: vec![payload_file("fresh-1.0.0.crate", fresh_hash, fresh_size)],
    };

    // B's structural set names only B's root and nodes: the shared payload
    // is no more structural for B than it was for A (protocol §5.3).
    let b_plan = VolumePlan {
        bundle: BUNDLE.to_string(),
        volume: 2,
        volumes: 2,
        created: CREATED.to_string(),
        transitions: vec![b],
        structural: BTreeSet::from([root_b, tree_b]),
        trust: Vec::new(),
    };
    let b_dir = temp_dir("shared-base-b");
    let built = write_volume(b_plan.clone(), &source, &b_dir, &WriteOptions::default()).unwrap();

    // Only B's new payload is carried, and the blob A supplies never lands
    // in meta.
    let payload = entries(&built.path.join("payload/0001.zip"), 1 << 30);
    assert_eq!(payload.len(), 1, "{payload:?}");
    let hex = shared_hash.to_hex();
    let shared_meta = format!("meta/{}/{}", &hex[..2], &hex[2..14]);
    let meta = entries(&built.path.join("meta/0001.zip"), 1 << 30);
    assert!(
        !meta.iter().any(|(path, _)| path.starts_with(&shared_meta)),
        "the shared payload blob is in meta: {meta:?}"
    );
    // B's own root and tree node only: A's root and tree are kept as the
    // fallback, but the only allowed base already reaches them, so they are
    // not carried again (protocol §5.1).
    assert_eq!(meta.len(), 2, "{meta:?}");
    assert_eq!(built.manifest.totals.blobs, 1);

    let read = read_back(&built).unwrap();
    assert_eq!(read.checked, 1);
    assert!(read.missing.is_empty() && read.bad.is_empty());

    let _ = std::fs::remove_dir_all(&a_dir);
    let _ = std::fs::remove_dir_all(&b_dir);
}

#[test]
fn a_second_run_resumes_and_skips_complete_archives() {
    let case = fixture(&[("serde-1.0.210.crate", b"crate bytes")]);
    let dir = temp_dir("resume");
    let built = write_volume(
        case.plan.clone(),
        &case.source,
        &dir,
        &WriteOptions::default(),
    )
    .unwrap();
    let archive = built.path.join("payload/0001.zip");

    // An archive that holds the entry it should plus an unlisted one still
    // passes the check, and a re-run leaves it untouched (protocol §5.5).
    let mut writer = ArchiveWriter::create(&archive, ArchiveFormat::Zip).unwrap();
    writer.add(&case.payload[0], b"crate bytes").unwrap();
    writer
        .add("files/00/0123456789ab-unlisted.bin", b"extra")
        .unwrap();
    writer.finish().unwrap();
    let marked = std::fs::read(&archive).unwrap();
    let second = write_volume(
        case.plan.clone(),
        &case.source,
        &dir,
        &WriteOptions::default(),
    )
    .unwrap();
    assert_eq!(second.manifest, built.manifest);
    assert_eq!(
        std::fs::read(&archive).unwrap(),
        marked,
        "a complete archive was rewritten"
    );

    // A missing archive is written again, and read back verified.
    std::fs::remove_file(&archive).unwrap();
    write_volume(
        case.plan.clone(),
        &case.source,
        &dir,
        &WriteOptions::default(),
    )
    .unwrap();
    let read = read_back(&second).unwrap();
    assert_eq!(read.checked, 1);
    assert!(read.missing.is_empty(), "{:?}", read.missing);
    assert!(read.bad.is_empty(), "{:?}", read.bad);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tree_layout_writes_plain_files_at_their_logical_paths() {
    let case = fixture(&[("serde-1.0.210.crate", b"crate bytes")]);
    let dir = temp_dir("tree-layout");
    let options = WriteOptions {
        layout: Layout::Tree,
        ..WriteOptions::default()
    };
    let built = write_volume(case.plan.clone(), &case.source, &dir, &options).unwrap();

    // No archives are written or listed; every entry is a plain file.
    assert!(
        built.manifest.archives.is_empty(),
        "{:?}",
        built.manifest.archives
    );
    // One `meta` entry names the directory, for the read limits.
    assert_eq!(built.manifest.meta.len(), 1, "{:?}", built.manifest.meta);
    assert_eq!(built.manifest.meta[0].file, "meta");
    assert_eq!(built.manifest.meta[0].blobs, 3);
    assert!(!built.path.join("payload").exists());
    assert_eq!(
        std::fs::read(built.path.join(&case.payload[0])).unwrap(),
        b"crate bytes"
    );
    let root = case.plan.transitions[0].keep[0];
    let root_path = naming::logical_path(Category::Structural, &root, "snapshot.json", None, false);
    assert!(built.path.join(root_path).is_file());

    // Reading back a plain tree verifies the payload files too.
    let read = read_back(&built).unwrap();
    assert_eq!(read.checked, 1);
    assert!(read.missing.is_empty(), "{:?}", read.missing);
    assert!(read.bad.is_empty(), "{:?}", read.bad);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn payload_paths_are_checked() {
    let case = fixture(&[("a.crate", b"payload")]);
    let dir = temp_dir("paths");
    let options = WriteOptions::default();

    // Two different blobs under one logical path: one would be lost.
    let mut plan = case.plan.clone();
    let mut other = plan.transitions[0].files[0].clone();
    other.sha256 = Hash::of(b"other bytes");
    plan.transitions[0].files.push(other);
    let err = write_volume(plan.clone(), &case.source, &dir, &options).unwrap_err();
    assert!(
        matches!(err, Error::DuplicatePath(ref path) if *path == case.payload[0]),
        "{err}"
    );

    // A path that does not carry the file's own hash.
    let mut plan = case.plan.clone();
    plan.transitions[0].files[0].path = "files/00/000000000000-a.crate".to_string();
    let err = write_volume(plan.clone(), &case.source, &dir, &options).unwrap_err();
    assert!(matches!(err, Error::PathMismatch { .. }), "{err}");
    assert!(!dir.exists(), "an invalid path reached the file system");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn invalid_plans_are_rejected() {
    let case = fixture(&[("a.crate", b"payload")]);
    let dir = temp_dir("plan");
    let options = WriteOptions::default();

    // The bundle id names the volume directory, so it is checked before
    // anything is created.
    let mut plan = case.plan.clone();
    plan.bundle = "../escape".to_string();
    let err = write_volume(plan.clone(), &case.source, &dir, &options).unwrap_err();
    assert!(matches!(err, Error::Volume(_)), "{err}");
    assert!(
        !dir.exists(),
        "the invalid bundle id reached the file system"
    );

    let mut plan = case.plan.clone();
    plan.volume = 0;
    let err = write_volume(plan.clone(), &case.source, &dir, &options).unwrap_err();
    assert!(matches!(err, Error::BadVolumeNumber { .. }), "{err}");

    let mut plan = case.plan.clone();
    plan.volume = 2;
    plan.volumes = 1;
    let err = write_volume(plan.clone(), &case.source, &dir, &options).unwrap_err();
    assert!(matches!(err, Error::BadVolumeNumber { .. }), "{err}");

    let mut plan = case.plan.clone();
    plan.created = "08.12.2026".to_string();
    let err = write_volume(plan.clone(), &case.source, &dir, &options).unwrap_err();
    assert!(matches!(err, Error::Volume(_)), "{err}");

    let mut plan = case.plan.clone();
    let hash = plan.transitions[0].files[0].sha256;
    plan.transitions[0].files[0].path = String::new();
    let err = write_volume(plan.clone(), &case.source, &dir, &options).unwrap_err();
    assert!(
        matches!(err, Error::UnnamedFile(unnamed) if unnamed == hash),
        "{err}"
    );

    // A structural blob that no kept root reaches would be carried
    // without anything authenticating it.
    let mut plan = case.plan.clone();
    plan.structural.insert(Hash::of(b"orphan"));
    let err = write_volume(plan.clone(), &case.source, &dir, &options).unwrap_err();
    assert!(matches!(err, Error::ExtraBlob(_)), "{err}");
    assert!(!dir.exists(), "the extra blob reached the file system");

    // A manifest that does not validate is refused before the volume
    // directory exists (protocol §5.3).
    let mut plan = case.plan.clone();
    plan.transitions[0].result.root = Hash::of(b"another root");
    let err = write_volume(plan.clone(), &case.source, &dir, &options).unwrap_err();
    assert!(matches!(err, Error::Volume(_)), "{err}");
    assert!(
        !dir.exists(),
        "the invalid manifest reached the file system"
    );

    // A volume over the limit is not split here: the plan decides what one
    // volume carries.
    let options = WriteOptions {
        max_volume_bytes: 4,
        ..WriteOptions::default()
    };
    let err = write_volume(case.plan.clone(), &case.source, &dir, &options).unwrap_err();
    assert!(matches!(err, Error::VolumeTooBig { .. }), "{err}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_store_is_a_blob_source() {
    let dir = temp_dir("store");
    let store = Store::open(&dir).unwrap();
    let hash = store.insert(&Hash::of(b"blob"), b"blob").unwrap();
    assert_eq!(store.blob(&hash).unwrap(), Some(b"blob".to_vec()));
    assert!(store.blob(&Hash::of(b"other")).unwrap().is_none());
    assert_eq!(store.blobs().unwrap(), vec![hash]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A directory node over `entries`, stored in `source`.
fn dir(source: &mut Memory, entries: Vec<Entry>) -> Hash {
    source.put(&Node::Directory(entries).encode().unwrap())
}

/// A snapshot root over `tree`, stored in `source`.
fn root_over(source: &mut Memory, seq: u64, tree: Hash) -> Hash {
    let root = Root {
        repository: REPOSITORY.to_string(),
        kind: Kind::Cargo,
        seq,
        created: CREATED.to_string(),
        upstream_point: "index".to_string(),
        // Only `#1` has no parent (protocol §3.1); the tests here never
        // follow it.
        parent: (seq > 1).then(|| Hash::of(b"parent")),
        tree,
        files: 0,
        bytes: 0,
        view: None,
    };
    source.put(root.to_cjson().unwrap().as_bytes())
}

/// The size of a blob `source` holds.
fn size_of(source: &Memory, hash: &Hash) -> u64 {
    source.blobs[hash].len() as u64
}

/// A snapshot whose host directory holds `leaves` and, when given, the
/// subdirectory `stable`.
fn snapshot(source: &mut Memory, seq: u64, stable: Option<Hash>, leaves: &[(&str, Hash)]) -> Hash {
    let mut entries: Vec<Entry> = leaves
        .iter()
        .map(|(name, hash)| Entry::file(*name, *hash, size_of(source, hash)))
        .collect();
    if let Some(stable) = stable {
        entries.push(Entry::tree("stable", stable, 1));
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let host = dir(source, entries);
    let top = dir(source, vec![Entry::tree("static.crates.io", host, 1)]);
    root_over(source, seq, top)
}

#[test]
fn an_unchanged_subtree_is_not_carried() {
    let mut source = Memory::default();
    let old = source.put(b"old crate");
    let new = source.put(b"new crate");
    let kept = source.put(b"stable crate");
    let stable = dir(
        &mut source,
        vec![Entry::file(
            "kept-1.0.0.crate",
            kept,
            b"stable crate".len() as u64,
        )],
    );
    let base = snapshot(&mut source, 1, Some(stable), &[("old-1.0.0.crate", old)]);
    let result = snapshot(&mut source, 2, Some(stable), &[("new-1.0.0.crate", new)]);
    let bases = [Some(Base { seq: 1, root: base })];

    let present = present_in_bases(&source, &bases).unwrap();
    assert!(present.contains(&stable) && present.contains(&kept));

    let files = carried_files(&source, &[result], &bases, &BTreeSet::new()).unwrap();
    let hashes: Vec<Hash> = files.iter().map(|file| file.sha256).collect();
    assert_eq!(hashes, vec![new], "only the new crate travels: {files:?}");
    assert!(
        files[0].path.ends_with("-new-1.0.0.crate"),
        "{}",
        files[0].path
    );

    // The structural walk stops at the shared subtree too: the new root,
    // its top node and its host node travel, the `stable` node does not.
    let plan = VolumePlan {
        bundle: BUNDLE.to_string(),
        volume: 1,
        volumes: 1,
        created: CREATED.to_string(),
        transitions: vec![Transition {
            repository: REPOSITORY.to_string(),
            bases: bases.to_vec(),
            result: Base {
                seq: 2,
                root: result,
            },
            // The fallback root (protocol §5.3): kept, but the base reaches
            // it, so it does not travel.
            keep: vec![result, base],
            needs: Vec::new(),
            files,
        }],
        structural: BTreeSet::new(),
        trust: Vec::new(),
    };
    let out = temp_dir("unchanged-subtree");
    let built = write_volume(plan.clone(), &source, &out, &WriteOptions::default()).unwrap();
    let meta = entries(&built.path.join("meta/0001.zip"), 1 << 30);
    assert_eq!(meta.len(), 3, "{meta:?}");
    let stable_hex = stable.to_hex();
    assert!(
        !meta
            .iter()
            .any(|(path, _)| path.contains(&stable_hex[2..14])),
        "{meta:?}"
    );
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn a_site_that_joined_by_a_seed_gets_a_blob_dropped_and_added_back() {
    // `#40` has the blob, `#41` dropped it, `#43` adds it back. A site that
    // joined at `#41` by a seed never had it. Only what the base root
    // reaches counts as present, so the blob travels (protocol §5.1).
    let mut source = Memory::default();
    let back = source.put(b"dropped then re-added");
    let other = source.put(b"always there");
    let _r40 = snapshot(
        &mut source,
        40,
        None,
        &[("back-1.0.0.crate", back), ("other-1.0.0.crate", other)],
    );
    let r41 = snapshot(&mut source, 41, None, &[("other-1.0.0.crate", other)]);
    let r42 = snapshot(
        &mut source,
        42,
        None,
        &[("back-1.0.0.crate", back), ("other-1.0.0.crate", other)],
    );
    let r43 = snapshot(
        &mut source,
        43,
        None,
        &[("back-1.0.0.crate", back), ("other-1.0.0.crate", other)],
    );
    let bases = [
        Some(Base { seq: 41, root: r41 }),
        Some(Base { seq: 42, root: r42 }),
    ];
    let files = carried_files(&source, &[r43, r42], &bases, &BTreeSet::new()).unwrap();
    let hashes: Vec<Hash> = files.iter().map(|file| file.sha256).collect();
    assert_eq!(hashes, vec![back], "{files:?}");
}

#[test]
fn a_null_base_carries_everything() {
    let mut source = Memory::default();
    let one = source.put(b"one");
    let two = source.put(b"two");
    let root = snapshot(&mut source, 1, None, &[("a.crate", one), ("b.crate", two)]);
    assert!(present_in_bases(&source, &[None]).unwrap().is_empty());
    let files = carried_files(&source, &[root], &[None], &BTreeSet::new()).unwrap();
    let mut hashes: Vec<Hash> = files.iter().map(|file| file.sha256).collect();
    hashes.sort_unstable();
    let mut expected = vec![one, two];
    expected.sort_unstable();
    assert_eq!(hashes, expected);
}

#[test]
fn declared_structural_leaves_are_not_payload() {
    let mut source = Memory::default();
    let index = source.put(b"{\"name\":\"serde\"}");
    let krate = source.put(b"crate");
    let root = snapshot(
        &mut source,
        1,
        None,
        &[("serde", index), ("serde-1.0.0.crate", krate)],
    );
    let files = carried_files(&source, &[root], &[None], &BTreeSet::from([index])).unwrap();
    let hashes: Vec<Hash> = files.iter().map(|file| file.sha256).collect();
    assert_eq!(hashes, vec![krate]);
}

/// How long the exact base subtraction takes on a crates.io-sized index:
/// 150,000 files in the sparse index layout, one changed file between
/// base and result. Run with
/// `cargo test --release -p agm-export -- --ignored --nocapture scale`.
#[test]
#[ignore = "a timing, not a check"]
fn scale_of_the_base_subtraction() {
    use agm_core::build::{SnapshotFile, SnapshotSpec, build_snapshot};
    use agm_core::root::Kind;
    let dir = std::env::temp_dir().join(format!("agm-export-scale-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Store::open(&dir).unwrap();
    let files = |change: u32| -> Vec<SnapshotFile> {
        (0..150_000_u32)
            .map(|index| {
                let name = format!("crate{index:06}");
                let body = format!("{name} v{}", u32::from(index == 7) * change);
                let hash = store
                    .insert(&Hash::of(body.as_bytes()), body.as_bytes())
                    .unwrap();
                SnapshotFile {
                    path: format!("index.crates.io/{}/{}/{name}", &name[5..7], &name[7..9]),
                    hash,
                    size: body.len() as u64,
                }
            })
            .collect()
    };
    let spec = |seq: u64, files: Vec<SnapshotFile>| SnapshotSpec {
        repository: "crates".to_string(),
        kind: Kind::Cargo,
        seq,
        created: "2026-12-08T19:47:50Z".to_string(),
        upstream_point: "index".to_string(),
        parent: (seq > 1).then(|| Hash::of(b"parent")),
        files,
        view: None,
    };
    let base = build_snapshot(&store, &spec(1, files(0))).unwrap();
    let result = build_snapshot(&store, &spec(2, files(1))).unwrap();
    let base_point = Some(Base { seq: 1, root: base });
    let started = std::time::Instant::now();
    let present = present_in_bases(&store, &[base_point]).unwrap();
    let walked = started.elapsed();
    let carried = carried_files(&store, &[result], &[base_point], &BTreeSet::new()).unwrap();
    let total = started.elapsed();
    eprintln!(
        "base reaches {} blobs; walk {walked:?}; walk + carried {total:?}; carried {} files",
        present.len(),
        carried.len()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A source that serves payload files only through
/// [`BlobSource::open`], and can serve other bytes than it claims.
struct Streamed {
    inner: Memory,
    /// The payload hashes `blob` refuses.
    payload: BTreeSet<Hash>,
    /// Replacement bytes `open` serves for a hash.
    altered: BTreeMap<Hash, Vec<u8>>,
}

impl BlobSource for Streamed {
    fn blob(&self, hash: &Hash) -> Result<Option<Vec<u8>>, Error> {
        assert!(!self.payload.contains(hash), "payload {hash} read whole");
        self.inner.blob(hash)
    }

    fn open(&self, hash: &Hash) -> Result<Option<crate::Opened<'_>>, Error> {
        let bytes = self
            .altered
            .get(hash)
            .or_else(|| self.inner.blobs.get(hash));
        Ok(bytes.map(|bytes| {
            let reader: Box<dyn crate::BlobRead> = Box::new(std::io::Cursor::new(bytes.as_slice()));
            (reader, u64::try_from(bytes.len()).unwrap())
        }))
    }

    fn blobs(&self) -> Result<Vec<Hash>, Error> {
        self.inner.blobs()
    }
}

/// A fixture whose payload files are served only as readers: one
/// compressible file larger than the compression sample, one that is not.
fn streamed_fixture() -> (Streamed, VolumePlan, Vec<String>) {
    let text = "Package: serde\nVersion: 1.0.210\n".repeat(8_000);
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let noise: Vec<u8> = (0..200_000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .collect();
    let case = fixture(&[("big.txt", text.as_bytes()), ("noise.bin", &noise)]);
    let payload = case.plan.transitions[0]
        .files
        .iter()
        .map(|file| file.sha256)
        .collect();
    let source = Streamed {
        inner: case.source,
        payload,
        altered: BTreeMap::new(),
    };
    (source, case.plan, case.payload)
}

#[test]
fn payload_files_stream_from_the_source() {
    for layout in [Layout::Archives, Layout::Tree] {
        let (source, plan, payload) = streamed_fixture();
        let dir = temp_dir(&format!("streamed-{layout:?}"));
        let options = WriteOptions {
            layout,
            ..WriteOptions::default()
        };
        let built = write_volume(plan.clone(), &source, &dir, &options).unwrap();
        let read = read_back(&built).unwrap();
        assert_eq!(read.checked, payload.len(), "{layout:?}");
        assert!(read.missing.is_empty() && read.bad.is_empty(), "{read:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_source_serving_other_bytes_fails_the_export() {
    for layout in [Layout::Archives, Layout::Tree] {
        let (mut source, plan, _) = streamed_fixture();
        let file = &plan.transitions[0].files[0];
        let mut other = source.inner.blobs[&file.sha256].clone();
        other[100] ^= 1;
        source.altered.insert(file.sha256, other.clone());
        let dir = temp_dir(&format!("altered-{layout:?}"));
        let options = WriteOptions {
            layout,
            ..WriteOptions::default()
        };
        let error = write_volume(plan.clone(), &source, &dir, &options).unwrap_err();
        assert!(
            matches!(error, Error::HashMismatch { expected, actual }
                if expected == file.sha256 && actual == Hash::of(&other)),
            "{layout:?}: {error}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_source_holding_another_size_fails_the_export() {
    let (mut source, plan, _) = streamed_fixture();
    let file = &plan.transitions[0].files[0];
    let short = source.inner.blobs[&file.sha256][..1000].to_vec();
    source.altered.insert(file.sha256, short);
    let dir = temp_dir("short-source");
    let error = write_volume(plan.clone(), &source, &dir, &WriteOptions::default()).unwrap_err();
    assert!(
        matches!(error, Error::SizeMismatch { hash, listed, actual: 1000 }
            if hash == file.sha256 && listed == file.size),
        "{error}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_export_that_fits_is_one_volume() {
    let case = fixture(&[("a.crate", &[1u8; 300]), ("b.crate", &[2u8; 300])]);
    for capacity in [0, 1 << 30] {
        let plans = crate::plan_volumes(
            &case.source,
            BUNDLE,
            CREATED,
            case.plan.transitions.clone(),
            &case.plan.structural,
            capacity,
        )
        .unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!((plans[0].volume, plans[0].volumes), (1, 1));
        assert_eq!(plans[0].transitions, case.plan.transitions);
        assert_eq!(plans[0].structural, case.plan.structural);
    }
}

#[test]
fn a_transition_bigger_than_a_volume_becomes_carries() {
    let case = fixture(&[
        ("a.crate", &[1u8; 3000]),
        ("b.crate", &[2u8; 3000]),
        ("c.crate", &[3u8; 3000]),
    ]);
    let transition = &case.plan.transitions[0];
    let meta =
        crate::write::structural_bytes(&case.source, transition, &case.plan.structural).unwrap();
    // Room for one file at a time, with the structural blobs.
    assert!(meta < 2500, "{meta}");
    let capacity = meta + 3500;
    let plans = crate::plan_volumes(
        &case.source,
        BUNDLE,
        CREATED,
        case.plan.transitions.clone(),
        &case.plan.structural,
        capacity,
    )
    .unwrap();
    // One carry per file, and the transition with the last one.
    assert_eq!(plans.len(), 3);
    for (index, plan) in plans.iter().enumerate() {
        assert_eq!(plan.volume as usize, index + 1);
        assert_eq!(plan.volumes, 3);
        assert!(plan.transitions[0].is_carry(), "volume {}", plan.volume);
        assert_eq!(plan.transitions[0].files, [transition.files[index].clone()]);
    }
    let main = &plans[2].transitions[1];
    assert_eq!(main.files, Vec::<File>::new());
    assert_eq!(
        (main.bases.clone(), main.result),
        (transition.bases.clone(), transition.result)
    );
    let needed: Vec<u32> = main.needs.iter().map(|need| need.volume).collect();
    assert_eq!(needed, [1, 2, 3]);
    assert!(main.needs.iter().all(|need| need.bundle == BUNDLE));
    // Each volume is written within the limit, and reads back.
    let dir = temp_dir("carries");
    let options = WriteOptions {
        max_volume_bytes: capacity,
        ..WriteOptions::default()
    };
    for plan in &plans {
        let built = write_volume(plan.clone(), &case.source, &dir, &options).unwrap();
        let read = read_back(&built).unwrap();
        assert!(read.missing.is_empty() && read.bad.is_empty(), "{read:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_file_bigger_than_a_volume_cannot_be_split() {
    let case = fixture(&[("huge.crate", &[7u8; 1000])]);
    let error = crate::plan_volumes(
        &case.source,
        BUNDLE,
        CREATED,
        case.plan.transitions.clone(),
        &case.plan.structural,
        900,
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            Error::Carry(agm_core::carry::Error::FileTooLarge { size: 1000, .. })
        ),
        "{error}"
    );
    let error = crate::plan_volumes(
        &case.source,
        BUNDLE,
        CREATED,
        case.plan.transitions.clone(),
        &case.plan.structural,
        10,
    )
    .unwrap_err();
    assert!(
        matches!(error, Error::StructuralTooBig { limit: 10, .. }),
        "{error}"
    );
}

#[test]
fn large_payload_files_travel_beside_the_archives() {
    let case = fixture(&[("small.crate", &[1u8; 100]), ("big.crate", &[2u8; 5000])]);
    let (small, big) = (&case.payload[0], &case.payload[1]);
    let dir = temp_dir("loose");
    let options = WriteOptions {
        loose_above: 1000,
        ..WriteOptions::default()
    };
    let built = write_volume(case.plan.clone(), &case.source, &dir, &options).unwrap();
    // The big file is a plain file at its logical path, and no archive
    // holds it; the small one stays in the payload archive.
    assert_eq!(std::fs::read(built.path.join(big)).unwrap(), [2u8; 5000]);
    assert_eq!(built.manifest.archives.len(), 1);
    let archived = entries(&built.path.join(&built.manifest.archives[0]), 1 << 20);
    let paths: Vec<&str> = archived.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(paths, [small.as_str()]);
    assert!(!built.path.join(format!("{big}.tmp")).exists());
    let read = read_back(&built).unwrap();
    assert_eq!(read.checked, 2, "{read:?}");

    // An altered copy is found by the read-back, and a second run
    // rewrites it.
    std::fs::write(built.path.join(big), [9u8; 5000]).unwrap();
    assert_eq!(read_back(&built).unwrap().bad, std::slice::from_ref(big));
    write_volume(case.plan.clone(), &case.source, &dir, &options).unwrap();
    assert_eq!(std::fs::read(built.path.join(big)).unwrap(), [2u8; 5000]);
    assert_eq!(read_back(&built).unwrap().checked, 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn on_iso_a_large_file_is_cut_into_parts_and_read_back_whole() {
    use crate::media::Media;
    use crate::parts::part_path;

    let big_bytes: Vec<u8> = (0..5000u32).map(|n| (n % 253) as u8).collect();
    let case = fixture(&[("small.crate", &[1u8; 100]), ("big.iso", &big_bytes)]);
    let big = &case.payload[1];
    let dir = temp_dir("parts");
    let mut options = WriteOptions {
        loose_above: 1000,
        max_archive_bytes: 1000,
        ..WriteOptions::default()
    };
    Media::Iso { capacity: 1 << 30 }.apply(&mut options);
    // Small, so the test cuts: parts of 2048 bytes from 4096 bytes on.
    options.part_from = 4096;
    options.part_size = 2048;
    let built = write_volume(case.plan.clone(), &case.source, &dir, &options).unwrap();
    assert!(!built.path.join(big).exists(), "no whole copy on ISO");
    let part = |index| built.path.join(part_path(big, index));
    let sizes: Vec<u64> = (1..=3)
        .map(|index| std::fs::metadata(part(index)).unwrap().len())
        .collect();
    assert_eq!(sizes, [2048, 2048, 904]);
    assert!(!part(4).exists());
    assert_eq!(read_back(&built).unwrap().checked, 2);

    // A damaged part is found; a second run rewrites the parts.
    std::fs::write(part(2), [0u8; 2048]).unwrap();
    assert_eq!(read_back(&built).unwrap().bad, std::slice::from_ref(big));
    write_volume(case.plan.clone(), &case.source, &dir, &options).unwrap();
    assert_eq!(read_back(&built).unwrap().checked, 2);
    // A missing last part makes it bad too: the joined file is short.
    std::fs::remove_file(part(3)).unwrap();
    assert_eq!(read_back(&built).unwrap().bad, std::slice::from_ref(big));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_iso_volume_whose_archives_could_reach_4_gib_is_refused() {
    use crate::media::Media;

    let case = fixture(&[("small.crate", &[1u8; 100])]);
    let dir = temp_dir("iso-refused");
    let mut options = WriteOptions {
        loose_above: 0,
        ..WriteOptions::default()
    };
    Media::Iso { capacity: 1 << 30 }.apply(&mut options);
    let error = write_volume(case.plan.clone(), &case.source, &dir, &options).unwrap_err();
    assert!(matches!(error, Error::Media { .. }), "{error}");
    assert!(error.to_string().contains("4 GiB"), "{error}");
    assert!(
        !dir.exists() || std::fs::read_dir(&dir).unwrap().next().is_none(),
        "nothing written"
    );
    // exFAT has no such limit.
    let mut options = WriteOptions {
        loose_above: 0,
        ..WriteOptions::default()
    };
    Media::Exfat.apply(&mut options);
    write_volume(case.plan.clone(), &case.source, &dir, &options).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
