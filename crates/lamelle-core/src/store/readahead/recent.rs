//! Where a read sits among the last ones of its file.

use std::{
    collections::{BTreeMap, VecDeque, btree_map::Entry},
    ops::Range,
};

use super::NEAR;

/// The last reads of a file.
#[derive(Default)]
pub(super) struct Recent {
    /// (start, end), in arrival order.
    pub(super) order: VecDeque<(u64, u64)>,
    /// Their starts and ends, sorted (offset -> how many reads).
    pub(super) starts: BTreeMap<u64, u32>,
    pub(super) ends: BTreeMap<u64, u32>,
}

/// Where a read sits among the last ones of its file.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Neighbours {
    /// It starts within `NEAR` of the end of one, on either side: a scan continuing.
    pub(super) near_end: bool,
    /// One ends within `NEAR` below its start: a scan moving up the file.
    pub(super) below: bool,
    /// One starts within `NEAR` above its end: a scan moving down the file.
    pub(super) above: bool,
}

fn add(m: &mut BTreeMap<u64, u32>, k: u64) {
    *m.entry(k).or_default() += 1;
}

fn remove(m: &mut BTreeMap<u64, u32>, k: u64) {
    if let Entry::Occupied(mut e) = m.entry(k) {
        *e.get_mut() -= 1;
        if *e.get() == 0 {
            e.remove();
        }
    }
}

impl Recent {
    /// Records the read `r`, keeping the last `history` ones; where it sits among those before
    /// it.
    pub(super) fn record(&mut self, r: &Range<u64>, history: usize) -> Neighbours {
        let near_end = r.start.saturating_sub(NEAR)..=r.start.saturating_add(NEAR);
        let n = Neighbours {
            near_end: self.ends.range(near_end).next().is_some(),
            below: self
                .ends
                .range(r.start.saturating_sub(NEAR)..=r.start)
                .next()
                .is_some(),
            above: self
                .starts
                .range(r.end..=r.end.saturating_add(NEAR))
                .next()
                .is_some(),
        };
        if self.order.len() >= history
            && let Some((s, e)) = self.order.pop_front()
        {
            remove(&mut self.starts, s);
            remove(&mut self.ends, e);
        }
        self.order.push_back((r.start, r.end));
        add(&mut self.starts, r.start);
        add(&mut self.ends, r.end);
        n
    }
}
