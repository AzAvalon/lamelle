//! A long GET sent as several shorter ones at once. An object store gives one connection a
//! fraction of what a machine can receive: while few bytes are on their way, a long range
//! arrives sooner over several connections.
//!
//! Bounded: every part past the first takes a request slot that is free now (none waits) and
//! leaves a quarter of the slots free for the reads to come, and nothing is cut while other
//! requests already keep the link busy.

use std::{
    ops::Range,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::{
    core::cursor::wide,
    store::{
        backend::WHOLE,
        limiter::{Limiter, Slot},
        state::Inner,
        sync::Semaphore,
    },
};

/// The least bytes of a part: below, the reply takes less time than its first byte.
const PART_BYTES: u64 = 2 << 20;
/// The longest range sent whole: the pieces of a long metadata read and of readahead, which
/// are parts already.
const WHOLE_BYTES: u64 = 4 << 20;
/// The longest range sent as parts (they are received into one buffer).
const MOST_BYTES: u64 = 32 << 20;
/// Bytes on their way from which nothing is cut.
const BUSY_BYTES: u64 = 16 << 20;

/// The request slots a back-end may take besides those of the requests it is asked: the
/// store's, and its own when back-ends have a cap.
pub(super) struct FreeSlots {
    /// Held weakly: a request's task does not keep the store alive.
    store: Weak<Inner>,
    /// The back-end's own request slots, set once it is made.
    own: OnceLock<Option<Arc<Semaphore>>>,
}

impl FreeSlots {
    pub(super) fn new(store: Weak<Inner>) -> FreeSlots {
        FreeSlots {
            store,
            own: OnceLock::new(),
        }
    }

    /// The back-end's own request slots (`Limiter::backend_slots`).
    pub(super) fn set_own(&self, slots: Option<Arc<Semaphore>>) {
        let _ = self.own.set(slots);
    }

    /// A request slot, when the store is still there and one is free and wanted by nobody.
    pub(super) fn take(&self) -> Option<(Arc<Inner>, Slot)> {
        self.of(Limiter::try_slot)
    }

    /// [`FreeSlots::take`] for a part of a long request: a quarter of the slots stay free.
    fn take_part(&self) -> Option<(Arc<Inner>, Slot)> {
        self.of(Limiter::try_part)
    }

    fn of(
        &self,
        ask: impl FnOnce(&Limiter, Option<&Arc<Semaphore>>) -> Option<Slot>,
    ) -> Option<(Arc<Inner>, Slot)> {
        let store = self.store.upgrade()?;
        let own = self.own.get().cloned().flatten();
        let slot = ask(&store.limiter, own.as_ref())?;
        Some((store, slot))
    }
}

/// The bytes on their way to one store: asked for, and not all there yet.
#[derive(Default)]
pub(super) struct OnTheWay(AtomicU64);

impl OnTheWay {
    /// Counts `bytes` until the guard is dropped.
    pub(super) fn add(self: &Arc<Self>, bytes: u64) -> Counted {
        self.0.fetch_add(bytes, Ordering::Relaxed);
        Counted {
            all: Arc::clone(self),
            bytes,
        }
    }

    pub(super) fn bytes(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Bytes counted in [`OnTheWay`].
pub(super) struct Counted {
    all: Arc<OnTheWay>,
    bytes: u64,
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.all.0.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// The parts of `r`, consecutive, with the slots of all but the first; `None` when it is sent
/// whole: too short, too long, no slot to spare, or the link busy (`on_the_way`,
/// without `r`). A reply cut into blocks of `block` bytes is cut between two of them.
pub(super) fn parts(
    r: &Range<u64>,
    block: usize,
    on_the_way: &OnTheWay,
    free: &FreeSlots,
) -> Option<(Vec<Range<u64>>, Vec<Slot>)> {
    let len = r.end.checked_sub(r.start)?;
    if len <= WHOLE_BYTES || len > MOST_BYTES || on_the_way.bytes() >= BUSY_BYTES {
        return None;
    }
    let grain = if block == WHOLE { 1 } else { wide(block) };
    if grain > len / 2 {
        return None;
    }
    let mut slots = Vec::new();
    while wide(slots.len()) + 1 < len / PART_BYTES.max(grain)
        && let Some(slot) = free.take_part()
    {
        slots.push(slot);
    }
    let step = len.div_ceil(wide(slots.len()) + 1).next_multiple_of(grain);
    // a short end goes with the part before it
    let n = (len / step + u64::from(len % step >= PART_BYTES / 2)).max(1);
    let parts: Vec<_> = (0..n)
        .map(|k| {
            let end = if k + 1 == n { len } else { (k + 1) * step };
            r.start + k * step..r.start + end
        })
        .collect();
    if parts.len() < 2 {
        return None;
    }
    slots.truncate(parts.len() - 1);
    for (store, _) in &slots {
        // one more request; its bytes are counted with the whole range
        store.limiter.count(0);
    }
    Some((parts, slots.into_iter().map(|(_, slot)| slot).collect()))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::{
        core::limits::Limits,
        store::{Store, StoreOptions, mem::Inline},
    };

    const MIB: u64 = 1 << 20;

    /// The parts cover the range, in order, without a gap, each of whole blocks but the last;
    /// as many as the slots to spare allow (a quarter stay free), one for each 2 MiB at most.
    /// Each part past the first is one more request and holds one slot.
    #[rstest]
    #[case::too_short(4 * MIB, WHOLE, 64, 0, None)]
    #[case::two(4 * MIB + 1, WHOLE, 64, 0, Some(2))]
    #[case::uneven(7 * MIB + 3, WHOLE, 64, 0, Some(3))]
    #[case::four(8 * MIB, WHOLE, 64, 0, Some(4))]
    #[case::longest(32 * MIB, WHOLE, 64, 0, Some(16))]
    #[case::too_long(32 * MIB + 1, WHOLE, 64, 0, None)]
    #[case::four_slots(8 * MIB, WHOLE, 4, 0, Some(4))]
    #[case::three_slots(8 * MIB, WHOLE, 3, 0, Some(3))]
    #[case::two_slots(8 * MIB, WHOLE, 2, 0, Some(2))]
    #[case::one_slot(8 * MIB, WHOLE, 1, 0, None)]
    #[case::nearly_busy(8 * MIB, WHOLE, 64, 16 * MIB - 1, Some(4))]
    #[case::busy(8 * MIB, WHOLE, 64, 16 * MIB, None)]
    #[case::blocks(8 * MIB, 1 << 20, 64, 0, Some(4))]
    #[case::blocks_do_not_divide_it(8 * MIB, 1 << 20, 3, 0, Some(3))]
    #[case::last_block_short(6 * MIB + 5, 1 << 20, 64, 0, Some(2))]
    #[case::long_blocks(12 * MIB, 4 << 20, 64, 0, Some(3))]
    #[case::one_block(8 * MIB, 8 << 20, 64, 0, None)]
    fn a_range_is_cut_within_the_slots_to_spare(
        #[case] len: u64,
        #[case] block: usize,
        #[case] slots: usize,
        #[case] busy: u64,
        #[case] want: Option<usize>,
    ) {
        let opts = StoreOptions::default().max_requests(slots);
        let store = Store::new(opts, Limits::default(), Arc::new(Inline)).unwrap();
        let free = FreeSlots::new(store.downgrade());
        let on_the_way = Arc::new(OnTheWay::default());
        let _others = on_the_way.add(busy);
        let r = 1000..1000 + len;
        let got = parts(&r, block, &on_the_way, &free);
        assert_eq!(got.as_ref().map(|(p, _)| p.len()), want);
        let Some((parts, held)) = got else {
            assert_eq!(store.stats().requests, 0);
            return;
        };
        assert_eq!(held.len(), parts.len() - 1);
        assert_eq!(store.stats().requests, wide(held.len()));
        assert_eq!(
            (parts[0].start, parts[parts.len() - 1].end),
            (r.start, r.end)
        );
        assert!(parts.windows(2).all(|w| w[0].end == w[1].start));
        if block != WHOLE {
            assert!(
                parts
                    .iter()
                    .all(|p| (p.start - r.start).is_multiple_of(wide(block)))
            );
        }
    }

    /// Without a free slot, or once the store is gone, the range is sent whole. The bytes on
    /// their way are uncounted when their request ends.
    #[test]
    fn nothing_is_cut_without_a_slot_or_a_store() {
        let opts = StoreOptions::default().max_requests(2);
        let store = Store::new(opts, Limits::default(), Arc::new(Inline)).unwrap();
        let free = FreeSlots::new(store.downgrade());
        let on_the_way = Arc::new(OnTheWay::default());
        let one = free.take().unwrap();
        assert!(parts(&(0..8 * MIB), WHOLE, &on_the_way, &free).is_none());
        drop(one);
        drop(on_the_way.add(BUSY_BYTES));
        assert!(parts(&(0..8 * MIB), WHOLE, &on_the_way, &free).is_some());
        drop(store);
        assert!(parts(&(0..8 * MIB), WHOLE, &on_the_way, &free).is_none());
    }
}
