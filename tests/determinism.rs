//! Determinism tests (AGENTS.md "Determinism"; DESIGN §11.3 phase 1a:
//! "with a fixed reference time, the same inputs give byte-identical roots,
//! bundle ids and `volume.json`"; protocol §1).
//!
//! Every online output is a pure function of the inputs, the configuration,
//! the histories and the declared reference time. These tests run each
//! producer twice over the same inputs and compare bytes; the only time
//! value in them is [`REFERENCE_TIME`], which is passed in, never read.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use agm_archive::reader::{self, Limits};
use agm_core::build::{SnapshotFile, SnapshotSpec, build_snapshot};
use agm_core::naming::{self, Category};
use agm_core::root::{Kind, Root};
use agm_core::store::{Hash, Store};
use agm_core::tree::{EntryKind, Node};
use agm_core::volume::{self, Base, File, FileKind, Transition};
use agm_export::{VolumePlan, WriteOptions, write_volume};
use agm_plan::{
    Dep, PkgVer, PkgVersionInfo, PlanConfig, PlanInput, PrevVer, Registry, Root as PlanRoot,
    VersionPolicy, plan,
};

/// The reference time of every run here (protocol §1).
const REFERENCE_TIME: &str = "2026-12-08T19:47:50Z";

const REPOSITORY: &str = "crates-top5000";

/// A fresh, empty directory for one test.
fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agm-it-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir
}

/// The fixed input set of the snapshot tests: three served files under
/// three hosts, one of them a directory URL (`pypi.org/simple/x/`, the `.`
/// entry of protocol §3.2).
const FILES: [(&str, &[u8]); 3] = [
    (
        "index.crates.io/config.json",
        b"{\"dl\":\"https://static.crates.io/crates\"}\n",
    ),
    ("index.crates.io/.agm-names", b"serde\n"),
    ("pypi.org/simple/x/", b"<html><body>serde</body></html>\n"),
];

/// Insert `files` into `store`, build the snapshot for them and return its
/// root id.
fn build(
    store: &Store,
    repository: &str,
    kind: Kind,
    seq: u64,
    parent: Option<Hash>,
    files: &[(&str, &[u8])],
) -> Hash {
    let mut spec_files = Vec::with_capacity(files.len());
    for (path, bytes) in files {
        let hash = Hash::of(bytes);
        store.insert(&hash, bytes).expect("insert the served file");
        spec_files.push(SnapshotFile {
            path: (*path).to_string(),
            hash,
            size: u64::try_from(bytes.len()).expect("the size fits in a u64"),
        });
    }
    let spec = SnapshotSpec {
        repository: repository.to_string(),
        kind,
        seq,
        created: REFERENCE_TIME.to_string(),
        upstream_point: "db-dump 2026-12-08".to_string(),
        parent,
        files: spec_files,
        view: None,
    };
    build_snapshot(store, &spec).expect("build the snapshot")
}

/// The served files of the snapshot `root`, as `(path, hash, size)` sorted
/// by path, and the structural blobs reachable from it (protocol §2,
/// §5.2).
fn snapshot_contents(store: &Store, root: &Hash) -> (Vec<(String, Hash, u64)>, BTreeSet<Hash>) {
    let bytes = store
        .get(root)
        .expect("read the root")
        .expect("a root blob");
    let text = std::str::from_utf8(&bytes).expect("a root is CJSON text");
    let document = Root::from_cjson(text).expect("the root parses");
    let mut files = Vec::new();
    let mut structural = BTreeSet::from([*root, document.tree]);
    walk(
        store,
        &document.tree,
        &mut String::new(),
        &mut files,
        &mut structural,
    );
    files.sort_by(|left, right| left.0.cmp(&right.0));
    (files, structural)
}

/// Add the leaves below `node` to `files` and its nodes to `structural`.
fn walk(
    store: &Store,
    node: &Hash,
    prefix: &mut String,
    files: &mut Vec<(String, Hash, u64)>,
    structural: &mut BTreeSet<Hash>,
) {
    let bytes = store.get(node).expect("read a node").expect("a node blob");
    match Node::decode(&bytes).expect("a node decodes") {
        Node::Directory(entries) => {
            for entry in entries {
                let length = prefix.len();
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(&entry.name);
                match entry.kind {
                    EntryKind::File => files.push((prefix.clone(), entry.hash, entry.size)),
                    EntryKind::Tree => {
                        structural.insert(entry.hash);
                        walk(store, &entry.hash, prefix, files, structural);
                    }
                }
                prefix.truncate(length);
            }
        }
        Node::Bucket { children, .. } => {
            for child in children {
                structural.insert(child.hash);
                walk(store, &child.hash, prefix, files, structural);
            }
        }
    }
}

