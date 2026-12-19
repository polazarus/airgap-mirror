//! `agm verify --online`: scrub the online store (DESIGN §3.5).
//!
//! Every blob is re-hashed, and every snapshot still in a history is
//! walked, so that a blob that rotted or went missing is found. A bad or
//! missing blob that a fetch index names is fetched again from its URL:
//! if the URL still serves the same bytes, the blob is repaired.
//! Otherwise the fetch index takes the new body, so the next `agm plan`
//! builds from what upstream serves now, and the damage is reported.
//!
//! Only blobs a fetch index names can be re-fetched: an `http` URL serves
//! its latest version, so an older body is gone upstream. Those, and tree
//! nodes, are reported for an operator to restore from a backup.

use std::collections::BTreeSet;

use agm_core::store::Hash;
use agm_fetch::Engine;
use agm_src_http::Fetcher;

use crate::Error;
use crate::dir::Online;
use crate::sync::sync_url;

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
    for hash in seen {
        if !blobs.contains(&hash)? {
            report.missing.push(hash);
        }
    }
    // The repairs write: the reader's snapshot ends here.
    drop(blobs);
    let damaged: BTreeSet<Hash> = report
        .corrupt
        .iter()
        .chain(&report.missing)
        .copied()
        .collect();
    for hash in damaged {
        match refetch(online, engine, hash)? {
            Ok(()) => report.repaired.push(hash),
            Err(problem) => report.problems.push(problem),
        }
    }
    Ok(report)
}

/// Fetch `hash` again from a URL whose fetch index names it: `Ok(())` when
/// one served it intact, the problem otherwise.
fn refetch(
    online: &Online,
    engine: &Engine<impl Fetcher>,
    hash: Hash,
) -> Result<Result<(), String>, Error> {
    let mut tried = Vec::new();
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
                Err(error) => tried.push(format!("{url}: {error}")),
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

    #[test]
    fn a_sound_store_verifies_without_fetching() {
        let (_dir, online) = online("sound");
        fetched(&online, &body(0));
        let (report, asked) = verify_serving(&online, Vec::new());
        assert!(report.ok(), "{report:?}");
        assert!(report.blobs >= 3, "a body, a node and a root: {report:?}");
        assert_eq!(asked, 0);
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
