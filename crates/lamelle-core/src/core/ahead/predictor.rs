//! Which windows come next: the scans of one slide's readers, and the windows announced ahead of
//! them.

use std::{collections::VecDeque, ops::Range};

use super::{
    depth::{Depth, Found, Loss, MOST},
    ledger::{Changes, Ledger, Trust},
    walk::{Place, Shape, Taken, Walk},
};
use crate::core::geom::{Extent, Rect};

/// Walks followed at once: a few readers, each on a part of the slide.
const WALKS: usize = 8;
/// Windows announced at one read at most.
const AT_ONCE: usize = 32;
/// Windows of one run: long enough to join their requests, short enough for its first window to be
/// ready early.
const RUN: usize = 8;

/// A read, as the predictor sees it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Read {
    pub(crate) image: u16,
    pub(crate) level: u16,
    pub(crate) reduce: u8,
    pub(crate) rect: Rect,
    /// The size of the level, in the pixels of `rect`.
    pub(crate) extent: Extent,
    pub(crate) found: Found,
    pub(crate) loss: Loss,
    /// The windows of its size the cache may hold ahead of the reads.
    pub(crate) windows: u64,
    /// The stored bytes of a window, and those that may be held ahead of the reads.
    pub(crate) stored: u64,
    pub(crate) room: u64,
}

/// Windows to prepare together: side by side in one line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Run {
    /// Its number in the [`Ledger`].
    pub(crate) id: u64,
    pub(crate) rect: Rect,
}

/// The windows of a run that are not read yet.
#[derive(Debug)]
struct Announced {
    run: u64,
    line: i64,
    /// Where they are along the line, in order. Never empty.
    at: VecDeque<i64>,
}

impl Announced {
    fn last(&self) -> Place {
        Place {
            line: self.line,
            at: self.at.back().copied().unwrap_or(0),
        }
    }
}

/// A walk and the runs announced ahead of it, in its order.
#[derive(Debug)]
struct Scan {
    walk: Walk,
    depth: Depth,
    ahead: VecDeque<Announced>,
    /// The windows of those runs.
    windows: usize,
    /// The last window announced.
    told: Option<Place>,
    /// The line being read when what is announced was last told sure from guesses.
    line: Option<i64>,
}

/// The scans of one slide.
#[derive(Debug, Default)]
pub(crate) struct Predictor {
    /// The last one read first.
    scans: Vec<Scan>,
    pub(crate) ledger: Ledger,
}

impl Predictor {
    /// Notes a read, and returns the windows to prepare now. The caller then lets the ledger admit
    /// what it holds back, and bring near what may be decoded.
    pub(crate) fn read(&mut self, read: &Read) -> Vec<Run> {
        let shape = Shape {
            image: read.image,
            level: read.level,
            reduce: read.reduce,
            w: read.rect.w,
            h: read.rect.h,
        };
        let (x, y) = (read.rect.x, read.rect.y);
        let mut taken = Taken::No;
        let Some(i) = self.scans.iter_mut().position(|s| {
            taken = s.walk.takes(shape, x, y);
            taken != Taken::No
        }) else {
            self.begin(Walk::new(shape, x, y));
            return Vec::new();
        };
        self.scans[..=i].rotate_right(1);
        if i > 0 {
            self.leave_guesses();
        }
        let scan = &mut self.scans[0];
        if taken == Taken::Again || !scan.walk.is_scan() {
            return Vec::new();
        }
        self.ledger.read(read.stored);
        scan.arrive(
            scan.walk.place(x, y),
            read.found,
            read.loss,
            &mut self.ledger,
        );
        // what is sure changes with the line being read
        let line = scan.walk.last_line();
        if i > 0 || scan.line != Some(line) {
            scan.line = Some(line);
            for a in &scan.ahead {
                self.ledger.trust(a.run, scan.trust(a.last()));
            }
        }
        scan.announce(read, &mut self.ledger)
    }

    /// Something of the scan that was read last was let through. Not what is left of the others: the
    /// reads may have gone elsewhere.
    pub(crate) fn leads(&self) -> bool {
        let last = self.scans.first();
        last.is_some_and(|s| s.ahead.iter().any(|a| self.ledger.is_admitted(a.run)))
    }

    /// The windows of the scan read last are asked for as far ahead as they ever are.
    pub(crate) fn is_far(&self) -> bool {
        self.scans.first().is_some_and(|s| s.windows > MOST - RUN)
    }

    /// What was learnt of the distance to keep ahead does not hold any more.
    pub(crate) fn forget_distance(&mut self) {
        for s in &mut self.scans {
            s.depth = Depth::default();
        }
    }

