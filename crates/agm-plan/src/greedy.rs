//! The budget loop of DESIGN §6.2 over sets of items, for an ecosystem
//! whose closures are computed elsewhere (`PyPI`, H10): each candidate
//! is a score and the items its closure needs, each item a size, counted
//! once however many candidates share it.
//!
//! The loop takes, among the candidates that still fit, the best score
//! per marginal cost, the cost being the size of its items not selected
//! yet; a candidate is taken whole or not at all. Ties go to the higher
//! score, then to the earlier candidate, its rank. A candidate is looked
//! at again whenever a take lowers its cost; one that did not fit never
//! fits later, since a take lowers another's cost by at most what it
//! takes from the room.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

/// One candidate: a score and the items it needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// Its score, such as its downloads plus one.
    pub score: u64,
    /// The items its closure needs, as indexes into the sizes; repeats
    /// count once.
    pub items: Vec<u32>,
}

/// What the loop chose.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Chosen {
    /// The candidates taken, by index, in the order taken.
    pub taken: Vec<usize>,
    /// The candidates that did not fit, by index, sorted.
    pub cut: Vec<usize>,
    /// The size of every item selected in the end, mandatory ones
    /// included.
    pub bytes: u64,
}

/// A candidate in the heap, with the cost it had when pushed.
#[derive(PartialEq, Eq)]
struct Entry {
    score: u64,
    cost: u64,
    index: usize,
}

impl Ord for Entry {
    /// The better candidate is the greater: a higher score per cost (a
    /// cost of zero is the best), then a higher score, then an earlier
    /// index.
    fn cmp(&self, other: &Self) -> Ordering {
        let ratio = match (self.cost, other.cost) {
            (0, 0) => Ordering::Equal,
            (0, _) => Ordering::Greater,
            (_, 0) => Ordering::Less,
            (left, right) => (u128::from(self.score) * u128::from(right))
                .cmp(&(u128::from(other.score) * u128::from(left))),
        };
        ratio
            .then(self.score.cmp(&other.score))
            .then(other.index.cmp(&self.index))
    }
}

impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Run the loop over `candidates`, items sized by `sizes`, the items
/// `mandatory` selected first; `budget` bounds the size of every item
/// selected, mandatory ones included, and `None` takes every candidate.
///
/// # Panics
/// When an item index is not below `sizes.len()`.
#[must_use]
pub fn greedy(
    sizes: &[u64],
    mandatory: &[u32],
    candidates: &[Candidate],
    budget: Option<u64>,
) -> Chosen {
    let mut selected = vec![false; sizes.len()];
    let mut bytes = 0u64;
    for &item in mandatory {
        if !std::mem::replace(&mut selected[item as usize], true) {
            bytes = bytes.saturating_add(sizes[item as usize]);
        }
    }
    // Each candidate's items, each once, and which candidates hold an item.
    let mut items: Vec<Vec<u32>> = Vec::with_capacity(candidates.len());
    let mut holders: Vec<Vec<usize>> = vec![Vec::new(); sizes.len()];
    let mut cost = Vec::with_capacity(candidates.len());
    for (index, candidate) in candidates.iter().enumerate() {
        let mut own = candidate.items.clone();
        own.sort_unstable();
        own.dedup();
        let mut sum = 0u64;
        for &item in &own {
            holders[item as usize].push(index);
            if !selected[item as usize] {
                sum = sum.saturating_add(sizes[item as usize]);
            }
        }
        items.push(own);
        cost.push(sum);
    }
    let mut heap: BinaryHeap<Entry> = (0..candidates.len())
        .map(|index| Entry {
            score: candidates[index].score,
            cost: cost[index],
            index,
        })
        .collect();
    let mut taken = vec![false; candidates.len()];
    let mut order = Vec::new();
    while let Some(entry) = heap.pop() {
        if taken[entry.index] || entry.cost != cost[entry.index] {
            continue;
        }
        let room = budget.map_or(u64::MAX, |budget| budget.saturating_sub(bytes));
        if entry.cost > room {
            // Cut: no later take makes it fit.
            continue;
        }
        taken[entry.index] = true;
        order.push(entry.index);
        bytes = bytes.saturating_add(entry.cost);
        let mut touched = Vec::new();
        for &item in &items[entry.index] {
            if std::mem::replace(&mut selected[item as usize], true) {
                continue;
            }
            for &holder in &holders[item as usize] {
                if !taken[holder] {
                    cost[holder] -= sizes[item as usize];
                    touched.push(holder);
                }
            }
        }
        touched.sort_unstable();
        touched.dedup();
        for holder in touched {
            heap.push(Entry {
                score: candidates[holder].score,
                cost: cost[holder],
                index: holder,
            });
        }
    }
    Chosen {
        cut: (0..candidates.len())
            .filter(|index| !taken[*index])
            .collect(),
        taken: order,
        bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(score: u64, items: &[u32]) -> Candidate {
        Candidate {
            score,
            items: items.to_vec(),
        }
    }

    #[test]
    fn shared_items_count_once_and_lower_the_others_cost() {
        // 0 and 1 share item 0 (size 10); 2 is alone and dear.
        let sizes = [10, 1, 1, 30];
        let candidates = [
            candidate(100, &[0, 1]),
            candidate(90, &[0, 2, 2]),
            candidate(50, &[3]),
        ];
        let chosen = greedy(&sizes, &[], &candidates, Some(12));
        assert_eq!(chosen.taken, [0, 1]);
        assert_eq!(chosen.cut, [2]);
        assert_eq!(chosen.bytes, 12);
        // Without a budget, every candidate, best ratio first.
        let all = greedy(&sizes, &[], &candidates, None);
        assert_eq!(all.taken, [0, 1, 2]);
        assert_eq!(all.bytes, 42);
    }

    #[test]
    fn mandatory_items_count_and_are_free() {
        let sizes = [10, 5];
        let candidates = [candidate(1, &[0]), candidate(1000, &[1])];
        // Item 0 is mandatory: candidate 0 costs nothing and comes first.
        let chosen = greedy(&sizes, &[0], &candidates, Some(12));
        assert_eq!(chosen.taken, [0]);
        assert_eq!(chosen.cut, [1]);
        assert_eq!(chosen.bytes, 10);
        // Mandatory items past the budget: only free candidates, the
        // higher score first.
        let over = greedy(&sizes, &[0, 1], &candidates, Some(3));
        assert_eq!(over.taken, [1, 0]);
        assert_eq!(over.bytes, 15);
    }

    #[test]
    fn a_candidate_that_does_not_fit_is_cut_and_the_next_one_tried() {
        let sizes = [5, 18, 2];
        let candidates = [
            candidate(1000, &[0]),
            candidate(10, &[1, 2]),
            candidate(9, &[1]),
        ];
        // 1 costs 20 and 2 costs 18, the same ratio: the higher score
        // first, after which 2 is free.
        let chosen = greedy(&sizes, &[], &candidates, Some(25));
        assert_eq!(chosen.taken, [0, 1, 2]);
        assert_eq!(chosen.bytes, 25);
        // 18 left after 0: 1 does not fit, 2 does, and then 1 still costs
        // more than is left.
        let chosen = greedy(&sizes, &[], &candidates, Some(23));
        assert_eq!(chosen.taken, [0, 2]);
        assert_eq!(chosen.cut, [1]);
        assert_eq!(chosen.bytes, 23);
    }

    #[test]
    fn ties_go_to_the_earlier_rank() {
        let sizes = [4, 4];
        let candidates = [candidate(8, &[0]), candidate(8, &[1])];
        assert_eq!(greedy(&sizes, &[], &candidates, Some(4)).taken, [0]);
    }

    /// The loop against a plain one that recomputes every cost each round.
    #[test]
    fn it_agrees_with_the_plain_loop_on_random_cases() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        for _ in 0..500 {
            let sizes: Vec<u64> = (0..=next(12)).map(|_| next(20)).collect();
            let count = u32::try_from(sizes.len()).unwrap();
            let candidates: Vec<Candidate> = (0..next(8))
                .map(|_| Candidate {
                    score: next(50) + 1,
                    items: (0..next(5))
                        .map(|_| u32::try_from(next(u64::from(count))).unwrap())
                        .collect(),
                })
                .collect();
            let mandatory: Vec<u32> = (0..next(3))
                .map(|_| u32::try_from(next(u64::from(count))).unwrap())
                .collect();
            let budget = (next(4) != 0).then(|| next(120));
            assert_eq!(
                greedy(&sizes, &mandatory, &candidates, budget),
                plain(&sizes, &mandatory, &candidates, budget),
                "{sizes:?} {mandatory:?} {candidates:?} {budget:?}"
            );
        }
    }

    fn plain(
        sizes: &[u64],
        mandatory: &[u32],
        candidates: &[Candidate],
        budget: Option<u64>,
    ) -> Chosen {
        let mut selected = vec![false; sizes.len()];
        for &item in mandatory {
            selected[item as usize] = true;
        }
        let used = |selected: &[bool]| -> u64 {
            selected
                .iter()
                .zip(sizes)
                .filter(|(on, _)| **on)
                .map(|(_, size)| size)
                .sum()
        };
        let cost = |selected: &[bool], index: usize| -> u64 {
            let mut items = candidates[index].items.clone();
            items.sort_unstable();
            items.dedup();
            items
                .iter()
                .filter(|item| !selected[**item as usize])
                .map(|item| sizes[*item as usize])
                .sum()
        };
        let mut taken = vec![false; candidates.len()];
        let mut order = Vec::new();
        loop {
            let room = budget.map_or(u64::MAX, |budget| budget.saturating_sub(used(&selected)));
            let best = (0..candidates.len())
                .filter(|index| !taken[*index] && cost(&selected, *index) <= room)
                .map(|index| Entry {
                    score: candidates[index].score,
                    cost: cost(&selected, index),
                    index,
                })
                .max();
            let Some(best) = best else { break };
            taken[best.index] = true;
            order.push(best.index);
            for item in &candidates[best.index].items {
                selected[*item as usize] = true;
            }
        }
        Chosen {
            cut: (0..candidates.len())
                .filter(|index| !taken[*index])
                .collect(),
            taken: order,
            bytes: used(&selected),
        }
    }
}
