//! `agm verify --online`: scrub the online store (DESIGN §3.5).
//!
//! Every blob is re-hashed, and every snapshot still in a history is
//! walked, so that a blob that rotted or went missing is found. A bad or
//! missing blob that a fetch index names is fetched again from its URL:
//! if the URL still serves the same bytes, the blob is repaired.
//! Otherwise the fetch index takes the new body, so the next `agm plan`
//! builds from what upstream serves now, and the damage is reported.
//!
//! Blobs named by a fetch index can be re-fetched for the kinds whose plans
//! use that index. Rustup and `pypi` instead repair only from their
//! authoritative selection's exact URL, hash, and size, never from a newer
//! index generation.
//! A Git LFS object is asked for again through its repo's batch API.
//! The bare git repositories are checked too, pack by pack and for every
//! object the histories and selections need, and reported.
//! Other damaged blobs and tree nodes are reported for backup restoration.

use std::collections::{BTreeMap, BTreeSet};

use agm_core::store::Hash;
use agm_fetch::Engine;
use agm_src_http::Fetcher;

use crate::Error;
use crate::dir::Online;
use crate::sync::{sync_url, sync_url_expected};

/// What [`verify`] found and did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ScrubReport {
    /// Blobs re-hashed.
    pub blobs: u64,
    /// Bytes read.
    pub bytes: u64,
    /// Blobs that did not hash to their name, or could not be read.
    pub corrupt: Vec<Hash>,
    /// Blobs a kept snapshot reaches that the store does not hold.
    pub missing: Vec<Hash>,
    /// Damaged blobs fetched again, intact.
    pub repaired: Vec<Hash>,
    /// One line per damaged blob that stays damaged.
    pub problems: Vec<String>,
}

/// One exact repair source in an authoritative rustup generation.
#[derive(Clone, Debug, PartialEq, Eq)]
struct AuthoritativeFile {
    url: String,
    hash: Hash,
    size: u64,
}

/// Read every authoritative rustup, `pypi` and `uv` leaf and online input before scanning or
/// repairing. An unreadable selection is an error, not permission to use a
/// newer fetch index as a substitute generation.
fn authoritative_files(online: &Online) -> Result<Vec<AuthoritativeFile>, Error> {
    let mut files = Vec::new();
    for repository in online
        .config
        .repositories
        .values()
        .filter_map(crate::config::Repository::rustup)
    {
        if let Some(selection) = crate::rustup::read_selection(online, repository)? {
            files.extend(selection.leaves().iter().map(|leaf| AuthoritativeFile {
                url: leaf.url.clone(),
                hash: leaf.sha256,
                size: leaf.size,
            }));
            files.extend(
                selection
                    .online_inputs()
                    .iter()
                    .map(|input| AuthoritativeFile {
                        url: input.url.clone(),
                        hash: input.sha256,
                        size: input.size,
                    }),
            );
        }
    }
    for repository in online
        .config
        .repositories
        .values()
        .filter_map(crate::config::Repository::pypi)
    {
        if let Some(selection) = crate::pypi::read_selection(online, repository)? {
            files.extend(selection.leaves().iter().map(|leaf| AuthoritativeFile {
                url: leaf.url.clone(),
                hash: leaf.sha256,
                size: leaf.size,
            }));
            files.extend(
                selection
                    .online_inputs()
                    .iter()
                    .map(|input| AuthoritativeFile {
                        url: input.url.clone(),
                        hash: input.sha256,
                        size: input.size,
                    }),
            );
        }
    }
    for repository in online
        .config
        .repositories
        .values()
        .filter_map(crate::config::Repository::uv)
    {
        if let Some(selection) = crate::uv::read_selection(online, repository)? {
            files.extend(selection.leaves().iter().map(|leaf| AuthoritativeFile {
                url: leaf.url.clone(),
                hash: leaf.sha256,
                size: leaf.size,
            }));
            files.extend(
                selection
                    .online_inputs()
                    .iter()
                    .map(|input| AuthoritativeFile {
                        url: input.url.clone(),
                        hash: input.sha256,
                        size: input.size,
                    }),
            );
        }
    }
    files.sort_by(|left, right| {
        (&left.url, left.hash, left.size).cmp(&(&right.url, right.hash, right.size))
    });
    Ok(files)
}

impl ScrubReport {
    /// Whether the store is whole after the scrub.
    #[must_use]
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }
}