    /// The windows kept ahead of the scan read last.
    #[cfg(test)]
    pub(crate) fn distance(&self) -> usize {
        self.scans.first().map_or(0, |s| s.depth.windows())
    }

    /// Windows are kept ahead of a scan.
    pub(crate) fn keeps_ahead(&self) -> bool {
        self.scans.iter().any(|s| s.depth.windows() > 0)
    }

    /// Run `id` could not be prepared.
    pub(crate) fn failed(&mut self, id: u64) {
        for s in &mut self.scans {
            if let Some(i) = s.ahead.iter().position(|a| a.run == id)
                && let Some(gone) = s.ahead.remove(i)
            {
                s.windows = s.windows.saturating_sub(gone.at.len());
            }
        }
        self.ledger.failed(id);
    }

    /// Runs that were ended although the scans go on to their windows: these may be announced again.
    pub(crate) fn take_back(&mut self, runs: impl Iterator<Item = u64>) {
        runs.for_each(|id| self.failed(id));
        for s in &mut self.scans {
            s.told = s.ahead.back().map(Announced::last);
        }
    }

    pub(crate) fn take_changes(&mut self) -> Changes {
        self.ledger.take_changes()
    }

    /// Follows a new walk, in the place of the one not read for the longest time.
    fn begin(&mut self, walk: Walk) {
        if self.scans.len() >= WALKS
            && let Some(old) = self.scans.pop()
        {
            for a in &old.ahead {
                self.ledger.passed(a.run, wide(a.at.len()));
            }
        }
        self.scans.insert(
            0,
            Scan {
                walk,
                depth: Depth::default(),
                ahead: VecDeque::new(),
                windows: 0,
                told: None,
                line: None,
            },
        );
        self.leave_guesses();
    }

    /// The reads are not on the scan read before any more: they must not pay for its end.
    fn leave_guesses(&mut self) {
        let Some(scan) = self.scans.get(1) else {
            return;
        };
        for a in &scan.ahead {
            if scan.walk.is_guess(a.last()) {
                self.ledger.trust(a.run, Trust::Left);
            }
        }
    }
}

impl Scan {
    /// Whether the window at `place` will be read.
    fn trust(&self, place: Place) -> Trust {
        if self.walk.is_guess(place) {
            Trust::Guess
        } else {
            Trust::Sure
        }
    }

    /// The window at `place` was read: it and the windows passed by leave their runs.
    fn arrive(&mut self, place: Place, found: Found, loss: Loss, ledger: &mut Ledger) {
        let read = self.ahead.iter().enumerate().find_map(|(run, a)| {
            let is = |at: &i64| {
                let window = Place {
                    line: a.line,
                    at: *at,
                };
                window.is(place)
            };
            Some((run, a.at.iter().position(is)?))
        });
        if let Some((run, window)) = read
            && let Some(a) = self.ahead.get_mut(run)
        {
            a.at.remove(window);
            self.windows = self.windows.saturating_sub(1);
            if ledger.is_ready(a.run) && found == Found::Waited {
                self.depth.evicted();
            }
            ledger.took(a.run);
            if a.at.is_empty() {
                self.ahead.remove(run);
            }
        }
        // the runs are in the order of the walk: the readers pass the first ones first
        while let Some(a) = self.ahead.front_mut() {
            let line = a.line;
            let is_passed = |at: i64| self.walk.passed(Place { line, at });
            let passed = a.at.iter().take_while(|&&at| is_passed(at)).count();
            a.at.drain(..passed);
            self.windows = self.windows.saturating_sub(passed);
            ledger.passed(a.run, wide(passed));
            if !a.at.is_empty() {
                break;
            }
            self.ahead.pop_front();
        }
        self.depth.read(found, loss, ledger.ready());
    }

