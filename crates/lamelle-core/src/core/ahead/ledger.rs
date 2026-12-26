//! What is prepared ahead of the reads: which runs of windows may fetch their bytes, which may be
//! decoded, and what of it was for nothing.
//!
//! It is told the runs in the order they will be read, and nothing of where they are: the runs of
//! a scan somebody expects and those of a list given in advance are the same to it.

use std::collections::{BTreeMap, BTreeSet};

/// What may be prepared and never read, in percent of what is read.
const WASTE_PERCENT: u64 = 10;
/// Windows that may be decoded for nothing before the reads have paid for any.
const FREE_WINDOWS: u64 = 8;
/// Bytes that may be fetched for guesses before the reads have paid for any.
const FREE_BYTES: u64 = 4 << 20;

/// Whether the windows of a run will be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Trust {
    /// As good as asked for.
    Sure,
    /// Lost if the reads end before them.
    Guess,
    /// A guess the last reads say nothing of: it starts nothing more.
    Left,
}

/// A run some of whose windows are not read yet.
#[derive(Debug)]
struct Job {
    windows: u64,
    /// Those neither read nor passed by.
    left: u64,
    trust: Trust,
    /// What it has to fetch; `None` until it is known, and when that is nothing.
    bytes: Option<u64>,
    /// The bytes of the tiles it leaves decoded, once they are known.
    decoded: Option<u64>,
    /// It may fetch them.
    admitted: bool,
    /// It may be decoded.
    near: bool,
    /// Its chunks are in the cache.
    ready: bool,
}

/// What became of the runs since it was last asked, by number.
#[derive(Debug, Default)]
pub(crate) struct Changes {
    /// They may fetch their bytes now.
    pub(crate) admitted: Vec<u64>,
    /// They may be decoded now.
    pub(crate) near: Vec<u64>,
    /// Their windows were all read, or never will be: what is not made yet of them is of no use.
    pub(crate) done: Vec<u64>,
}

/// What the runs amount to. It is kept up to date rather than counted: every read of the slide asks,
/// from another core each time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Sums {
    /// Windows not read yet, those in the cache, and the guesses that may be decoded.
    left: u64,
    ready: u64,
    guessed_near: u64,
    /// Bytes of the tiles of the runs that may be decoded.
    decoded: u64,
    /// Bytes admitted, and those of guesses.
    held: u64,
    guessed_held: u64,
    /// The runs sure to be read that wait for the right to fetch, and those that may not be decoded
    /// yet: once no guess may, only these are looked for among hundreds.
    sure_waiting: u64,
    sure_far: u64,
}

impl Sums {
    fn add(&mut self, of: Sums) {
        self.left = self.left.saturating_add(of.left);
        self.ready = self.ready.saturating_add(of.ready);
        self.guessed_near = self.guessed_near.saturating_add(of.guessed_near);
        self.decoded = self.decoded.saturating_add(of.decoded);
        self.held = self.held.saturating_add(of.held);
        self.guessed_held = self.guessed_held.saturating_add(of.guessed_held);
        self.sure_waiting = self.sure_waiting.saturating_add(of.sure_waiting);
        self.sure_far = self.sure_far.saturating_add(of.sure_far);
    }

    fn remove(&mut self, of: Sums) {
        self.left = self.left.saturating_sub(of.left);
        self.ready = self.ready.saturating_sub(of.ready);
        self.guessed_near = self.guessed_near.saturating_sub(of.guessed_near);
        self.decoded = self.decoded.saturating_sub(of.decoded);
        self.held = self.held.saturating_sub(of.held);
        self.guessed_held = self.guessed_held.saturating_sub(of.guessed_held);
        self.sure_waiting = self.sure_waiting.saturating_sub(of.sure_waiting);
        self.sure_far = self.sure_far.saturating_sub(of.sure_far);
    }
}

#[derive(Debug, Default)]
pub(crate) struct Ledger {
    /// The runs by number, which is the order they will be read in.
    jobs: BTreeMap<u64, Job>,
    sums: Sums,
    /// The runs that wait for the right to fetch, and those that may not be decoded yet.
    waiting: BTreeSet<u64>,
    far: BTreeSet<u64>,
    next: u64,
    /// Windows read, their stored bytes, and the bytes the runs fetched, with what is around them.
    read: u64,
    read_bytes: u64,
    fetched_bytes: u64,
    /// Windows decoded and never read, and the bytes fetched for windows never read.
    wasted: u64,
    wasted_bytes: u64,
    changes: Changes,
    /// See [`Ledger::may_guess`].
    free_bytes: u64,
}

