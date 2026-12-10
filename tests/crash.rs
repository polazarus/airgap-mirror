//! Interrupted-import tests (DESIGN §11.3 phase 1a: "a crash injected
//! mid-import leaves the previous state intact"; protocol §2, §4.1, §6.2,
//! §6.3).
//!
//! An import touches three places: the staging area, the main store with
//! its history, and the state documents. A run that stops between them must
//! leave a store that still describes one coherent state, and the parts that
//! did arrive must be recoverable by re-running the import.

use std::fs;
use std::path::PathBuf;

use agm_core::store::Hash;
use agm_core::volume::{Base, File, FileKind, Totals, Transition, Volume};
use agm_import::{ImportStore, RepoState};

/// The reference time of the volumes here (protocol §1).
const CREATED: &str = "2026-12-08T19:47:50Z";

const BUNDLE: &str = "20261208T1947Z-3f2a9c1e";

const REPOSITORY: &str = "crates-top5000";

/// A fresh, empty site root for one test.
fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agm-it-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir
}

/// A blob hash with a fixed pattern, for roots that are never stored.
fn hash(byte: u8) -> Hash {
    Hash::from_bytes([byte; 32])
}

/// A payload file of a transition at `path`.
fn file(path: &str, hash: Hash, size: u64) -> File {
    File {
        kind: FileKind::Blob,
        path: path.to_string(),
        sha256: hash,
        size,
        repo: None,
        prerequisites: Vec::new(),
        tips: Vec::new(),
    }
}

/// A transition of [`REPOSITORY`].
fn transition(
    bases: Vec<Option<Base>>,
    result: Base,
    keep: Vec<Hash>,
    files: Vec<File>,
) -> Transition {
    Transition {
        repository: REPOSITORY.to_string(),
        bases,
        result,
        keep,
        needs: Vec::new(),
        files,
    }
}

/// A one-volume bundle carrying `transitions`.
fn volume(transitions: &[Transition]) -> Volume {
    Volume {
        bundle: BUNDLE.to_string(),
        volume: 1,
        volumes: 1,
        created: CREATED.to_string(),
        transitions: transitions.to_vec(),
        meta: Vec::new(),
        archives: Vec::new(),
        trust: Vec::new(),
        totals: Totals { blobs: 0, bytes: 0 },
    }
}

