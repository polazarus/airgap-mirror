//! `agm gc --online`: history retention and garbage collection of the
//! online store (DESIGN §3.5).
//!
//! The online store keeps:
//!
//! - every blob reached from a snapshot still in its repository's history;
//! - the latest snapshot of each repository, and the snapshots the last
//!   `overlap` releases of a channel name, whatever their age, since the
//!   next release lists them as bases;
//! - the bodies the fetch indexes name for kinds whose plans use them, every
//!   leaf and online input of each authoritative rustup selection and of
//!   the pypi selection, and the
//!   name and popularity lists of each cargo upstream;
//! - the ref lists the `git` selections name, and the git bundles the
//!   recorded transitions list, for a resend;
//! - the root and tree nodes of a snapshot that left its history, for
//!   `metadata_retention` after its creation, because recovery (protocol
//!   §4.5) checks hashes against them.
//!
//! A snapshot older than `retention` otherwise leaves its history, with
//! the transition records that name it, and goes into `retired.json`.
//! Everything else is removed, and then what no git snapshot or selection
//! needs in the bare repositories ([`crate::git_bundle`]). A root or node that cannot be read leaves
//! the reachable set unknown, so nothing is removed then.

use std::collections::BTreeSet;

use agm_core::history::Snapshot;
use agm_core::store::Hash;
use jiff::Timestamp;

use crate::Error;
use crate::config::before;
use crate::dir::{Online, Retired, RetiredSnapshot};

/// What [`gc`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    /// Snapshots that left their history.
    pub retired: u64,
    /// Retired snapshots past `metadata_retention`, now forgotten.
    pub forgotten: u64,
    /// Blobs kept.
    pub kept: u64,
    /// Blobs removed.
    pub removed: u64,
    /// Bytes those blobs held.
    pub bytes_freed: u64,
}

/// Apply the history retention at `now`, then remove every blob the
/// online store no longer needs.
///
/// # Errors
/// Returns an error when a history, a release list or the
/// store cannot be read or written, or when a kept root or tree node
/// cannot be read: nothing is removed then.
pub fn gc(online: &Online, now: Timestamp) -> Result<GcReport, Error> {
    let mut report = GcReport::default();
    let retired = retain(online, now, &mut report)?;
    let mut marked = mark(online, &retired)?;
    // The git objects behind the ref lists just marked (DESIGN §8.1).
    let git = crate::git_bundle::needed(online)?;
    marked.extend(&git.bundles);
    // One transaction for the sweep, not a commit per blob (check C5).
    let mut txn = online.store.begin_write()?;
    for hash in online.store.list()? {
        if marked.contains(&hash) {
            report.kept += 1;
            continue;
        }
        let size = online.store.size(&hash)?.unwrap_or(0);
        txn.remove(&hash)?;
        report.removed += 1;
        report.bytes_freed += size;
    }
    txn.commit()?;
    crate::git_bundle::forget_packed(online)?;
    crate::git_bundle::collect(online, &git)?;
    Ok(report)
}

/// Apply the retention at `now`: snapshots leave their history, with the
/// transitions that name them, and retired snapshots past
/// `metadata_retention` are forgotten. Returns the retired snapshots
/// still remembered.
///
/// `retired.json` is written before the histories, so a crash in between
/// leaves a snapshot listed twice at worst, which is harmless.
fn retain(online: &Online, now: Timestamp, report: &mut GcReport) -> Result<Retired, Error> {
    let cutoff = before(now, online.config.retention())?;
    let metadata_cutoff = before(now, online.config.metadata_retention())?;
    let pinned = pinned(online)?;
    let mut retired = online.retired()?;
    let mut trimmed = Vec::new();
    for id in online.store.histories()? {
        // The records' heads only: trimming reads no file list (R73).
        let Some(mut history) = online.store.snapshots(&id)? else {
            continue;
        };
        history.transitions = online.store.transition_heads(&id)?;
        let latest = history.latest().map(|snapshot| snapshot.seq);
        let (stay, go): (Vec<Snapshot>, Vec<Snapshot>) =
            history.snapshots.iter().cloned().partition(|snapshot| {
                Some(snapshot.seq) == latest
                    || pinned.contains(&(id.clone(), snapshot.seq))
                    || created(&snapshot.created).is_none_or(|at| at >= cutoff)
            });
        if go.is_empty() {
            continue;
        }
        let gone: BTreeSet<u64> = go.iter().map(|snapshot| snapshot.seq).collect();
        history.snapshots = stay;
        history.transitions.retain(|record| {
            !gone.contains(&record.result.seq)
                && record
                    .bases
                    .iter()
                    .flatten()
                    .all(|base| !gone.contains(&base.seq))
        });
        history
            .validate()
            .map_err(|error| Error::state(id.clone(), format!("trimming the history: {error}")))?;
        report.retired += go.len() as u64;
        retired
            .snapshots
            .extend(go.into_iter().map(|snapshot| RetiredSnapshot {
                repository: id.clone(),
                seq: snapshot.seq,
                root: snapshot.root,
                created: snapshot.created,
            }));
        trimmed.push(history);
    }
    let before_forget = retired.snapshots.len();
    retired
        .snapshots
        .retain(|snapshot| created(&snapshot.created).is_none_or(|at| at >= metadata_cutoff));
    report.forgotten = (before_forget - retired.snapshots.len()) as u64;
    if report.retired > 0 || report.forgotten > 0 {
        online.save_retired(&retired)?;
    }
    if !trimmed.is_empty() {
        let mut txn = online.store.begin_write()?;
        for history in &trimmed {
            txn.put_snapshots(history)?;
            let kept: BTreeSet<(u64, &str)> = history
                .transitions
                .iter()
                .map(|record| (record.result.seq, record.tid.as_str()))
                .collect();
            txn.retain_transitions(&history.repository, &mut |record| {
                kept.contains(&(record.result.seq, record.tid.as_str()))
            })?;
        }
        txn.commit()?;
    }
    Ok(retired)
}