/// Re-hash every blob of the online store, check every kept snapshot, and
/// re-fetch what is damaged where a URL still serves it.
///
/// # Errors
/// Returns an error when the store, a history or a fetch
/// index cannot be read or written. Damage is in the report instead.
pub fn verify(online: &Online, engine: &Engine<impl Fetcher>) -> Result<ScrubReport, Error> {
    let authoritative = authoritative_files(online)?;
    let mut report = ScrubReport::default();
    // One read transaction for every lookup: one each costs more than the
    // lookup (check C5).
    let blobs = online.store.reader()?;
    for hash in blobs.list()? {
        report.blobs += 1;
        let intact = match blobs.open_blob(&hash) {
            Ok(Some(blob)) => match Hash::of_reader(blob) {
                Ok((actual, size)) => {
                    report.bytes += size;
                    actual == hash
                }
                Err(_) => false,
            },
            Ok(None) | Err(_) => false,
        };
        if !intact {
            report.corrupt.push(hash);
        }
    }
    let mut seen = BTreeSet::new();
    for id in online.store.histories()? {
        let Some(history) = online.store.snapshots(&id)? else {
            continue;
        };
        for snapshot in &history.snapshots {
            match agm_export::reachable(&blobs, snapshot.root) {
                Ok(reached) => seen.extend(reached),
                Err(error) => report
                    .problems
                    .push(format!("{id}: snapshot #{}: {error}", snapshot.seq)),
            }
        }
    }
    // Authoritative leaves and online inputs are required even before their
    // first snapshot enters a history. Check their recorded sizes as well as
    // the content hash scan above.
    seen.extend(authoritative.iter().map(|file| file.hash));
    let mut size_mismatches = BTreeMap::new();
    for file in &authoritative {
        if let Some(actual) = blobs.size(&file.hash)?
            && actual != file.size
        {
            // The content hash is intact: this is inconsistent authoritative
            // metadata, not permission to delete a good blob. Planning will
            // refuse the size mismatch until a sync writes a coherent state.
            size_mismatches.insert(
                file.hash,
                format!(
                    "{}: selection records {} bytes, store contains {actual}",
                    file.url, file.size
                ),
            );
        }
    }
    for hash in seen {
        if !blobs.contains(&hash)? {
            report.missing.push(hash);
        }
    }
    report.corrupt.sort();
    report.corrupt.dedup();
    report.missing.sort();
    report.missing.dedup();
    // The repairs write: the reader's snapshot ends here.
    drop(blobs);
    let damaged: BTreeSet<Hash> = report
        .corrupt
        .iter()
        .chain(&report.missing)
        .copied()
        .collect();
    for hash in damaged {
        match refetch(online, engine, hash, &authoritative)? {
            Ok(()) => {
                report.repaired.push(hash);
                size_mismatches.remove(&hash);
            }
            Err(problem) => report.problems.push(problem),
        }
    }
    report.problems.extend(size_mismatches.into_values());
    report.problems.extend(crate::git_bundle::check(online)?);
    Ok(report)
}

