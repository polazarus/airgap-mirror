//! Recovery with a have list (protocol §4.4, §4.5; I14).
//!
//! A site whose state the history no longer holds, or whose store was
//! changed by hand, sends its report with a `recovery` entry and the
//! repository's `have.sha256`. The list is refused when:
//!
//! 1. it is malformed, unsorted, or does not match the report's summary;
//! 2. it holds a hash the repository's global knowledge does not account
//!    for: the trees of its roots, in its history and among its retired
//!    snapshots (kept for `metadata_retention`), which name every root,
//!    node and leaf a site of it can hold;
//! 3. a root of `keep` is not a root of the repository, or not in the list.
//!
//! Otherwise the catch-up goes from nothing to the latest snapshot and
//! carries what the list lacks ([`agm_export::carried_files_beside`]); its
//! `keep` lets the site's GC remove the rest. Nothing of the list is kept.

use std::collections::BTreeSet;

use agm_core::have::Have;
use agm_core::report::Recovery;
use agm_core::store::Hash;

use crate::Error;
use crate::dir::Online;

/// The largest `have.sha256` read: the header, the digest and 16 million
/// hashes, more than a full cargo mirror's blobs.
pub const MAX_HAVE: u64 = 16 + 32 + (16 << 20) * 32;

/// The blobs `have` lists, once checked against `recovery` and the
/// repository's knowledge; or why it is refused.
///
/// # Errors
/// Returns an error when the history, the retired list or the store
/// cannot be read.
pub fn check(
    online: &Online,
    recovery: &Recovery,
    have: &[u8],
) -> Result<Result<BTreeSet<Hash>, String>, Error> {
    let id = &recovery.repository;
    let refuse = |what: String| Ok(Err(format!("{id}: the have list {what}")));
    let list = match Have::from_bytes(have) {
        Ok(list) => list,
        Err(error) => return refuse(format!("is malformed: {error}")),
    };
    if list.hashes.len() as u64 != recovery.have.count || Hash::of(have) != recovery.have.digest {
        return refuse("is not the one the report describes".to_string());
    }
    let listed: BTreeSet<Hash> = list.hashes.into_iter().collect();
    let roots = roots_of(online, id)?;
    for root in &recovery.keep {
        if !roots.contains(root) {
            return refuse(format!("keeps {root}, which is not a root of {id}"));
        }
        if !listed.contains(root) {
            return refuse(format!("keeps {root} but does not list it"));
        }
    }
    // The site's own roots first: they reach most of what it holds.
    let mut order: Vec<Hash> = recovery.keep.clone();
    order.extend(
        roots
            .iter()
            .rev()
            .filter(|root| !recovery.keep.contains(root)),
    );
    let mut unknown = listed.clone();
    let source = online.store.reader()?;
    agm_export::account(&source, &order, &mut unknown)
        .map_err(|error| Error::Export(format!("{id}: {error}")))?;
    if let Some(hash) = unknown.first() {
        return refuse(format!(
            "holds {} hashes no snapshot of {id} accounts for, {hash} first: corruption, \
             or a site that is not what it says",
            unknown.len()
        ));
    }
    Ok(Ok(listed))
}

/// Every root of `id` the online side knows: in its history, then among
/// its retired snapshots, oldest first.
fn roots_of(online: &Online, id: &str) -> Result<Vec<Hash>, Error> {
    let mut roots: Vec<(u64, Hash)> = online
        .retired()?
        .snapshots
        .into_iter()
        .filter(|snapshot| snapshot.repository == id)
        .map(|snapshot| (snapshot.seq, snapshot.root))
        .collect();
    if let Some(history) = online.store.snapshots(id)? {
        roots.extend(
            history
                .snapshots
                .iter()
                .map(|snapshot| (snapshot.seq, snapshot.root)),
        );
    }
    roots.sort_unstable();
    roots.dedup();
    Ok(roots.into_iter().map(|(_, root)| root).collect())
}