    /// Announces windows, up to the depth of the scan.
    fn announce(&mut self, read: &Read, ledger: &mut Ledger) -> Vec<Run> {
        if ledger.is_spent() {
            return Vec::new();
        }
        let room = read.room / read.stored.max(1);
        let room = room.saturating_sub(ledger.outstanding());
        let room = usize::try_from(room).unwrap_or(usize::MAX);
        let depth = self.depth.windows().min(MOST);
        let want = depth.saturating_sub(self.windows).min(room).min(AT_ONCE);
        // a few at a time, so that windows side by side share their requests
        if want == 0 || want < (depth / 4).clamp(1, RUN) && self.windows > 0 {
            return Vec::new();
        }
        // the next guesses would wait behind those that do: only what is left of the line is not one
        let holding = ledger.is_holding();
        let lines = if holding { 0 } else { usize::MAX };
        let next: Vec<Place> = self
            .walk
            .next(read.extent, depth, lines, self.told)
            .into_iter()
            .take(want)
            .take_while(|p| !holding || !self.walk.is_guess(*p))
            .collect();
        // a run is decoded whole: no longer than what the cache may hold of it. When that is little,
        // its bytes alone are worth the most, in as few requests as those of any other
        let run = usize::try_from(read.windows).unwrap_or(RUN).min(RUN);
        let run = if run < RUN / 2 { RUN } else { run };
        // two of them are under way within the bytes
        let half = usize::try_from(read.room / 2 / read.stored.max(1)).unwrap_or(RUN);
        let run = run.min(half).max(1);
        let mut runs = Vec::new();
        for places in side_by_side(&next, self.walk.along(), run) {
            let windows = next.get(places).unwrap_or_default();
            let (Some(&first), Some(&last)) = (windows.first(), windows.last()) else {
                continue;
            };
            self.told = Some(last);
            let ends = whole(self.walk.window(first), self.walk.window(last), read.extent);
            let Some(rect) = ends else {
                continue;
            };
            let id = ledger.add(wide(windows.len()), self.trust(last));
            self.windows += windows.len();
            self.ahead.push_back(Announced {
                run: id,
                line: first.line,
                at: windows.iter().map(|p| p.at).collect(),
            });
            runs.push(Run { id, rect });
        }
        runs
    }
}

/// `places` cut into runs of at most `most` windows that touch, each `along` pixels long.
fn side_by_side(places: &[Place], along: i64, most: usize) -> Vec<Range<usize>> {
    let mut runs: Vec<Range<usize>> = Vec::new();
    for (i, p) in places.iter().enumerate() {
        let joins = i
            .checked_sub(1)
            .and_then(|b| places.get(b))
            .is_some_and(|b| b.line == p.line && p.at.saturating_sub(b.at) <= along);
        match runs.last_mut() {
            Some(run) if joins && run.len() < most => run.end = i + 1,
            _ => runs.push(i..i + 1),
        }
    }
    runs
}

/// The rectangle from `first` to `last`, cut at the end of the level.
fn whole(first: Rect, last: Rect, extent: Extent) -> Option<Rect> {
    let side = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
    let x_end = last.x_end().min(side(extent.w));
    let y_end = last.y_end().min(side(extent.h));
    let w = u32::try_from(x_end.checked_sub(first.x)?).ok()?;
    let h = u32::try_from(y_end.checked_sub(first.y)?).ok()?;
    (w > 0 && h > 0).then(|| Rect::new(first.x, first.y, w, h))
}