/// The payload `File` of a served file, at its logical path (protocol §5.2).
fn payload_file(path: &str, hash: Hash, size: u64) -> File {
    File {
        kind: FileKind::Blob,
        path: naming::logical_path(Category::Payload, &hash, path, None, false),
        sha256: hash,
        size,
        repo: None,
        prerequisites: Vec::new(),
        tips: Vec::new(),
    }
}

/// A seed transition to `root` that carries every payload file of the
/// snapshot (protocol §5.1: `bases = [null]`).
fn seed_transition(repository: &str, root: Hash, store: &Store) -> Transition {
    let (files, _) = snapshot_contents(store, &root);
    Transition {
        repository: repository.to_string(),
        bases: vec![None],
        result: Base { seq: 1, root },
        keep: vec![root],
        needs: Vec::new(),
        files: files
            .iter()
            .map(|(path, hash, size)| payload_file(path, *hash, *size))
            .collect(),
    }
}

/// A one-volume plan of `transitions` (protocol §5.1, §5.3).
fn volume_plan(bundle: String, transitions: Vec<Transition>) -> VolumePlan {
    VolumePlan {
        bundle,
        volume: 1,
        volumes: 1,
        created: REFERENCE_TIME.to_string(),
        transitions,
        structural: BTreeSet::new(),
        trust: Vec::new(),
    }
}

/// Every file below `dir`, as a path relative to `dir` with `/`
/// separators, sorted.
fn relative_files(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current).expect("read a volume directory") {
            let entry = entry.expect("a directory entry");
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let relative = path
                    .strip_prefix(dir)
                    .expect("the path is below the volume directory");
                out.push(
                    relative
                        .components()
                        .map(|part| part.as_os_str().to_string_lossy().into_owned())
                        .collect::<Vec<String>>()
                        .join("/"),
                );
            }
        }
    }
    out.sort();
    out
}

/// One archive's entries as `(logical path, bytes)`, sorted by path.
fn archive_entries(path: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    reader::scan(
        path,
        Limits {
            max_entry_bytes: 1 << 30,
        },
        |entry| {
            let name = entry.path().to_string();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            out.push((name, bytes));
            Ok(())
        },
    )
    .expect("scan the archive");
    out.sort_by(|left, right| left.0.cmp(&right.0));
    out
}

#[test]
fn snapshot_root_is_byte_identical_across_runs() {
    let (first_dir, second_dir) = (temp_dir("det-root-a"), temp_dir("det-root-b"));
    let first_store = Store::open(&first_dir).expect("open the first store");
    let second_store = Store::open(&second_dir).expect("open the second store");

    let first_root = build(&first_store, REPOSITORY, Kind::Cargo, 1, None, &FILES);
    // The same input set, handed over in the other order: protocol §1 and
    // §3.2 fix the tree, so the order cannot matter.
    let mut reversed = FILES.to_vec();
    reversed.reverse();
    let second_root = build(&second_store, REPOSITORY, Kind::Cargo, 1, None, &reversed);

    assert_eq!(
        first_root, second_root,
        "the same served files must give the same snapshot id"
    );
    let first_blobs = first_store.list().expect("list the first store");
    let second_blobs = second_store.list().expect("list the second store");
    assert_eq!(
        first_blobs, second_blobs,
        "both runs must hold the same blobs, the same root and every node"
    );
    for hash in &first_blobs {
        let first = first_store.get(hash).expect("read the first blob");
        let second = second_store.get(hash).expect("read the second blob");
        assert_eq!(
            first, second,
            "blob {hash} differs between two runs of the same input"
        );
    }
    assert!(
        first_blobs.contains(&first_root),
        "the snapshot root is a blob of the store"
    );
    // The root carries the declared reference time, not a clock read
    // (protocol §1, §3.1: `created` is informative but still fixed).
    let root_bytes = first_store
        .get(&first_root)
        .expect("read the root")
        .expect("the root blob");
    let root_text = std::str::from_utf8(&root_bytes).expect("a root is CJSON text");
    let document = Root::from_cjson(root_text).expect("the root parses");
    assert_eq!(
        document.created, REFERENCE_TIME,
        "the root must record the reference time of the run"
    );
    assert_eq!(
        document.parent, None,
        "the first snapshot has no parent (protocol §3.1)"
    );

    let _ = fs::remove_dir_all(&first_dir);
    let _ = fs::remove_dir_all(&second_dir);
}

