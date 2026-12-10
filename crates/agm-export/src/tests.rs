//! Tests of the volume writer against protocol §5.2, §5.3 and §5.5.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use agm_archive::options::ArchiveFormat;
use agm_archive::reader::{self, Limits};
use agm_archive::writer::ArchiveWriter;
use agm_core::naming::{self, Category};
use agm_core::root::{Kind, Root};
use agm_core::store::{Hash, Store};
use agm_core::tree::{Entry, Node};
use agm_core::volume::{Base, File, FileKind, Transition, Volume};

use crate::{BlobSource, Error, VolumePlan, WriteOptions, read_back, write_volume};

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
    Fixture {
        source,
        plan: VolumePlan {
            bundle: BUNDLE.to_string(),
            volume: 1,
            volumes: 1,
            created: CREATED.to_string(),
            transitions: vec![transition],
        },
        payload: payload_paths,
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
    let built = write_volume(&case.plan, &case.source, &dir, &WriteOptions::default()).unwrap();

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
        meta.iter().any(|(path, _)| path.ends_with("-Packages.txt")),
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
    let second = write_volume(&case.plan, &case.source, &again, &WriteOptions::default()).unwrap();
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
    let err = write_volume(&case.plan, &case.source, &dir, &WriteOptions::default()).unwrap_err();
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
    let err = write_volume(&case.plan, &case.source, &dir, &WriteOptions::default()).unwrap_err();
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
        max_volume_bytes: 0,
    };
    let built = write_volume(&case.plan, &case.source, &dir, &options).unwrap();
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
    let built = write_volume(&case.plan, &case.source, &one, &WriteOptions::default()).unwrap();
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
    let built = write_volume(&case.plan, &case.source, &tar, &options).unwrap();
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
    let built = write_volume(&case.plan, &case.source, &dir, &WriteOptions::default()).unwrap();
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
fn invalid_plans_are_rejected() {
    let case = fixture(&[("a.crate", b"payload")]);
    let dir = temp_dir("plan");
    let options = WriteOptions::default();

    // The bundle id names the volume directory, so it is checked before
    // anything is created.
    let mut plan = case.plan.clone();
    plan.bundle = "../escape".to_string();
    let err = write_volume(&plan, &case.source, &dir, &options).unwrap_err();
    assert!(matches!(err, Error::Volume(_)), "{err}");
    assert!(
        !dir.exists(),
        "the invalid bundle id reached the file system"
    );

    let mut plan = case.plan.clone();
    plan.volume = 0;
    let err = write_volume(&plan, &case.source, &dir, &options).unwrap_err();
    assert!(matches!(err, Error::BadVolumeNumber { .. }), "{err}");

    let mut plan = case.plan.clone();
    plan.volume = 2;
    plan.volumes = 1;
    let err = write_volume(&plan, &case.source, &dir, &options).unwrap_err();
    assert!(matches!(err, Error::BadVolumeNumber { .. }), "{err}");

    let mut plan = case.plan.clone();
    plan.created = "08.12.2026".to_string();
    let err = write_volume(&plan, &case.source, &dir, &options).unwrap_err();
    assert!(matches!(err, Error::Volume(_)), "{err}");

    let mut plan = case.plan.clone();
    let hash = plan.transitions[0].files[0].sha256;
    plan.transitions[0].files[0].path = String::new();
    let err = write_volume(&plan, &case.source, &dir, &options).unwrap_err();
    assert!(
        matches!(err, Error::UnnamedFile(unnamed) if unnamed == hash),
        "{err}"
    );

    // A volume over the limit is not split here: the plan decides what one
    // volume carries.
    let options = WriteOptions {
        max_volume_bytes: 4,
        ..WriteOptions::default()
    };
    let err = write_volume(&case.plan, &case.source, &dir, &options).unwrap_err();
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
