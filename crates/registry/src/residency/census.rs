//! Quiescent heap census of the non-body substrate a residency host's
//! registry holds (merkle-spec §6.4): generations' slot maps, slot facts and
//! name indexes, leaf records, memos, rings and watch states. The host
//! charges the sum as its floor.
//!
//! Owners share allocations — an unchanged slot across generations, the
//! name index while no mover touched it — so every `Arc` an owner may share
//! is offered to one [`Seen`] and counted the first time only. The census's
//! own scratch (the `Seen` set and its clones) is temporary work outside what
//! it reports.

pub use model::allocation::Seen;
use std::sync::Arc;

/// An `Arc<CorpusIndex>` counted once: its allocation and the index's heap.
#[must_use]
pub fn index_bytes(index: &Arc<model::CorpusIndex>, seen: &mut Seen) -> usize {
    if seen.first(index) {
        model::allocation::arc_bytes::<model::CorpusIndex>()
            .saturating_add(index.shared_heap_bytes(seen))
    } else {
        0
    }
}