#[test]
fn volume_is_byte_identical_across_runs() {
    let (store_dir, first_dir, second_dir) = (
        temp_dir("det-volume-store"),
        temp_dir("det-volume-a"),
        temp_dir("det-volume-b"),
    );
    let store = Store::open(&store_dir).expect("open the store");
    let root = build(&store, REPOSITORY, Kind::Cargo, 1, None, &FILES);
    let transition = seed_transition(REPOSITORY, root, &store);
    let plan = volume_plan(
        volume::bundle_id(REFERENCE_TIME, std::slice::from_ref(&transition))
            .expect("the bundle id"),
        vec![transition],
    );

    let first = write_volume(plan.clone(), &store, &first_dir, &WriteOptions::default())
        .expect("write the first volume");
    let second = write_volume(plan.clone(), &store, &second_dir, &WriteOptions::default())
        .expect("write the second volume");

    assert_eq!(
        first.path.file_name(),
        second.path.file_name(),
        "the volume directory is named after the bundle"
    );
    let first_manifest =
        String::from_utf8(fs::read(first.path.join("volume.json")).expect("read the manifest"))
            .expect("volume.json is UTF-8");
    let second_manifest =
        String::from_utf8(fs::read(second.path.join("volume.json")).expect("read the manifest"))
            .expect("volume.json is UTF-8");
    assert_eq!(
        first_manifest, second_manifest,
        "volume.json must be byte-identical across two runs"
    );
    assert!(
        first_manifest.contains(r#""created":"2026-12-08T19:47:50Z""#),
        "volume.json carries the reference time, not a clock read: {first_manifest}"
    );
    let first_files = relative_files(&first.path);
    let second_files = relative_files(&second.path);
    assert_eq!(
        first_files, second_files,
        "every archive path of the volume must be identical"
    );
    assert!(
        first_files.iter().any(|path| path.starts_with("payload/")),
        "the fixture must write a payload archive: {first_files:?}"
    );
    assert!(
        first_files.iter().any(|path| path.starts_with("meta/")),
        "the fixture must write a meta archive: {first_files:?}"
    );
    for path in &first_files {
        let first_bytes = fs::read(first.path.join(path)).expect("read a file");
        let second_bytes = fs::read(second.path.join(path)).expect("read a file");
        assert_eq!(
            first_bytes, second_bytes,
            "{path} must be byte-identical across two runs"
        );
        // The archives are compared byte for byte because no clock reaches
        // them: the tar writer sets the entry `mtime` to 0, and the ZIP
        // writer falls back to the format's default date (1980-01-01)
        // because `agm-archive` builds `zip` without its `time` feature
        // (crates/agm-archive/Cargo.toml). Protocol §5.5 lets transport
        // archives differ between exports, so a timestamp added here would
        // be legitimate; the failure would then point at this comparison,
        // and the entry names above would still have to match.
        if Path::new(path)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("zip"))
        {
            assert_eq!(
                archive_entries(&first.path.join(path)),
                archive_entries(&second.path.join(path)),
                "the entries of {path} must be identical"
            );
        }
    }

    let _ = fs::remove_dir_all(&store_dir);
    let _ = fs::remove_dir_all(&first_dir);
    let _ = fs::remove_dir_all(&second_dir);
}