#[test]
fn a_staged_blob_is_not_in_the_main_store_until_it_is_committed() {
    // Protocol §6.2: staging is not part of the repository state. A run
    // that stages a blob and stops before committing it must leave a store
    // that does not claim to hold the blob.
    let root = temp_dir("crash-staged");
    let bytes = b"payload of a volume that was never applied";
    let hash = Hash::of(bytes);
    {
        let store = ImportStore::open(&root).expect("open the site");
        store.stage_blob(&hash, bytes).expect("stage the blob");
        assert!(store.staged(&hash), "the blob is staged");
        assert!(
            !store.store().contains(&hash).expect("inspect the store"),
            "staging must not write the main store"
        );
        // The store is dropped here without `commit_staged`: that is the
        // crash between staging a volume and applying it.
    }
    let reopened = ImportStore::open(&root).expect("reopen the site");
    assert!(
        !reopened.store().contains(&hash).expect("inspect the store"),
        "a reopened store must not see a blob that was never committed"
    );
    assert!(
        reopened
            .state(REPOSITORY)
            .expect("read the state")
            .is_none(),
        "no state document must exist for an import that applied nothing"
    );
    assert!(
        reopened
            .live_root(REPOSITORY)
            .expect("read the live root")
            .is_none(),
        "nothing may be live after an interrupted import"
    );
    // The staging copy did arrive and is still there: reopening keeps the
    // site's files (protocol §2), and the import has to commit or drop it
    // explicitly.
    assert!(
        reopened.staged(&hash),
        "the staged copy survives in staging; only the main store is untouched"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn an_unstaged_payload_is_a_hole_and_moves_nothing_else() {
    // Protocol §6.3 step 3: a payload file that never arrived joins the
    // missing set. The snapshot it belongs to is already applied here, so
    // recording the hole must not move `seq`, `root` or `live`: that is
    // what keeps an interrupted import from looking like a rollback.
    let root = temp_dir("crash-hole");
    let store = ImportStore::open(&root).expect("open the site");
    let first = hash(0x11);
    let arrived = b"payload that made it through the medium";
    let arrived_hash = Hash::of(arrived);
    let seed = transition(
        vec![None],
        Base {
            seq: 1,
            root: first,
        },
        vec![first],
        vec![file(
            "files/aa/bb-arrived.bin",
            arrived_hash,
            u64::try_from(arrived.len()).expect("the size fits in a u64"),
        )],
    );
    store.stage_blob(&arrived_hash, arrived).expect("stage");
    let applied = store
        .apply(&volume(std::slice::from_ref(&seed)), &seed)
        .expect("apply the seed");
    assert!(applied.activated, "a seed with its payload applies");
    let before = store
        .state(REPOSITORY)
        .expect("read the state")
        .expect("the seed wrote a state");
    assert_eq!(before.seq, 1, "the seed is snapshot 1");
    assert_eq!(before.root, Some(first), "the state records the seed root");
    assert_eq!(
        before.live,
        Some(first),
        "a seed with its structural blobs goes live"
    );
    assert!(before.missing.is_empty(), "nothing is missing yet");

    // The interrupted case: the same snapshot's second payload file was
    // lost in transit. Re-applying the transition for the snapshot we are
    // on (its result is the current state) records the hole.
    let lost = b"payload a scanner removed";
    let lost_hash = Hash::of(lost);
    let interrupted = transition(
        vec![Some(Base {
            seq: 1,
            root: first,
        })],
        Base {
            seq: 1,
            root: first,
        },
        vec![first],
        vec![file(
            "files/cc/dd-lost.bin",
            lost_hash,
            u64::try_from(lost.len()).expect("the size fits in a u64"),
        )],
    );
    let applied = store
        .apply(&volume(std::slice::from_ref(&interrupted)), &interrupted)
        .expect("apply the replay");
    assert_eq!(
        applied.missing,
        vec![lost_hash],
        "the unstaged payload must be reported as a hole"
    );
    let after = store
        .state(REPOSITORY)
        .expect("read the state")
        .expect("the state is still there");
    assert_eq!(
        (after.seq, after.root, after.live),
        (before.seq, before.root, before.live),
        "a hole in an applied snapshot must not move seq, root or live"
    );
    assert_eq!(after.keep, before.keep, "the kept roots are unchanged");
    assert_eq!(
        after.missing,
        vec![lost_hash],
        "the state must record the missing payload"
    );
    assert!(
        !store
            .store()
            .contains(&lost_hash)
            .expect("inspect the store"),
        "a hole never enters the main store"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_truncated_state_document_is_rejected_and_the_previous_state_stays_readable() {
    // Protocol §1: the state documents are parsed strictly. A document that
    // was cut short by a crash must be rejected, and the rejection must not
    // damage the state the site had before.
    let root = temp_dir("crash-state");
    let store = ImportStore::open(&root).expect("open the site");
    let first = hash(0x22);
    let seed = transition(
        vec![None],
        Base {
            seq: 1,
            root: first,
        },
        vec![first],
        Vec::new(),
    );
    store
        .apply(&volume(std::slice::from_ref(&seed)), &seed)
        .expect("apply the seed");
    let previous_state = store
        .state(REPOSITORY)
        .expect("read the state")
        .expect("the seed wrote a state");
    let path = root.join("state").join(format!("{REPOSITORY}.json"));
    let previous_text = fs::read_to_string(&path).expect("read the state document");
    assert_eq!(
        RepoState::from_cjson(&previous_text).expect("the document parses"),
        previous_state,
        "the stored document is the state the store reports"
    );

    // Write a state document by hand: the six fields of protocol §4.1,
    // with a missing-set entry the store has never recorded, so the test
    // shows that the reader reads the file rather than a cached state.
    let hand_written_hole = hash(0x33);
    let handwritten = format!(
        concat!(
            r#"{{"agm":"state/1","keep":["{root}"],"live":"{root}","missing":["{hole}"],"#,
            r#""repository":"{repository}","root":"{root}","seq":1}}"#
        ),
        root = first.to_hex(),
        hole = hand_written_hole.to_hex(),
        repository = REPOSITORY,
    );
    fs::write(&path, &handwritten).expect("write the document by hand");
    let hand_written_state = store
        .state(REPOSITORY)
        .expect("read the hand-written state")
        .expect("some state");
    assert_eq!(
        (
            hand_written_state.seq,
            hand_written_state.root,
            hand_written_state.live
        ),
        (previous_state.seq, previous_state.root, previous_state.live),
        "the hand-written document describes the same snapshot"
    );
    assert_eq!(
        hand_written_state.missing,
        vec![hand_written_hole],
        "the reader takes the missing set from the document on disk"
    );

    // A torn write: the file is cut in the middle.
    let truncated = handwritten[..handwritten.len() / 2].to_string();
    fs::write(&path, &truncated).expect("truncate the document");
    assert!(
        store.state(REPOSITORY).is_err(),
        "a truncated state document must be rejected, not guessed"
    );
    assert_eq!(
        fs::read_to_string(&path).expect("read the rejected document"),
        truncated,
        "a rejected read must leave the file as it found it"
    );

    // The previous state is still readable: restoring the bytes the site
    // had before the torn write gives the state back unchanged.
    fs::write(&path, &previous_text).expect("restore the state document");
    assert_eq!(
        store
            .state(REPOSITORY)
            .expect("read the restored state")
            .expect("some state"),
        previous_state,
        "the previous state must survive a rejected document"
    );
    let _ = fs::remove_dir_all(&root);
}