/// Every blob the online store keeps (the module documentation).
fn mark(online: &Online, retired: &Retired) -> Result<BTreeSet<Hash>, Error> {
    let damaged = |error: agm_export::Error| {
        Error::state(
            "the online store",
            format!("damaged, nothing was removed: {error}"),
        )
    };
    let blobs = online.store.reader()?;
    let mut marked: BTreeSet<Hash> = BTreeSet::new();
    for id in online.store.histories()? {
        let Some(history) = online.store.snapshots(&id)? else {
            continue;
        };
        for snapshot in &history.snapshots {
            if !marked.contains(&snapshot.root) {
                marked.extend(agm_export::reachable(&blobs, snapshot.root).map_err(damaged)?);
            }
        }
    }
    for snapshot in &retired.snapshots {
        if !marked.contains(&snapshot.root) {
            marked.extend(agm_export::structure(&blobs, snapshot.root).map_err(damaged)?);
        }
    }
    for repository in online
        .config
        .repositories
        .values()
        .filter_map(crate::config::Repository::http)
    {
        let index = online.fetch_index(&repository.id);
        for url in &repository.urls {
            if let Some(entry) = index.get(url)? {
                marked.insert(entry.sha256);
            }
        }
    }
    // Rustup plans use this generation, not a possibly newer fetch index.
    // Reading every selection before the sweep also makes an unreadable one
    // stop GC before any blob is removed.
    for repository in online
        .config
        .repositories
        .values()
        .filter_map(crate::config::Repository::rustup)
    {
        if let Some(selection) = crate::rustup::read_selection(online, repository)? {
            marked.extend(selection.leaves().iter().map(|leaf| leaf.sha256));
            marked.extend(selection.online_inputs().iter().map(|input| input.sha256));
        }
    }
    // The pypi and uv selections, on the same rule (H4, H8).
    for repository in online
        .config
        .repositories
        .values()
        .filter_map(crate::config::Repository::pypi)
    {
        if let Some(selection) = crate::pypi::read_selection(online, repository)? {
            marked.extend(selection.leaves().iter().map(|leaf| leaf.sha256));
            marked.extend(selection.online_inputs().iter().map(|input| input.sha256));
        }
    }
    for repository in online
        .config
        .repositories
        .values()
        .filter_map(crate::config::Repository::uv)
    {
        if let Some(selection) = crate::uv::read_selection(online, repository)? {
            marked.extend(selection.leaves().iter().map(|leaf| leaf.sha256));
            marked.extend(selection.online_inputs().iter().map(|input| input.sha256));
        }
    }
    // The ref lists the next git plan reads.
    marked.extend(crate::git::selected_blobs(online)?);
    // The name and popularity lists of each cargo upstream, which the next
    // plan reads (E5).
    let upstreams: BTreeSet<&str> = online
        .config
        .repositories
        .values()
        .filter_map(crate::config::Repository::cargo)
        .map(|repository| repository.upstream.as_str())
        .collect();
    for upstream in upstreams {
        marked.extend(crate::cargo::names_blobs(online, upstream)?);
    }

    Ok(marked)
}