#[test]
fn bundle_id_and_tid_are_identical_across_runs() {
    let store_dir = temp_dir("det-ids");
    let store = Store::open(&store_dir).expect("open the store");
    let first = build(&store, REPOSITORY, Kind::Cargo, 1, None, &FILES);
    let second = build(&store, REPOSITORY, Kind::Cargo, 2, Some(first), &FILES);
    let transitions = vec![
        seed_transition(REPOSITORY, first, &store),
        Transition {
            repository: REPOSITORY.to_string(),
            bases: vec![Some(Base {
                seq: 1,
                root: first,
            })],
            result: Base {
                seq: 2,
                root: second,
            },
            keep: vec![first, second],
            needs: Vec::new(),
            files: Vec::new(),
        },
    ];

    // The bundle id hashes the sorted `[repository, bases, result]` of
    // every transition (protocol §5.1), and a tid hashes one transition
    // (protocol §4.2.2). Neither depends on the order the caller lists
    // them in.
    for transition in &transitions {
        assert_eq!(
            transition.tid().expect("a tid"),
            transition.tid().expect("the same tid"),
            "a transition id must be stable"
        );
    }
    let forward = volume::bundle_id(REFERENCE_TIME, &transitions).expect("the bundle id");
    let mut reversed = transitions.clone();
    reversed.reverse();
    let backward = volume::bundle_id(REFERENCE_TIME, &reversed).expect("the bundle id");
    assert_eq!(
        forward, backward,
        "the bundle id must not depend on the order of the transitions"
    );
    assert_eq!(
        forward,
        volume::bundle_id(REFERENCE_TIME, &transitions).expect("the bundle id"),
        "the bundle id must be stable across runs"
    );

    let _ = fs::remove_dir_all(&store_dir);
}

#[test]
fn volume_json_is_identical_whatever_the_order_of_the_transitions() {
    // DESIGN §11.3 requires the same inputs to give a byte-identical
    // `volume.json`. A set of transitions is the same input whatever order
    // the caller collects it in; the bundle id sorts, and so must the
    // manifest if two runs that plan the same releases are to produce the
    // same signed bytes (protocol §1, §5.3).
    //
    // This test currently fails, and only in the last assertion: the
    // exporter copies `plan.transitions` in plan order into the manifest
    // (`crates/agm-export/src/write.rs`), so a different order gives a
    // different array. Everything else — the bundle id, the archives, the
    // meta limits and the totals — is already identical. The fix belongs to
    // `agm-export` (sort the transitions before writing them); tests may not
    // edit a crate, so the requirement stays pinned here rather than being
    // relaxed to the behaviour of the day.
    let (store_dir, first_dir, second_dir) = (
        temp_dir("det-order-store"),
        temp_dir("det-order-a"),
        temp_dir("det-order-b"),
    );
    let store = Store::open(&store_dir).expect("open the store");
    let cargo_root = build(&store, REPOSITORY, Kind::Cargo, 1, None, &FILES);
    let git_root = build(&store, "git-rust", Kind::Git, 1, None, &FILES);
    let cargo = seed_transition(REPOSITORY, cargo_root, &store);
    let git = seed_transition("git-rust", git_root, &store);

    let bundle =
        volume::bundle_id(REFERENCE_TIME, &[cargo.clone(), git.clone()]).expect("the bundle id");
    let forward = volume_plan(bundle.clone(), vec![cargo.clone(), git.clone()]);
    let backward = volume_plan(bundle, vec![git, cargo]);
    let first = write_volume(
        forward.clone(),
        &store,
        &first_dir,
        &WriteOptions::default(),
    )
    .expect("write the first volume");
    let second = write_volume(
        backward.clone(),
        &store,
        &second_dir,
        &WriteOptions::default(),
    )
    .expect("write the second volume");

    // Everything the order cannot affect is identical first, so a failure
    // below can only be the transition array.
    assert_eq!(
        first.manifest.bundle, second.manifest.bundle,
        "the bundle id is sorted, so it cannot depend on the order"
    );
    assert_eq!(
        first.manifest.archives, second.manifest.archives,
        "the payload archives must match"
    );
    assert_eq!(
        first.manifest.meta, second.manifest.meta,
        "the structural archives must match"
    );
    assert_eq!(
        first.manifest.totals, second.manifest.totals,
        "the volume totals must match"
    );
    let mut first_transitions = first.manifest.transitions.clone();
    let mut second_transitions = second.manifest.transitions.clone();
    first_transitions.sort_by(|left, right| left.repository.cmp(&right.repository));
    second_transitions.sort_by(|left, right| left.repository.cmp(&right.repository));
    assert_eq!(
        first_transitions, second_transitions,
        "both plans carry the same transitions"
    );
    // Compare the documents as text, so a failure shows which array moved.
    let first_manifest =
        String::from_utf8(fs::read(first.path.join("volume.json")).expect("read the manifest"))
            .expect("volume.json is UTF-8");
    let second_manifest =
        String::from_utf8(fs::read(second.path.join("volume.json")).expect("read the manifest"))
            .expect("volume.json is UTF-8");
    assert_eq!(
        first_manifest, second_manifest,
        "volume.json must not depend on the order of the transitions (DESIGN §11.3); \
         the exporter copies `plan.transitions` in plan order"
    );
    assert_eq!(
        relative_files(&first.path),
        relative_files(&second.path),
        "the archives of the two volumes must match"
    );

    let _ = fs::remove_dir_all(&store_dir);
    let _ = fs::remove_dir_all(&first_dir);
    let _ = fs::remove_dir_all(&second_dir);
}