impl Ledger {
    /// Notes a window read, of `bytes` stored bytes.
    pub(super) fn read(&mut self, bytes: u64) {
        self.read = self.read.saturating_add(1);
        self.read_bytes = self.read_bytes.saturating_add(bytes);
    }

    /// Takes the next run, of `windows` windows, and returns its number.
    pub(crate) fn add(&mut self, windows: u64, trust: Trust) -> u64 {
        let id = self.next;
        self.next = self.next.wrapping_add(1);
        let job = Job {
            windows,
            left: windows,
            trust,
            bytes: None,
            decoded: None,
            admitted: false,
            near: false,
            ready: false,
        };
        self.sums.add(job.sums());
        self.far.insert(id);
        self.jobs.insert(id, job);
        id
    }

    /// Changes run `id`, if some of its windows are still to be read.
    fn change(&mut self, id: u64, change: impl FnOnce(&mut Job)) {
        if let Some(job) = self.jobs.get_mut(&id) {
            self.sums.remove(job.sums());
            change(job);
            self.sums.add(job.sums());
        }
    }

    fn forget(&mut self, id: u64) {
        if let Some(job) = self.jobs.remove(&id) {
            self.sums.remove(job.sums());
        }
        self.waiting.remove(&id);
        self.far.remove(&id);
    }

    pub(super) fn trust(&mut self, id: u64, trust: Trust) {
        self.change(id, |job| job.trust = trust);
    }

    pub(super) fn is_ready(&self, id: u64) -> bool {
        self.jobs.get(&id).is_some_and(|j| j.ready)
    }

    /// The windows of every run not read yet.
    pub(super) fn outstanding(&self) -> u64 {
        self.sums.left
    }

    /// Those of them that are in the cache.
    pub(crate) fn ready(&self) -> u64 {
        self.sums.ready
    }

    /// The bytes held ahead of the reads, those under way too.
    pub(crate) fn held(&self) -> u64 {
        self.sums.held
    }

    /// The bytes of the tiles decoded ahead of the reads, or that may be.
    pub(crate) fn decoded(&self) -> u64 {
        self.sums.decoded
    }

