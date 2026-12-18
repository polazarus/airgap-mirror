//! A bounded cache of tree nodes, validated and read in place (DESIGN §5.3, protocol §12).
//!
//! Nodes are named by their hash and never change, so the cache needs no
//! invalidation: a new snapshot simply reaches other hashes, and what it
//! shares with the old one stays hot across a view swap.
//!
//! Eviction is by two generations, an approximation of least recently used
//! with constant-time operations and no dependency: new and recently used
//! nodes live in the hot generation; when it reaches half the budget it
//! becomes the cold one and the previous cold generation is dropped. A hit
//! in the cold generation moves the node back to the hot one, so a node in
//! steady use is never evicted.
#![allow(
    clippy::disallowed_types,
    reason = "a lookup cache, never iterated into an output: its order is never seen"
)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use agm_core::store::Hash;
use agm_core::tree::NodeView;

/// The default budget: 256 MiB of nodes. Nodes are kept encoded and read
/// in place ([`NodeView`], R38), so a node costs its encoded size and 4
/// bytes an entry, and only a site with that much tree fills the cache.
///
/// The hot generation holds half the budget, so the budget must be about
/// twice the tree a server walks: at a million index-like files the tree
/// is 54 MiB encoded, in 1,012 nodes of up to 57 KB, and with 64 MiB every
/// warm lookup missed and decoded a 57 KB node again (182.6 µs, against
/// 4.2 µs with 128 MiB and 3.5 µs with 256; R36, DESIGN §11.3).
pub const DEFAULT_BUDGET: usize = 256 * 1024 * 1024;

/// Tree nodes by hash, shared by every view of a server.
pub struct NodeCache {
    budget: usize,
    generations: Mutex<Generations>,
    hits: AtomicU64,
    misses: AtomicU64,
}

#[derive(Default)]
struct Generations {
    hot: HashMap<Hash, (Arc<NodeView>, usize)>,
    hot_bytes: usize,
    cold: HashMap<Hash, (Arc<NodeView>, usize)>,
    cold_bytes: usize,
}

impl Generations {
    fn insert(&mut self, half: usize, hash: Hash, node: Arc<NodeView>, bytes: usize) {
        if self.hot_bytes + bytes > half && !self.hot.is_empty() {
            self.cold = std::mem::take(&mut self.hot);
            self.cold_bytes = std::mem::take(&mut self.hot_bytes);
        }
        if self.hot.insert(hash, (node, bytes)).is_none() {
            self.hot_bytes += bytes;
        }
    }
}

/// How the cache has been used, for tests and metrics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stats {
    /// Lookups answered from the cache.
    pub hits: u64,
    /// Lookups that read and validated the node from the store.
    pub misses: u64,
    /// The memory of the nodes held now: their encoded bytes and offsets.
    pub bytes: usize,
    /// The nodes held now.
    pub nodes: usize,
}

impl NodeCache {
    /// A cache holding about `budget` bytes of encoded nodes. A budget of
    /// zero keeps only the last node.
    #[must_use]
    pub fn new(budget: usize) -> Self {
        Self {
            budget,
            generations: Mutex::new(Generations::default()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// The node `hash`, if it is cached: a hit in the cold generation moves
    /// it back to the hot one.
    pub fn get(&self, hash: &Hash) -> Option<Arc<NodeView>> {
        let mut generations = self.lock();
        if let Some((node, _)) = generations.hot.get(hash) {
            let node = Arc::clone(node);
            drop(generations);
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Some(node);
        }
        if let Some((node, bytes)) = generations.cold.remove(hash) {
            generations.cold_bytes -= bytes;
            generations.insert(self.budget / 2, *hash, Arc::clone(&node), bytes);
            drop(generations);
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Some(node);
        }
        drop(generations);
        self.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Keep `node`, which takes `bytes` of memory ([`NodeView::memory`]).
    pub fn insert(&self, hash: Hash, node: Arc<NodeView>, bytes: usize) {
        self.lock().insert(self.budget / 2, hash, node, bytes);
    }

    /// The counters and the current size.
    pub fn stats(&self) -> Stats {
        let generations = self.lock();
        Stats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            bytes: generations.hot_bytes + generations.cold_bytes,
            nodes: generations.hot.len() + generations.cold.len(),
        }
    }

    /// The generations. A panic while holding the lock leaves them
    /// consistent (every update is a single map operation and its byte
    /// count), so a poisoned lock is used as is.
    fn lock(&self) -> std::sync::MutexGuard<'_, Generations> {
        self.generations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Default for NodeCache {
    fn default() -> Self {
        Self::new(DEFAULT_BUDGET)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(n: u8) -> (Hash, Arc<NodeView>) {
        let blob = agm_core::tree::Node::Directory(Vec::new())
            .encode()
            .unwrap();
        (Hash::of(&[n]), Arc::new(NodeView::parse(blob).unwrap()))
    }

    #[test]
    fn a_node_is_decoded_once_then_hit() {
        let cache = NodeCache::new(1000);
        let (hash, decoded) = node(1);
        assert!(cache.get(&hash).is_none());
        cache.insert(hash, decoded, 10);
        assert!(cache.get(&hash).is_some());
        assert!(cache.get(&hash).is_some());
        let stats = cache.stats();
        assert_eq!((stats.hits, stats.misses), (2, 1));
        assert_eq!((stats.bytes, stats.nodes), (10, 1));
    }

    #[test]
    fn the_budget_bounds_the_cache_and_a_used_node_stays() {
        let cache = NodeCache::new(100);
        let (kept, decoded) = node(0);
        cache.insert(kept, decoded, 10);
        for n in 1..=50 {
            let (hash, decoded) = node(n);
            cache.insert(hash, decoded, 10);
            assert!(cache.get(&kept).is_some(), "node {n} evicted the used one");
            assert!(cache.stats().bytes <= 100, "{:?}", cache.stats());
        }
        // An early node not used since has gone.
        assert!(cache.get(&node(1).0).is_none());
    }
}