/// The planner input of [`planner_output_is_identical_across_runs`]: a
/// small registry, four roots, a pin, one carried version and a budget.
fn planner_input(roots: Vec<PlanRoot>) -> PlanInput {
    let mut registry = Registry::new();
    let info = |package: &str, version: &str, deps: Vec<Dep>, size: u64| PkgVersionInfo {
        ver: PkgVer::parse(package, version).expect("a version"),
        deps,
        yanked: false,
        size,
    };
    let dep = |package: &str, req: &str| Dep::parse(package, req).expect("a requirement");
    registry.insert(info("a", "1.0.0", vec![dep("b", "^1"), dep("c", "*")], 10));
    registry.insert(info("b", "1.0.0", Vec::new(), 5));
    registry.insert(info("b", "1.5.0", Vec::new(), 5));
    registry.insert(info("c", "2.0.0", vec![dep("d", "^0.3")], 7));
    registry.insert(info("d", "0.3.1", Vec::new(), 3));
    registry.insert(info("e", "1.0.0", Vec::new(), 4));
    PlanInput {
        registry,
        roots,
        mandatory: vec![dep("d", "^0.3")],
        previous: vec![PrevVer {
            ver: PkgVer::parse("e", "1.0.0").expect("a version"),
            since: 500,
        }],
        drop: Vec::new(),
        config: PlanConfig {
            stick_secs: 26 * 7 * 24 * 60 * 60,
            budget: Some(30),
        },
        reference_time: 1_000,
    }
}

#[test]
fn planner_output_is_identical_across_runs() {
    let root = |package: &str, req: &str, score: u64| PlanRoot {
        dep: Dep::parse(package, req).expect("a requirement"),
        score,
        policy: VersionPolicy::Latest,
    };
    let roots = vec![
        root("a", "*", 100),
        root("e", "*", 90),
        root("c", "*", 80),
        root("b", "^1", 70),
    ];
    let first = plan(&planner_input(roots.clone()));
    let second = plan(&planner_input(roots.clone()));
    assert_eq!(
        first, second,
        "two runs over the same input must give the same plan"
    );
    // The outcome is ordered, so two equal plans serialise the same way.
    let selected: Vec<&PkgVer> = first.selected.keys().collect();
    let mut sorted = selected.clone();
    sorted.sort();
    assert_eq!(
        selected, sorted,
        "the selection must be iterated in a fixed order"
    );
}

