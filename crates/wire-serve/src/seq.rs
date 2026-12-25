//! Where a Delta's `seq` comes from.
//!
//! `seq` is a monotone per-workspace batch counter (§4.7), allocated inside the
//! write flock at the instant the frame is assembled. The flock serializes both
//! producers — the write path and the registry's external-change detector —
//! so one lock means one allocator and one chain; allocating outside it can
//! duplicate a `seq` or break the `root_before`/`root_after` chain, forcing
//! subscribers into a full resync.
//!
//! `None` is the in-process caller ([`crate::guard::Origin::InProcess`]): no
//! ring, no subscribers, `seq` stays `0`.

use wire::{DeltaFile, DeltaFrame, Root};

/// Publish a prepared frame under the write lock after releasing the memo.
pub type Publish<'a> = Box<dyn FnOnce(&DeltaFrame) + 'a>;

/// Allocates the `seq` for one Delta, called under the workspace write flock.
///
/// An implementor that holds a ring records the committed frame under the same
/// lock ([`Self::committed`]), atomically with respect to the other producer.
/// The roots and files are passed so it can record the frame it is numbering,
/// not merely count.
pub trait SeqSink: std::fmt::Debug {
    /// The `seq` this Delta carries. Monotone within one epoch.
    fn allocate(&self, root_before: &Root, root_after: &Root, files: &[DeltaFile]) -> u64;

    /// The files the caller is about to write, with their bytes on disk, before
    /// the head is settled and before any rename. An implementor that numbers an
    /// outside change of one of them and mints its frame later takes that
    /// file's bytes from here: by then the commit has replaced them.
    fn overwriting(&self, _files: std::collections::BTreeMap<String, Vec<u8>>) {}

    /// The committed frame, offered while the caller's write flock is still
    /// held — after every fallible post-commit step, so an offer means the
    /// write path answers this frame to its caller.
    ///
    /// An implementor that holds a ring advances it HERE, not after the
    /// choke-point returns; one that also holds the watcher baseline moves it
    /// onto the frame's `root_after` in the same act, so a detect cycle
    /// taking the flock next finds disk equal to the baseline and classifies
    /// a later external edit against the committed world. Recording after the
    /// flock drops re-opens the detector double-emission window: a cycle in
    /// the gap re-tells the same change as an actor-absent external frame.
    fn committed(&self, frame: &DeltaFrame);

    /// Capture any overlay evidence needed for publication while the door
    /// owns the memo. The returned publisher runs after the guard drops.
    fn prepare_commit(&self, _memo: &mut fs::DomainCache) -> Publish<'_> {
        Box::new(|frame| self.committed(frame))
    }
}

/// The allocation call, with the in-process default folded in (`None` ⇒ `0`).
///
/// `_flock` is never read: a `&fs::WriteLock` exists only while the flock is
/// held, so allocation drifting outside the critical section is a compile
/// error. It witnesses that a lock is held, not that it is this workspace's.
pub(crate) fn allocate(
    sink: Option<&dyn SeqSink>,
    _flock: &fs::WriteLock,
    root_before: &Root,
    root_after: &Root,
    files: &[DeltaFile],
) -> u64 {
    sink.map_or(0, |s| s.allocate(root_before, root_after, files))
}

/// The committed-frame offer ([`SeqSink::prepare_commit`]'s publisher), with
/// the in-process default folded in (`None` ⇒ nothing to record).
///
/// `_flock` is never read: it witnesses that the caller still holds the write
/// flock, so the offer drifting outside the critical section is a compile
/// error — that drift IS the detector window.
pub(crate) fn publish(prepared: Option<Publish<'_>>, _flock: &fs::WriteLock, frame: &DeltaFrame) {
    if let Some(publish) = prepared {
        publish(frame);
    }
}