    /// The windows of every run were read, or never will be.
    pub(crate) fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    /// A run waits for the right to fetch.
    pub(crate) fn is_holding(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// Run `id` may fetch its bytes, or has them.
    pub(super) fn is_admitted(&self, id: u64) -> bool {
        self.jobs.get(&id).is_some_and(|j| j.admitted)
    }

    /// Guesses may have `bytes` fetched before the reads have paid for any, if that is more than for
    /// a store.
    pub(crate) fn may_guess(&mut self, bytes: u64) {
        self.free_bytes = bytes;
    }

    /// No more may be prepared for nothing.
    pub(super) fn is_spent(&self) -> bool {
        self.spare_windows() == 0
    }

    /// A window of run `id` was read.
    pub(crate) fn took(&mut self, id: u64) {
        self.leave(id, 1);
    }

    /// `windows` windows of run `id` will not be read.
    pub(super) fn passed(&mut self, id: u64, windows: u64) {
        let Some(job) = self.jobs.get(&id) else {
            return;
        };
        let windows = windows.min(job.left);
        if job.admitted {
            let one = job.bytes.unwrap_or(0) / job.windows.max(1);
            self.wasted_bytes = self
                .wasted_bytes
                .saturating_add(one.saturating_mul(windows));
        }
        if job.near && !self.waiting.contains(&id) {
            self.wasted = self.wasted.saturating_add(windows);
        }
        self.leave(id, windows);
    }

    fn leave(&mut self, id: u64, windows: u64) {
        self.change(id, |job| job.left = job.left.saturating_sub(windows));
        if self.jobs.get(&id).is_some_and(|j| j.left == 0) {
            self.forget(id);
            self.changes.done.push(id);
        }
    }

    /// Run `id` leaves `bytes` bytes of tiles decoded: from now on it may be, in its turn. Whether
    /// that was not known.
    pub(crate) fn decodes(&mut self, id: u64, bytes: u64) -> bool {
        let is_new = self.jobs.get(&id).is_some_and(|j| j.decoded.is_none());
        if is_new {
            self.change(id, |job| job.decoded = Some(bytes));
        }
        is_new
    }

    /// Run `id` has `bytes` to fetch: whether it may now, with `room` bytes at most held ahead of
    /// the reads. If not, it waits until [`Changes::admitted`] names it.
    ///
    /// Asked again once it may, `bytes` is what it still has to fetch: others may have brought the
    /// rest meanwhile.
    pub(crate) fn may_fetch(&mut self, id: u64, bytes: u64, room: u64) -> bool {
        let Some(job) = self.jobs.get(&id) else {
            // nobody waits for it any more: it is told to stop
            return true;
        };
        let (was, admitted) = (job.bytes, job.admitted);
        if bytes == 0 && was.is_none() {
            self.change(id, |job| job.admitted = true);
            return true;
        }
        self.change(id, |job| job.bytes = Some(bytes));
        if admitted {
            self.fetched_bytes = self
                .fetched_bytes
                .saturating_sub(was.unwrap_or(0))
                .saturating_add(bytes);
            return true;
        }
        self.waiting.insert(id);
        self.admit(room);
        self.changes.admitted.retain(|&run| run != id);
        !self.waiting.contains(&id)
    }

    /// Admits the runs that are sure to be read, and the first of the guesses while there are bytes
    /// left for them, within `room` bytes held ahead of the reads.
    pub(crate) fn admit(&mut self, room: u64) {
        let mut room = room.saturating_sub(self.sums.held);
        let mut left = share(self.read_bytes.max(self.fetched_bytes))
            .max(FREE_BYTES)
            .max(self.free_bytes)
            .saturating_sub(self.wasted_bytes)
            .saturating_sub(self.sums.guessed_held);
        let mut sure = self.sums.sure_waiting;
        let mut admitted = Vec::new();
        for &id in &self.waiting {
            if left == 0 && sure == 0 {
                break;
            }
            let Some(job) = self.jobs.get(&id) else {
                continue;
            };
            let bytes = job.bytes.unwrap_or(0);
            if bytes > room {
                break;
            }
            match job.trust {
                Trust::Sure => sure = sure.saturating_sub(1),
                Trust::Left => continue,
                Trust::Guess if bytes > left => {
                    // those after it are further: they wait too
                    left = 0;
                    continue;
                }
                Trust::Guess => left -= bytes,
            }
            room -= bytes;
            admitted.push((id, bytes));
        }
        for (id, bytes) in admitted {
            self.waiting.remove(&id);
            self.change(id, |job| job.admitted = true);
            self.fetched_bytes = self.fetched_bytes.saturating_add(bytes);
            self.changes.admitted.push(id);
        }
    }

    /// Lets the first runs be decoded, within `room` bytes of tiles ahead of the reads, and of
    /// guesses as many windows as may be wasted. One that has to wait holds back those after it: the
    /// reads come to it first.
    pub(crate) fn bring_near(&mut self, room: u64) {
        let mut room = room.saturating_sub(self.sums.decoded);
        let mut guesses = self.spare_windows().saturating_sub(self.sums.guessed_near);
        let mut sure = self.sums.sure_far;
        let mut near = Vec::new();
        for &id in &self.far {
            if guesses == 0 && sure == 0 {
                break;
            }
            let Some(job) = self.jobs.get(&id) else {
                continue;
            };
            let Some(decoded) = job.decoded.filter(|&bytes| bytes <= room) else {
                break;
            };
            match job.trust {
                Trust::Sure => sure = sure.saturating_sub(1),
                Trust::Left => continue,
                Trust::Guess if job.left > guesses => {
                    guesses = 0;
                    continue;
                }
                Trust::Guess => guesses -= job.left,
            }
            room -= decoded;
            near.push(id);
        }
        for id in near {
            self.far.remove(&id);
            self.change(id, |job| job.near = true);
            self.changes.near.push(id);
        }
    }

    /// The windows that may still be decoded for nothing.
    fn spare_windows(&self) -> u64 {
        share(self.read)
            .saturating_add(FREE_WINDOWS)
            .saturating_sub(self.wasted)
    }

    /// Run `id` is in the cache.
    pub(crate) fn prepared(&mut self, id: u64) {
        self.change(id, |job| job.ready = true);
    }

    /// Run `id` could not be prepared: its reads will make it, or meet its error.
    pub(super) fn failed(&mut self, id: u64) {
        self.forget(id);
    }

    pub(crate) fn take_changes(&mut self) -> Changes {
        std::mem::take(&mut self.changes)
    }
}

impl Job {
    /// Its part of the [`Sums`].
    fn sums(&self) -> Sums {
        let counts = |windows: bool| if windows { self.left } else { 0 };
        let bytes = self.bytes.filter(|_| self.admitted).unwrap_or(0);
        let guess = self.trust != Trust::Sure;
        Sums {
            left: self.left,
            ready: counts(self.ready),
            guessed_near: counts(self.near && guess),
            decoded: self.decoded.filter(|_| self.near).unwrap_or(0),
            held: bytes,
            guessed_held: if guess { bytes } else { 0 },
            sure_waiting: u64::from(!guess && self.bytes.is_some() && !self.admitted),
            sure_far: u64::from(!guess && !self.near),
        }
    }
}

/// [`WASTE_PERCENT`] of `n`.
fn share(n: u64) -> u64 {
    n / 100 * WASTE_PERCENT + n % 100 * WASTE_PERCENT / 100
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::test_rng::Rng;

    const MIB: u64 = 1 << 20;
    const ROOM: u64 = 8 * MIB;

    /// The runs of a list given in advance go out in its order while there is room, and the next one
    /// as soon as one is read.
    #[test]
    fn sure_runs_go_out_in_order_within_the_room() {
        let mut l = Ledger::default();
        let runs: Vec<u64> = (0..5).map(|_| l.add(2, Trust::Sure)).collect();
        let may: Vec<bool> = runs
            .iter()
            .map(|&id| l.may_fetch(id, 3 * MIB, ROOM))
            .collect();
        assert_eq!(may, [true, true, false, false, false]);
        l.bring_near(5 * MIB);
        assert_eq!(
            l.take_changes().near,
            [0u64; 0],
            "their tiles are not known"
        );
        for &id in &runs {
            assert!(l.decodes(id, 2 * MIB));
        }
        l.bring_near(5 * MIB);
        assert_eq!(l.take_changes().near, [0, 1]);
        l.took(0);
        l.took(0);
        l.admit(ROOM);
        l.bring_near(5 * MIB);
        let changes = l.take_changes();
        assert_eq!(
            (changes.admitted, changes.near, changes.done),
            (vec![2], vec![2], vec![0])
        );
    }

    /// Guesses go out while the reads have paid for them, one that costs more than that holds back
    /// those after it, and one that became sure goes out.
    #[test]
    fn guesses_wait_until_they_are_paid_for() {
        let mut l = Ledger::default();
        let [small, large, last] = [(); 3].map(|()| l.add(8, Trust::Guess));
        assert!(l.may_fetch(small, MIB, ROOM));
        assert!(!l.may_fetch(large, 4 * MIB, ROOM));
        assert!(!l.may_fetch(last, MIB / 2, ROOM));
        l.trust(large, Trust::Sure);
        l.admit(ROOM);
        assert_eq!(l.take_changes().admitted, [large, last]);

        let mut l = Ledger::default();
        let id = l.add(8, Trust::Guess);
        assert!(!l.may_fetch(id, 5 * MIB, ROOM));
        l.read(49 * MIB);
        l.admit(ROOM);
        assert_eq!(l.take_changes().admitted, [0u64; 0]);
        l.read(2 * MIB);
        l.admit(ROOM);
        assert_eq!(l.take_changes().admitted, [id]);
    }

    /// Whatever happens to the runs, the bytes held ahead stay within the room, and those fetched for
    /// nothing within the share of the bytes read.
    #[test]
    fn room_and_waste_are_bounded_whatever_happens() {
        let mut rng = Rng::new(7);
        for round in 0..200 {
            let room = rng.below(40) * MIB;
            let mut l = Ledger::default();
            let mut waits: Vec<(u64, u64)> = Vec::new();
            for _ in 0..500 {
                let trust = rng.pick(&[Trust::Sure, Trust::Guess, Trust::Guess, Trust::Left]);
                let id = l.add(1 + rng.below(8), trust);
                let bytes = rng.below(4) * MIB;
                l.decodes(id, rng.below(6) * MIB);
                if !l.may_fetch(id, bytes, room) {
                    waits.push((id, bytes));
                }
                let known: Vec<u64> = l.jobs.keys().copied().collect();
                let id = rng.pick(&known);
                match rng.below(4) {
                    0 if l.jobs[&id].trust != Trust::Sure => l.passed(id, 1 + rng.below(8)),
                    1 => l.failed(id),
                    2 => l.prepared(id),
                    _ => {
                        l.read(MIB);
                        l.took(id);
                    }
                }
                l.admit(room);
                l.bring_near(room);
                assert!(l.decoded() <= room, "round {round}");
                let mut sums = Sums::default();
                l.jobs.values().for_each(|j| sums.add(j.sums()));
                assert_eq!(l.sums, sums, "round {round}");
                assert!(l.held() <= room, "round {round}: {} bytes held", l.held());
                let paid = share(l.read_bytes.max(l.fetched_bytes)).max(FREE_BYTES);
                assert!(
                    l.wasted_bytes <= paid,
                    "round {round}: {} bytes wasted of {paid}",
                    l.wasted_bytes
                );
            }
        }
    }
}