/// The snapshots the last `overlap` releases of each channel name: the
/// bases of its next release.
fn pinned(online: &Online) -> Result<BTreeSet<(String, u64)>, Error> {
    let mut pinned = BTreeSet::new();
    for (name, channel) in &online.config.channels {
        let list = online.releases(name)?;
        let window = usize::try_from(channel.overlap).unwrap_or(usize::MAX);
        for release in list.releases.iter().rev().take(window) {
            pinned.extend(
                release
                    .snapshots
                    .iter()
                    .map(|(id, snapshot)| (id.clone(), snapshot.seq)),
            );
        }
    }
    Ok(pinned)
}

/// The time an RFC 3339 `created` field names; `None` when it does not
/// parse, and such a snapshot is kept.
fn created(text: &str) -> Option<Timestamp> {
    text.parse().ok()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use agm_src_http::IndexEntry;

    use super::*;
    use crate::release::{ExportKind, export, plan};

    const URL: &str = "https://example.org/tool.tar.gz";

    /// An online directory, and the guard that removes it.
    fn online(tag: &str) -> (agm_testutil::TestDir, Online) {
        let dir = agm_testutil::TestDir::new(&format!("online-gc-{tag}"));
        fs::write(
            dir.join(crate::config::CONFIG_FILE),
            format!(
                "[repository.tools]\nkind = \"http\"\nurls = [\"{URL}\"]\n\n\
                 [channel.weekly]\ncadence = \"weekly\"\noverlap = 1\nseed = \"yearly\"\n\n\
                 [history]\nretention = \"30d\"\nmetadata_retention = \"60d\"\n"
            ),
        )
        .unwrap();
        let online = Online::open(&dir).unwrap();
        (dir, online)
    }

    /// Fetch `body` as the URL's new content, as `agm sync` would.
    fn fetched(online: &Online, body: &[u8]) -> Hash {
        let hash = online.store.insert(&Hash::of(body), body).unwrap();
        let mut index = online.fetch_index("tools");
        index.insert(IndexEntry {
            url: URL.to_string(),
            etag: None,
            last_modified: None,
            sha256: hash,
            size: body.len() as u64,
        });
        online.save_fetch_index(&mut index).unwrap();
        hash
    }

    fn day(n: i64) -> Timestamp {
        "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap()
            + jiff::SignedDuration::from_hours(24 * n)
    }

    fn at(n: i64) -> String {
        day(n).strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
    }

    fn snapshots(online: &Online) -> BTreeMap<String, Vec<u64>> {
        let mut all = BTreeMap::new();
        for id in online.store.histories().unwrap() {
            let history = online.store.history(&id).unwrap().unwrap();
            all.insert(
                id,
                history
                    .snapshots
                    .iter()
                    .map(|snapshot| snapshot.seq)
                    .collect(),
            );
        }
        all
    }

    fn root_of(online: &Online, seq: u64) -> Hash {
        let history = online.store.history("tools").unwrap().unwrap();
        history.snapshot_of(seq).unwrap().root
    }

    fn has(online: &Online, hash: &Hash) -> bool {
        online.store.contains(hash).unwrap()
    }

    #[test]
    fn retention_trims_histories_and_gc_keeps_structure_longer() {
        let (_dir, online) = online("retention");
        let a = fetched(&online, b"first release of the tool");
        plan(&online, &at(0)).unwrap();
        let b = fetched(&online, b"second release of the tool");
        plan(&online, &at(10)).unwrap();
        // A release at #2 pins it: the next release lists it as a base.
        let medium = online.dir.join("medium");
        export(
            &online,
            &ExportKind::Channel("weekly".into()),
            &medium,
            &at(10),
            0,
        )
        .unwrap();
        let c = fetched(&online, b"third release of the tool");
        plan(&online, &at(20)).unwrap();
        let first = root_of(&online, 1);
        let first_structure = agm_export::structure(&online.store, first).unwrap();

        // Nothing is old enough yet.
        let report = gc(&online, day(25)).unwrap();
        assert_eq!((report.retired, report.removed), (0, 0), "{report:?}");

        // At day 45, #1 is past the 30 days and leaves its history; #2 is
        // too, but the last release names it; #3 is the latest.
        let report = gc(&online, day(45)).unwrap();
        assert_eq!(
            (report.retired, report.forgotten, report.removed),
            (1, 0, 1),
            "{report:?}"
        );
        assert_eq!(
            snapshots(&online),
            BTreeMap::from([("tools".into(), vec![2, 3])])
        );
        assert!(!has(&online, &a), "the payload of #1 alone goes");
        for hash in [b, c].iter().chain(&first_structure) {
            assert!(has(&online, hash), "{hash} should stay");
        }
        let history = online.store.history("tools").unwrap().unwrap();
        assert_eq!(
            history.transitions.len(),
            1,
            "the release at #2 stays recorded"
        );

        // At day 70, the structure of #1 is past the 60 days too.
        let report = gc(&online, day(70)).unwrap();
        assert_eq!((report.retired, report.forgotten), (0, 1), "{report:?}");
        assert_eq!(report.removed, first_structure.len() as u64);
        assert!(!has(&online, &first));
        assert_eq!(online.retired().unwrap().snapshots, Vec::new());
        assert!(has(&online, &b) && has(&online, &c));

        // A second run finds nothing more to do.
        let report = gc(&online, day(70)).unwrap();
        assert_eq!(
            (report.retired, report.forgotten, report.removed),
            (0, 0, 0)
        );
    }

    fn rustup_online(tag: &str) -> (agm_testutil::TestDir, Online) {
        let dir = agm_testutil::TestDir::new(&format!("online-gc-{tag}"));
        fs::write(
            dir.join(crate::config::CONFIG_FILE),
            "[repository.r]\nkind = \"rustup\"\ntoolchains = [\"stable\"]\n\
             hosts = [\"x86_64-unknown-linux-gnu\"]\n",
        )
        .unwrap();
        let online = Online::open(&dir).unwrap();
        (dir, online)
    }

    fn rustup_selection(online: &Online, leaf_body: &[u8], input_body: &[u8]) -> (Hash, Hash) {
        let leaf_hash = online
            .store
            .insert(&Hash::of(leaf_body), leaf_body)
            .unwrap();
        let input_hash = online
            .store
            .insert(&Hash::of(input_body), input_body)
            .unwrap();
        let path =
            "static.rust-lang.org/dist/2026-01-02/rustc-1.0.0-x86_64-unknown-linux-gnu.tar.xz"
                .to_string();
        let selection = crate::rustup::Selection::new(
            "r",
            vec![crate::rustup::SelectedLeaf {
                url: format!("https://{path}"),
                path,
                sha256: leaf_hash,
                size: leaf_body.len() as u64,
            }],
            vec![crate::rustup::OnlineInput {
                url: "https://static.rust-lang.org/manifests.txt".to_string(),
                sha256: input_hash,
                size: input_body.len() as u64,
            }],
        );
        crate::rustup::write_selection(online, &selection).unwrap();
        (leaf_hash, input_hash)
    }

    #[test]
    fn gc_marks_the_old_authoritative_generation_not_a_newer_index() {
        let (_dir, online) = rustup_online("rustup-crash-window");
        let (old_leaf, old_input) = rustup_selection(&online, b"old leaf", b"old input");
        let new = online
            .store
            .insert(&Hash::of(b"new leaf"), b"new leaf")
            .unwrap();
        let url = "https://static.rust-lang.org/dist/2026-01-02/rustc-1.0.0-x86_64-unknown-linux-gnu.tar.xz";
        let mut index = online.fetch_index("r");
        index.insert(IndexEntry {
            url: url.to_string(),
            etag: Some("\"new\"".to_string()),
            last_modified: None,
            sha256: new,
            size: 8,
        });
        online.save_fetch_index(&mut index).unwrap();

        gc(&online, day(1)).unwrap();
        assert!(
            has(&online, &old_leaf),
            "the old selection leaf was removed"
        );
        assert!(has(&online, &old_input), "the old online input was removed");
        assert!(
            !has(&online, &new),
            "the unselected new orphan may be collected"
        );
    }

    #[test]
    fn an_unreadable_rustup_selection_stops_gc_before_removal() {
        let (_dir, online) = rustup_online("rustup-unreadable");
        fs::write(online.selection_path("r"), b"not CJSON").unwrap();
        let stray = online.store.insert(&Hash::of(b"stray"), b"stray").unwrap();
        assert!(gc(&online, day(1)).is_err());
        assert!(has(&online, &stray));
    }

    #[test]
    fn a_missing_node_stops_gc_before_it_removes_anything() {
        let (_dir, online) = online("damaged");
        fetched(&online, b"a body");
        plan(&online, &at(0)).unwrap();
        let stray = online.store.insert(&Hash::of(b"stray"), b"stray").unwrap();
        let root = root_of(&online, 1);
        let text = String::from_utf8(online.store.get(&root).unwrap().unwrap()).unwrap();
        let tree = agm_core::root::Root::from_cjson(&text).unwrap().tree;
        online.store.remove(&tree).unwrap();
        let error = gc(&online, day(1)).unwrap_err();
        assert!(matches!(error, crate::Error::State { .. }), "{error:?}");
        assert!(error.to_string().contains("nothing was removed"), "{error}");
        assert!(has(&online, &stray));
    }
}
