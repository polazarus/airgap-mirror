//! Test helpers for the record and replay of a sync (J2): a sync recorded
//! on one online directory and replayed on another must write the same
//! files. Only for tests: `cfg(test)` here, the `testing` feature for the
//! tests of other crates.
#![allow(
    clippy::missing_panics_doc,
    reason = "test helpers, which panic on any failure"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use agm_fetch::Engine;
use agm_src_http::Fetcher;

use crate::dir::Online;
use crate::record::Record;
use crate::sync::{sync_recording, sync_replay};

/// Every file of an online directory but its store and `tmp/`, by path:
/// what a sync wrote.
#[must_use]
pub fn written(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, at: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(at).expect("read a directory") {
            let path = entry.expect("a directory entry").path();
            let name = path
                .strip_prefix(root)
                .expect("below the root")
                .to_string_lossy()
                .into_owned();
            if name == "store" || name == "tmp" {
                continue;
            }
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                out.insert(name, fs::read(&path).expect("read a file"));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// Give `to`'s store the blobs `record` names, from `from`'s: what a
/// candidate carries to the sign host.
pub fn carry(record: &Record, from: &Online, to: &Online) {
    for hash in record.blobs() {
        let bytes = from
            .store
            .get(&hash)
            .expect("read the store")
            .expect("a recorded blob");
        to.store.insert(&hash, &bytes).expect("insert a blob");
    }
}

/// Sync `fetch_host` through `engine` at `now`, recording; replay the
/// record on `sign_host`, which has the same configuration and state; and
/// check that both succeed and write the same files. The record is
/// returned.
pub fn assert_replays(
    fetch_host: &Online,
    sign_host: &Online,
    engine: &Engine<impl Fetcher>,
    now: jiff::Timestamp,
) -> Record {
    let (report, record) =
        sync_recording(fetch_host, now, engine, None).expect("the recorded sync");
    assert!(report.failed.is_empty(), "recorded: {:?}", report.failed);
    carry(&record, fetch_host, sign_host);
    let report = sync_replay(sign_host, now, &record).expect("the replay");
    assert!(report.failed.is_empty(), "replayed: {:?}", report.failed);
    let (fetched, replayed) = (written(&fetch_host.dir), written(&sign_host.dir));
    assert!(
        fetched.keys().any(|path| path.starts_with("selection/")),
        "no selection written: {:?}",
        fetched.keys()
    );
    assert_eq!(
        fetched.keys().collect::<Vec<_>>(),
        replayed.keys().collect::<Vec<_>>()
    );
    for (path, bytes) in &fetched {
        assert!(replayed[path] == *bytes, "{path} differs after the replay");
    }
    record
}