/// Fetch `hash` again from a URL whose fetch index names it: `Ok(())` when
/// one served it intact, the problem otherwise.
fn refetch(
    online: &Online,
    engine: &Engine<impl Fetcher>,
    hash: Hash,
    authoritative: &[AuthoritativeFile],
) -> Result<Result<(), String>, Error> {
    let mut tried = Vec::new();
    for file in authoritative.iter().filter(|file| file.hash == hash) {
        // Never send a newer index validator: this request is for the exact
        // authoritative hash and size, and does not update that index.
        online.store.remove(&hash)?;
        match sync_url_expected(online, engine, &file.url, hash, file.size) {
            Ok(entry) if entry.sha256 == hash && entry.size == file.size => return Ok(Ok(())),
            Ok(entry) => tried.push(format!(
                "{} served {}/{} bytes instead",
                file.url, entry.sha256, entry.size
            )),
            Err(error) if error.is_view() => tried.push(format!("{}: {error}", file.url)),
            Err(error) => return Err(error),
        }
    }
    if let Some(result) = crate::git_lfs::repair(online, engine, hash)? {
        match result {
            Ok(()) => return Ok(Ok(())),
            Err(problem) => tried.push(problem),
        }
    }
    for repository in online
        .config
        .repositories
        .values()
        .filter_map(crate::config::Repository::http)
    {
        let mut index = online.fetch_index(&repository.id);
        for url in &repository.urls {
            if index.get(url)?.is_none_or(|entry| entry.sha256 != hash) {
                continue;
            }
            // The damaged copy must go first: the store does not replace
            // a blob it already holds.
            online.store.remove(&hash)?;
            match sync_url(online, engine, None, url) {
                Ok(Some(entry)) => {
                    let same = entry.sha256 == hash;
                    index.insert(entry);
                    online.save_fetch_index(&mut index)?;
                    if same {
                        return Ok(Ok(()));
                    }
                    tried.push(format!("{url} serves other bytes now"));
                }
                Ok(None) => tried.push(format!("{url} answered 304")),
                Err(error) if error.is_view() => tried.push(format!("{url}: {error}")),
                Err(error) => return Err(error),
            }
        }
    }
    Ok(Err(if tried.is_empty() {
        format!("{hash}: damaged, and no URL serves it any more; restore it from a backup")
    } else {
        format!(
            "{hash}: damaged, and fetching it again failed: {}",
            tried.join("; ")
        )
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io;
    use std::sync::atomic::{AtomicU32, Ordering};

    use agm_src_http::{BoxBody, FetchError, FetchSpec, Headers, IndexEntry, ReadBody};

    use super::*;
    use crate::release::plan;

    const URL: &str = "https://example.org/tool.tar.gz";

    /// A server that always sends `body`, and counts the requests.
    struct Serves(Vec<u8>, AtomicU32);

    impl Fetcher for Serves {
        fn get(
            &self,
            _: &FetchSpec,
        ) -> impl Future<Output = Result<(Headers, BoxBody<'_>), FetchError>> {
            self.1.fetch_add(1, Ordering::SeqCst);
            let headers = Headers {
                etag: None,
                last_modified: None,
                content_length: Some(self.0.len() as u64),
                range_start: None,
                status: 200,
                extra: BTreeMap::default(),
            };
            std::future::ready(Ok((
                headers,
                Box::pin(ReadBody(io::Cursor::new(self.0.clone()))) as BoxBody<'_>,
            )))
        }
    }

    /// A per-URL server for authoritative rustup repair tests.
    struct MapServes(BTreeMap<String, Vec<u8>>, AtomicU32);

    impl Fetcher for MapServes {
        fn get(
            &self,
            spec: &FetchSpec,
        ) -> impl Future<Output = Result<(Headers, BoxBody<'_>), FetchError>> {
            self.1.fetch_add(1, Ordering::SeqCst);
            let body = self.0.get(&spec.url).cloned();
            let headers = Headers {
                etag: None,
                last_modified: None,
                content_length: body.as_ref().map(|body| body.len() as u64),
                range_start: None,
                status: if body.is_some() { 200 } else { 404 },
                extra: BTreeMap::default(),
            };
            std::future::ready(Ok((
                headers,
                Box::pin(ReadBody(io::Cursor::new(body.unwrap_or_default()))) as BoxBody<'_>,
            )))
        }
    }

    /// Verify `online`, fetching again from a server that sends `body`:
    /// the report, and how many requests the server saw.
    fn verify_serving(online: &Online, body: Vec<u8>) -> (ScrubReport, u32) {
        let engine = Engine::new(Serves(body, AtomicU32::new(0))).unwrap();
        let report = verify(online, &engine).unwrap();
        (report, engine.fetcher().1.load(Ordering::SeqCst))
    }

    /// An online directory, and the guard that removes it.
    fn online(tag: &str) -> (agm_testutil::TestDir, Online) {
        let dir = agm_testutil::TestDir::new(&format!("online-verify-{tag}"));
        fs::write(
            dir.join(crate::config::CONFIG_FILE),
            format!("[repository.tools]\nkind = \"http\"\nurls = [\"{URL}\"]\n"),
        )
        .unwrap();
        let online = Online::open(&dir).unwrap();
        (dir, online)
    }

    /// A body big enough to be stored as a file.
    fn body(seed: u8) -> Vec<u8> {
        (0..100_000u32).map(|i| (i % 251) as u8 ^ seed).collect()
    }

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
        plan(online, "2026-01-01T00:00:00Z").unwrap();
        hash
    }

    fn corrupt(online: &Online, hash: &Hash) {
        let hex = hash.to_hex();
        let path = online
            .dir
            .join("store/objects")
            .join(&hex[..2])
            .join(&hex[2..]);
        let mut bytes = fs::read(&path).unwrap();
        bytes[1000] ^= 1;
        fs::write(&path, bytes).unwrap();
    }

    const RUSTUP_LEAF_URL: &str =
        "https://static.rust-lang.org/dist/2026-01-02/rustc-1.0.0-x86_64-unknown-linux-gnu.tar.xz";
    const RUSTUP_INPUT_URL: &str = "https://static.rust-lang.org/manifests.txt";

    struct RustupState {
        _dir: agm_testutil::TestDir,
        online: Online,
        leaf: Hash,
        input: Hash,
        selection: crate::rustup::Selection,
    }

    /// Store an old leaf and online input, write their authoritative
    /// selection, then move only the revalidation index to a newer hash.
    fn rustup_state(tag: &str, leaf_body: &[u8], input_body: &[u8]) -> RustupState {
        let dir = agm_testutil::TestDir::new(&format!("online-verify-{tag}"));
        fs::write(
            dir.join(crate::config::CONFIG_FILE),
            "[repository.r]\nkind = \"rustup\"\ntoolchains = [\"stable\"]\n\
             hosts = [\"x86_64-unknown-linux-gnu\"]\n",
        )
        .unwrap();
        let online = Online::open(&dir).unwrap();
        let leaf = online
            .store
            .insert(&Hash::of(leaf_body), leaf_body)
            .unwrap();
        let input = online
            .store
            .insert(&Hash::of(input_body), input_body)
            .unwrap();
        let selection = crate::rustup::Selection::new(
            "r",
            vec![crate::rustup::SelectedLeaf {
                url: RUSTUP_LEAF_URL.to_string(),
                path: "static.rust-lang.org/dist/2026-01-02/rustc-1.0.0-x86_64-unknown-linux-gnu.tar.xz".to_string(),
                sha256: leaf,
                size: leaf_body.len() as u64,
            }],
            vec![crate::rustup::OnlineInput {
                url: RUSTUP_INPUT_URL.to_string(),
                sha256: input,
                size: input_body.len() as u64,
            }],
        );
        crate::rustup::write_selection(&online, &selection).unwrap();
        let newer = Hash::of(b"new");
        let mut index = online.fetch_index("r");
        for url in [RUSTUP_LEAF_URL, RUSTUP_INPUT_URL] {
            index.insert(IndexEntry {
                url: url.to_string(),
                etag: Some("\"new\"".to_string()),
                last_modified: None,
                sha256: newer,
                size: 3,
            });
        }
        online.save_fetch_index(&mut index).unwrap();
        RustupState {
            _dir: dir,
            online,
            leaf,
            input,
            selection,
        }
    }

    fn verify_map(online: &Online, leaf_body: &[u8], input_body: &[u8]) -> (ScrubReport, u32) {
        let engine = Engine::new(MapServes(
            BTreeMap::from([
                (RUSTUP_LEAF_URL.to_string(), leaf_body.to_vec()),
                (RUSTUP_INPUT_URL.to_string(), input_body.to_vec()),
            ]),
            AtomicU32::new(0),
        ))
        .unwrap();
        let report = verify(online, &engine).unwrap();
        (report, engine.fetcher().1.load(Ordering::SeqCst))
    }

    fn assert_newer_index_unchanged(online: &Online) {
        let index = online.fetch_index("r");
        for url in [RUSTUP_LEAF_URL, RUSTUP_INPUT_URL] {
            assert_eq!(
                index.get(url).unwrap().unwrap().sha256,
                Hash::of(b"new"),
                "verify rewrote the newer cache entry for {url}"
            );
        }
    }

    #[test]
    fn rustup_missing_leaves_and_online_inputs_repair_from_the_old_selection() {
        let state = rustup_state("rustup-missing", b"old leaf", b"old input");
        state.online.store.remove(&state.leaf).unwrap();
        state.online.store.remove(&state.input).unwrap();
        let (report, asked) = verify_map(&state.online, b"old leaf", b"old input");
        for hash in [state.leaf, state.input] {
            assert!(report.missing.contains(&hash), "{report:?}");
            assert!(report.repaired.contains(&hash), "{report:?}");
        }
        assert!(report.ok(), "{report:?}");
        assert_eq!(asked, 2);
        assert_eq!(
            state.online.store.get(&state.leaf).unwrap().unwrap(),
            b"old leaf"
        );
        assert_eq!(
            state.online.store.get(&state.input).unwrap().unwrap(),
            b"old input"
        );
        assert_newer_index_unchanged(&state.online);
        let repository = state.online.config.repositories["r"].rustup().unwrap();
        assert_eq!(
            crate::rustup::read_selection(&state.online, repository)
                .unwrap()
                .unwrap(),
            state.selection
        );
    }

    #[test]
    fn rustup_a_truncated_leaf_is_restored_to_its_recorded_size() {
        let leaf_body = body(9);
        let state = rustup_state("rustup-truncated", &leaf_body, b"old input");
        let hex = state.leaf.to_hex();
        let path = state
            .online
            .dir
            .join("store/objects")
            .join(&hex[..2])
            .join(&hex[2..]);
        fs::write(&path, &leaf_body[..leaf_body.len() - 1]).unwrap();
        let (report, _) = verify_map(&state.online, &leaf_body, b"old input");
        assert!(report.corrupt.contains(&state.leaf), "{report:?}");
        assert!(report.repaired.contains(&state.leaf), "{report:?}");
        assert!(report.ok(), "{report:?}");
        assert_eq!(
            state.online.store.get(&state.leaf).unwrap().unwrap(),
            leaf_body
        );
        assert_eq!(
            state.online.store.size(&state.leaf).unwrap(),
            Some(leaf_body.len() as u64)
        );
        assert_newer_index_unchanged(&state.online);
    }

    #[test]
    fn rustup_a_recorded_wrong_size_is_not_repaired_from_a_newer_index() {
        let state = rustup_state("rustup-wrong-size", b"old leaf", b"old input");
        let mut leaf = state.selection.leaves()[0].clone();
        leaf.size += 1;
        let wrong = crate::rustup::Selection::new(
            "r",
            vec![leaf],
            state.selection.online_inputs().to_vec(),
        );
        crate::rustup::write_selection(&state.online, &wrong).unwrap();
        let before = fs::read(state.online.selection_path("r")).unwrap();
        let (report, _) = verify_map(&state.online, b"old leaf", b"old input");
        assert!(!report.repaired.contains(&state.leaf), "{report:?}");
        assert!(
            report
                .problems
                .iter()
                .any(|problem| problem.contains("selection records")),
            "{report:?}"
        );
        assert!(!report.ok());
        assert_eq!(
            state.online.store.get(&state.leaf).unwrap().unwrap(),
            b"old leaf",
            "a size-only metadata mismatch must not delete intact content"
        );
        assert_eq!(fs::read(state.online.selection_path("r")).unwrap(), before);
        assert_newer_index_unchanged(&state.online);
    }

    #[test]
    fn a_sound_store_verifies_without_fetching() {
        let (_dir, online) = online("sound");
        fetched(&online, &body(0));
        let (report, asked) = verify_serving(&online, Vec::new());
        assert!(report.ok(), "{report:?}");
        assert!(report.blobs >= 3, "a body, a node and a root: {report:?}");
        assert_eq!(asked, 0);
    }

    /// R82: a repair this machine cannot write is an error, not one more
    /// URL that failed.
    #[test]
    fn a_repair_that_cannot_be_written_is_a_local_failure() {
        let (_dir, online) = online("local");
        let good = body(0);
        let hash = fetched(&online, &good);
        online.store.remove(&hash).unwrap();
        fs::write(online.tmp().join("partial"), b"not a directory").unwrap();
        let engine = Engine::new(Serves(good, AtomicU32::new(0))).unwrap();
        let error = verify(&online, &engine).unwrap_err();
        assert!(matches!(error, Error::Io { .. }), "{error:?}");
    }

    #[test]
    fn a_rotten_blob_is_fetched_again() {
        let (_dir, online) = online("rotten");
        let good = body(0);
        let hash = fetched(&online, &good);
        corrupt(&online, &hash);
        let report = verify_serving(&online, good.clone()).0;
        assert_eq!(report.corrupt, vec![hash]);
        assert_eq!(report.repaired, vec![hash]);
        assert!(report.ok(), "{report:?}");
        assert_eq!(online.store.get(&hash).unwrap().unwrap(), good);
        let again = verify_serving(&online, Vec::new()).0;
        assert_eq!(again.corrupt, Vec::new());
    }

    #[test]
    fn a_blob_upstream_no_longer_serves_is_reported() {
        let (_dir, online) = online("moved-on");
        let hash = fetched(&online, &body(0));
        corrupt(&online, &hash);
        let newer = body(7);
        let report = verify_serving(&online, newer.clone()).0;
        assert_eq!(report.repaired, Vec::new());
        assert_eq!(report.problems.len(), 1, "{report:?}");
        assert!(report.problems[0].contains("other bytes"), "{report:?}");
        // The fetch index follows upstream, so the next plan builds from it.
        let index = online.fetch_index("tools");
        assert_eq!(index.get(URL).unwrap().unwrap().sha256, Hash::of(&newer));

        // A missing blob that no URL serves any more is reported too.
        let report = verify_serving(&online, Vec::new()).0;
        assert_eq!(report.missing, vec![hash], "{report:?}");
        assert!(
            report.problems[0].contains("restore it from a backup"),
            "{report:?}"
        );
    }
}