fn wide(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{ahead::ledger::Room, io::ToFetch, test_rng::Rng};

    const LEVEL: Extent = Extent {
        w: 60_000,
        h: 60_000,
    };

    fn read(x: i64, y: i64, found: Found, room: u64) -> Read {
        Read {
            image: 0,
            level: 0,
            reduce: 0,
            rect: Rect::new(x, y, 256, 256),
            extent: LEVEL,
            found,
            loss: Loss {
                lost_ns: 1_000_000,
                waits: 64,
                read_ns: 1_000_000,
                reads: 1,
                every_ns: 1_000_000,
                arrival_ns: 25_000_000,
                crowded: false,
            },
            windows: room,
            stored: 1 << 20,
            room: room << 20,
        }
    }

    /// Whatever is read, and whether or not the runs end, the windows announced and not read stay
    /// within the room, and the walks followed are few.
    #[test]
    fn what_is_announced_is_bounded_whatever_is_read() {
        let mut rng = Rng::new(5);
        for round in 0..60 {
            let room = rng.below(40);
            let mut p = Predictor::default();
            let (mut x, mut y) = (0i64, 0i64);
            let mut runs: Vec<Run> = Vec::new();
            for _ in 0..3000 {
                match rng.below(100) {
                    0 => (x, y) = (rng.range_i64(0, 200) * 256, rng.range_i64(0, 200) * 256),
                    1..5 => (x, y) = (rng.range_i64(0, 9) * 256, y + 256),
                    5..8 => x += 512,
                    _ => x += 256,
                }
                let found = rng.pick(&[Found::Ready, Found::Waited, Found::Waited]);
                runs.extend(p.read(&read(x, y, found, room)));
                if !runs.is_empty() && rng.below(3) > 0 {
                    let n = usize::try_from(rng.below(runs.len() as u64)).unwrap();
                    let id = runs.swap_remove(n).id;
                    if rng.below(5) == 0 {
                        p.failed(id);
                    } else {
                        p.ledger.prepared(id);
                    }
                }
                assert!(p.ledger.outstanding() <= room, "round {round}");
                assert!(p.scans.len() <= WALKS);
                let known: usize = p
                    .scans
                    .iter()
                    .flat_map(|s| &s.ahead)
                    .map(|a| a.at.len())
                    .sum();
                assert_eq!(wide(known), p.ledger.outstanding(), "round {round}");
                let counted: usize = p.scans.iter().map(|s| s.windows).sum();
                assert_eq!(counted, known, "round {round}");
            }
        }
    }

    /// A scan that was left does not lead, sure as its last windows were.
    #[test]
    fn a_scan_that_was_left_does_not_lead() {
        let mut p = Predictor::default();
        for y in 0..3 {
            for x in 0..40 {
                if (y, x) == (2, 20) {
                    assert!(p.leads());
                    break;
                }
                for run in p.read(&read(x * 256, y * 256, Found::Waited, 64)) {
                    let need = ToFetch {
                        bytes: 1,
                        on_disk: 0,
                    };
                    let room = Room {
                        own: 64 << 20,
                        shared: 64 << 20,
                    };
                    p.ledger.may_fetch(run.id, need, room);
                }
            }
        }
        p.read(&read(30_000, 30_000, Found::Waited, 64));
        assert!(!p.leads());
    }

    /// A scan is far ahead once as many windows are announced as ever are: not one that has just
    /// begun, nor one with too little room.
    #[test]
    fn a_long_scan_is_far_ahead() {
        for (room, far) in [(4096, true), (512, false)] {
            let mut p = Predictor::default();
            let mut is_far = Vec::new();
            for y in 0..10 {
                for x in 0..200 {
                    p.read(&read(x * 256, y * 256, Found::Waited, room));
                    is_far.push(p.is_far());
                }
            }
            assert!(!is_far[..100].contains(&true));
            assert_eq!(is_far.last(), Some(&far), "{room}");
        }
    }

    /// The windows of runs that failed are left to the reads, those of runs taken back are announced
    /// again when the scan goes on.
    #[test]
    fn runs_taken_back_are_announced_again() {
        for taken_back in [false, true] {
            let mut p = Predictor::default();
            let mut runs = Vec::new();
            for x in 0..60 {
                runs.extend(p.read(&read(x * 256, 0, Found::Waited, 64)));
            }
            let far = runs.iter().map(|r| r.rect.x_end()).max().unwrap();
            assert!(far > 80 * 256);
            let ids = runs.iter().map(|r| r.id);
            if taken_back {
                p.take_back(ids);
            } else {
                ids.for_each(|id| p.failed(id));
            }
            let next = p.read(&read(60 * 256, 0, Found::Waited, 64));
            let from = next.first().map(|r| r.rect.x);
            assert_eq!(from, Some(if taken_back { 61 * 256 } else { far }));
        }
    }

    /// Two runs at least fit in the room, so that one arrives while another is asked for.
    #[test]
    fn two_runs_fit_in_the_room() {
        for (room, most) in [(1, 1), (5, 2), (9, 4)] {
            let mut p = Predictor::default();
            let mut longest = 0;
            for x in 0..60 {
                let found = p.read(&read(x * 256, 0, Found::Waited, room));
                for run in found {
                    longest = longest.max(run.rect.w / 256);
                    p.failed(run.id);
                }
            }
            assert_eq!(longest, most, "{room}");
        }
    }

    /// Windows side by side go out together, a gap or a new line starts another run, and the last
    /// one is cut at the end of the level.
    #[test]
    fn runs_hold_the_windows_that_touch() {
        let at = |line: i64, n: i64| Place { line, at: n * 256 };
        let places = [at(0, 0), at(0, 1), at(0, 3), at(256, 0)];
        assert_eq!(side_by_side(&places, 256, 8), [0..2, 2..3, 3..4]);
        let long: Vec<Place> = (0..20).map(|n| at(0, n)).collect();
        assert_eq!(side_by_side(&long, 256, 8), [0..8, 8..16, 16..20]);
        let level = Extent { w: 700, h: 100 };
        let cut = whole(
            Rect::new(256, 0, 256, 256),
            Rect::new(512, 0, 256, 256),
            level,
        );
        assert_eq!(cut, Some(Rect::new(256, 0, 444, 100)));
    }
}