/// A `tests/fixtures/cargo` file, by name.
fn cargo_fixture(name: &str) -> Vec<u8> {
    let path = format!("{}/tests/fixtures/cargo/{name}", env!("CARGO_MANIFEST_DIR"));
    fs::read(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"))
}

/// The bytes of every file the A1 cargo plan names: the fixture itself, or
/// the name list the plan builds.
fn cargo_plan_files(names: &[String]) -> Vec<(String, Vec<u8>)> {
    let fixtures: [(&str, &str); 9] = [
        ("index.crates.io/config.json", "config.json"),
        ("index.crates.io/3/s/syn", "syn.json"),
        ("index.crates.io/pr/oc/proc-macro2", "proc-macro2.json"),
        ("index.crates.io/qu/ot/quote", "quote.json"),
        ("index.crates.io/un/ic/unicode-ident", "unicode-ident.json"),
        (
            "static.crates.io/crates/syn/3.0.10/download",
            "syn-3.0.10.crate",
        ),
        (
            "static.crates.io/crates/proc-macro2/1.0.107/download",
            "proc-macro2-1.0.107.crate",
        ),
        (
            "static.crates.io/crates/quote/1.0.47/download",
            "quote-1.0.47.crate",
        ),
        (
            "static.crates.io/crates/unicode-ident/1.0.27/download",
            "unicode-ident-1.0.27.crate",
        ),
    ];
    let mut files = Vec::new();
    files.push((
        "index.crates.io/.agm-names".to_string(),
        agm_src_cargo::names_bytes(names),
    ));
    for (path, fixture) in fixtures {
        files.push((path.to_string(), cargo_fixture(fixture)));
    }
    files
}

/// The cargo snapshot of the A1 fixtures, planned from the selection A5
/// would save: the same inputs and the same reference time give the same
/// root (A6, DESIGN §11.3 phase 2a).
#[test]
fn a_cargo_snapshot_is_byte_identical_across_runs() {
    use agm_src_cargo::{DEFAULT_BASE_URL, parse_index_file, plan_snapshot};

    // The four selected versions of `syn`'s closure, and the fixture each
    // crate's index file is.
    let entries: Vec<agm_src_cargo::CrateEntry> = [
        ("syn.json", "syn", "3.0.10"),
        ("proc-macro2.json", "proc-macro2", "1.0.107"),
        ("quote.json", "quote", "1.0.47"),
        ("unicode-ident.json", "unicode-ident", "1.0.27"),
    ]
    .iter()
    .flat_map(|(file, name, version)| {
        let text = String::from_utf8(cargo_fixture(file)).expect("UTF-8");
        parse_index_file(&text)
            .expect("the fixture parses")
            .into_iter()
            .filter(move |entry| entry.name == *name && entry.version == *version)
            .collect::<Vec<_>>()
    })
    .collect();
    let pinned: BTreeSet<(String, String)> = entries
        .iter()
        .map(|entry| (entry.name.clone(), entry.version.clone()))
        .collect();
    let plan = plan_snapshot(&entries, &pinned, DEFAULT_BASE_URL).expect("a plan");

    let planned_files = cargo_plan_files(&plan.names);
    let dir = temp_dir("cargo-plan");
    fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir).unwrap();
    let bytes_of: std::collections::BTreeMap<String, Vec<u8>> = planned_files.into_iter().collect();
    let mut files = Vec::with_capacity(plan.files.len());
    for file in &plan.files {
        let bytes = bytes_of
            .get(&file.path)
            .cloned()
            .unwrap_or_else(|| panic!("no bytes for {}", file.path));
        let hash = Hash::of(&bytes);
        if let Some(planned) = &file.sha256 {
            assert_eq!(planned, &hash.to_hex(), "{}", file.path);
        }
        store.insert(&hash, &bytes).expect("insert a planned file");
        let size = u64::try_from(bytes.len()).expect("the size fits");
        if let Some(planned) = file.size {
            assert_eq!(planned, size, "{}", file.path);
        }
        files.push(SnapshotFile {
            path: file.path.clone(),
            hash,
            size,
        });
    }

    let spec = || SnapshotSpec {
        repository: REPOSITORY.to_string(),
        kind: Kind::Cargo,
        seq: 1,
        created: REFERENCE_TIME.to_string(),
        upstream_point: Hash::of(b"selection").to_hex(),
        parent: None,
        files: files.clone(),
        view: None,
    };
    let first = build_snapshot(&store, &spec()).expect("the first build");
    let second = build_snapshot(&store, &spec()).expect("the second build");
    assert_eq!(first, second, "the same inputs give the same root");
    let (paths, _structural) = snapshot_contents(&store, &first);
    let names: Vec<&str> = paths.iter().map(|(path, _, _)| path.as_str()).collect();
    assert_eq!(
        names,
        [
            "index.crates.io/.agm-names",
            "index.crates.io/3/s/syn",
            "index.crates.io/config.json",
            "index.crates.io/pr/oc/proc-macro2",
            "index.crates.io/qu/ot/quote",
            "index.crates.io/un/ic/unicode-ident",
            "static.crates.io/crates/proc-macro2/1.0.107/download",
            "static.crates.io/crates/quote/1.0.47/download",
            "static.crates.io/crates/syn/3.0.10/download",
            "static.crates.io/crates/unicode-ident/1.0.27/download",
        ]
    );
    let _ = fs::remove_dir_all(&dir);
}

