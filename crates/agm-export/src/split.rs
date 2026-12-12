//! Splitting one export into volumes of a given size (protocol §5.3).
//!
//! Transitions are placed in the order given, each whole in one volume
//! where it fits: in the last volume when there is room, else in a new
//! one. A transition bigger than a volume has its payload files moved
//! into carry transitions, one volume each, and is itself placed with
//! the last of them, listing them all in `needs`. The structural blobs
//! stay with the transition, so it never applies before its tree is
//! complete.
//!
//! Sizes are counted per transition, so a blob that two transitions of
//! one volume share is counted twice: a volume can come out smaller than
//! the limit, never larger.

use std::collections::BTreeSet;

use agm_core::carry::split_across_volumes;
use agm_core::store::Hash;
use agm_core::volume::Transition;

use crate::error::Error;
use crate::source::BlobSource;
use crate::write::structural_bytes;
use crate::{VolumePlan, carried};

/// The volume plans of one export: `transitions` placed into volumes of
/// at most `capacity` bytes each, or into one volume when `capacity` is 0
/// (protocol §5.3). The transitions are taken by value: they move into the
/// plans, so the file lists are held once (check C5).
///
/// Every plan shares `bundle` and `created`; `structural` is the set of
/// leaves the source declares structural, and each plan gets the part its
/// own transitions reach.
///
/// # Errors
/// Returns [`Error::StructuralTooBig`] when a transition's structural data
/// alone does not fit in a volume, [`Error::Carry`] when one payload file
/// is bigger than a volume, and an error if the source cannot be read.
pub fn plan_volumes(
    source: &dyn BlobSource,
    bundle: &str,
    created: &str,
    transitions: Vec<Transition>,
    structural: &BTreeSet<Hash>,
    capacity: u64,
) -> Result<Vec<VolumePlan>, Error> {
    // The transitions move into the volumes they are placed in, so a plan
    // never holds a second copy of its file lists (check C5).
    let volumes = if capacity == 0 {
        vec![transitions]
    } else {
        let mut packing = Packing {
            capacity,
            volumes: Vec::new(),
        };
        for transition in transitions {
            packing.place(source, bundle, transition, structural)?;
        }
        packing.volumes.into_iter().map(|(list, _)| list).collect()
    };
    let count = u32::try_from(volumes.len()).map_err(|_| Error::BadVolumeNumber {
        volume: u32::MAX,
        volumes: u32::MAX,
    })?;
    let mut plans = Vec::with_capacity(volumes.len());
    for (index, transitions) in (1..=count).zip(volumes) {
        let declared = reached(source, &transitions, structural)?;
        plans.push(VolumePlan {
            bundle: bundle.to_string(),
            volume: index,
            volumes: count,
            created: created.to_string(),
            transitions,
            structural: declared,
            trust: Vec::new(),
        });
    }
    Ok(plans)
}

/// Volumes being filled: each with its transitions and the bytes counted.
struct Packing {
    capacity: u64,
    volumes: Vec<(Vec<Transition>, u64)>,
}

impl Packing {
    /// Place one transition, split into carries when it is too big.
    fn place(
        &mut self,
        source: &dyn BlobSource,
        bundle: &str,
        transition: Transition,
        declared: &BTreeSet<Hash>,
    ) -> Result<(), Error> {
        let meta = structural_bytes(source, &transition, declared)?;
        let bytes = meta.saturating_add(payload_bytes(&transition));
        if bytes <= self.capacity {
            self.add(transition, bytes);
            return Ok(());
        }
        if meta > self.capacity {
            return Err(Error::StructuralTooBig {
                repository: transition.repository.clone(),
                bytes: meta,
                limit: self.capacity,
            });
        }
        // Every carry has the same bases and keep, so one probe sizes the
        // structural blobs each of them brings.
        let probe = Transition {
            repository: transition.repository.clone(),
            bases: vec![Some(transition.result)],
            result: transition.result,
            keep: transition.keep.clone(),
            needs: Vec::new(),
            files: Vec::new(),
        };
        let carry_meta = structural_bytes(source, &probe, declared)?;
        let room = self.capacity.saturating_sub(carry_meta);
        let split = split_across_volumes(transition, room).map_err(Error::Carry)?;
        let first = u32::try_from(self.volumes.len() + 1).map_err(|_| Error::BadVolumeNumber {
            volume: u32::MAX,
            volumes: u32::MAX,
        })?;
        let needs = split.needs(bundle, first).map_err(Error::Carry)?;
        let carries = split.carries;
        for carry in carries {
            let bytes = carry_meta.saturating_add(payload_bytes(&carry));
            self.volumes.push((vec![carry], bytes));
        }
        let mut main = split.main;
        main.needs = needs;
        self.add(main, meta);
        Ok(())
    }

    /// Add a transition of `bytes` to the last volume when it has room,
    /// else to a new one.
    fn add(&mut self, transition: Transition, bytes: u64) {
        if let Some((list, used)) = self.volumes.last_mut()
            && used.saturating_add(bytes) <= self.capacity
        {
            list.push(transition);
            *used += bytes;
            return;
        }
        self.volumes.push((vec![transition], bytes));
    }
}

/// The payload bytes of a transition.
fn payload_bytes(transition: &Transition) -> u64 {
    transition
        .files
        .iter()
        .fold(0u64, |sum, file| sum.saturating_add(file.size))
}

/// The declared structural leaves that the kept roots of `transitions`
/// reach.
fn reached(
    source: &dyn BlobSource,
    transitions: &[Transition],
    declared: &BTreeSet<Hash>,
) -> Result<BTreeSet<Hash>, Error> {
    if declared.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut out = BTreeSet::new();
    let roots: BTreeSet<Hash> = transitions
        .iter()
        .flat_map(|transition| transition.keep.iter().copied())
        .collect();
    for root in roots {
        let reachable = carried::reachable(source, root)?;
        out.extend(declared.intersection(&reachable).copied());
    }
    Ok(out)
}