/// The apt snapshot of two suites, planned from what the sync recorded
/// (B7): the real `InRelease` and `Packages` excerpt of Debian `trixie`
/// (B3), its `pool/` files as `Packages` names them, under the archive and
/// an `also` name. The same inputs give the same root, whatever the order
/// of the suites, and the root names the upstream and every suite URL.
#[test]
fn an_apt_snapshot_is_byte_identical_across_runs() {
    use agm_src_apt::{PlanFile, SyncedSuite, parse_packages, plan_snapshot, served_suites};

    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("crates/agm-src-apt/tests/fixtures/debian/dists/trixie");
    let dir = temp_dir("apt-plan");
    fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir).unwrap();
    let mut add = |path: &str, bytes: Vec<u8>| {
        let hash = store.insert(&Hash::of(&bytes), &bytes).expect("insert");
        PlanFile {
            path: path.to_string(),
            sha256: hash.to_hex(),
            size: u64::try_from(bytes.len()).expect("the size fits"),
        }
    };
    let packages_text = fs::read(fixtures.join("main/binary-amd64/Packages")).expect("the excerpt");
    let entries = parse_packages(std::str::from_utf8(&packages_text).unwrap()).expect("parses");
    let suite = |name: &str, add: &mut dyn FnMut(&str, Vec<u8>) -> PlanFile| SyncedSuite {
        archives: vec![
            "https://deb.debian.org/debian".to_string(),
            "https://ftp.debian.org/debian".to_string(),
        ],
        suite: name.to_string(),
        files: vec![
            add("InRelease", fs::read(fixtures.join("InRelease")).unwrap()),
            add("main/binary-amd64/Packages", packages_text.clone()),
        ],
        pool: entries
            .iter()
            .map(|entry| add(&entry.filename, entry.filename.clone().into_bytes()))
            .collect(),
    };
    let suites = vec![suite("trixie", &mut add), suite("trixie-updates", &mut add)];
    // The keyring travels at each archive's base (B16).
    let keyring = add("unread", b"a keyring".to_vec());
    let spec = |suites: &[SyncedSuite]| {
        let files = plan_snapshot(suites, Some(&keyring))
            .expect("a plan")
            .into_iter()
            .map(|file| SnapshotFile {
                path: file.path,
                hash: Hash::from_hex(&file.sha256).unwrap(),
                size: file.size,
            })
            .collect();
        SnapshotSpec {
            repository: "debian-13".to_string(),
            kind: Kind::Apt,
            seq: 1,
            created: REFERENCE_TIME.to_string(),
            upstream_point: Hash::of(b"selection").to_hex(),
            parent: None,
            files,
            view: Some(agm_core::root::View {
                upstream: "debian".to_string(),
                suites: served_suites(suites),
            }),
        }
    };
    let first = build_snapshot(&store, &spec(&suites)).expect("the first build");
    let second = build_snapshot(&store, &spec(&suites)).expect("the second build");
    let reversed: Vec<SyncedSuite> = suites.iter().rev().cloned().collect();
    let third = build_snapshot(&store, &spec(&reversed)).expect("the third build");
    assert_eq!(first, second, "the same inputs give the same root");
    assert_eq!(first, third, "the order of the suites does not matter");
    let root = Root::from_cjson(std::str::from_utf8(&store.get(&first).unwrap().unwrap()).unwrap())
        .unwrap();
    assert_eq!(
        root.view.unwrap().suites,
        [
            "https://deb.debian.org/debian/dists/trixie",
            "https://deb.debian.org/debian/dists/trixie-updates",
            "https://ftp.debian.org/debian/dists/trixie",
            "https://ftp.debian.org/debian/dists/trixie-updates",
        ]
    );
    let (paths, _structural) = snapshot_contents(&store, &first);
    let packages = Hash::of(&packages_text).to_hex();
    for host in ["deb.debian.org", "ftp.debian.org"] {
        for suite in ["trixie", "trixie-updates"] {
            let dists = format!("{host}/debian/dists/{suite}");
            for path in [
                format!("{dists}/InRelease"),
                format!("{dists}/main/binary-amd64/Packages"),
                format!("{dists}/main/binary-amd64/by-hash/SHA256/{packages}"),
            ] {
                assert!(paths.iter().any(|(served, _, _)| *served == path), "{path}");
            }
        }
        let curl = entries
            .iter()
            .find(|entry| entry.package == "curl")
            .unwrap();
        let path = format!("{host}/debian/{}", curl.filename);
        assert!(paths.iter().any(|(served, _, _)| *served == path), "{path}");
        let path = format!("{host}/debian/.agm-keyring");
        assert!(paths.iter().any(|(served, _, _)| *served == path), "{path}");
    }
    let _ = fs::remove_dir_all(&dir);
}
