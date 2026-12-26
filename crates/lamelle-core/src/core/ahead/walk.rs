//! The walks of a slide's readers: windows of one size read line by line over a level.

use std::collections::VecDeque;

use crate::core::geom::{Extent, Rect};

/// Windows in one line before a walk counts as a scan. A screen of a viewer shows fewer tiles in
/// a row.
const LONG: usize = 12;
/// Lines a walk remembers: the one its first reader is on, the one before it, where the other
/// readers may still be, and one more for a line begun early.
const LINES: usize = 3;
/// Windows a line may have.
const MOST_IN_LINE: usize = 4096;
/// Windows a reader may be ahead of or behind the others.
const SPREAD: i64 = 32;
/// Lines may be as many window sizes apart: a scan skips lines without tissue.
const LINES_APART: i64 = 4;
/// Two windows of a line start this share of a window apart at least.
const LEAST_STEP: i64 = 8;
/// Pixels by which a window may be off its place in the walk: a level is not always an exact
/// fraction of the level the windows were laid out on.
const OFF: i64 = 2;

/// What the windows of one walk share.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Shape {
    pub(super) image: u16,
    pub(super) level: u16,
    pub(super) reduce: u8,
    pub(super) w: u32,
    pub(super) h: u32,
}

/// The place of a window in a walk: its line, then its position along it. Pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Place {
    pub(super) line: i64,
    pub(super) at: i64,
}

impl Place {
    pub(super) fn is(self, other: Place) -> bool {
        near(self.line, other.line) && near(self.at, other.at)
    }
}

fn near(a: i64, b: i64) -> bool {
    a.abs_diff(b) <= OFF.unsigned_abs()
}

/// Whether a window continues a walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Taken {
    No,
    Yes,
    /// It was read before.
    Again,
}

/// The windows read in one line.
#[derive(Debug)]
struct Line {
    line: i64,
    /// Where they start, in order. Never empty.
    at: Vec<i64>,
}

impl Line {
    fn first(&self) -> i64 {
        self.at.first().copied().unwrap_or(0)
    }

    fn last(&self) -> i64 {
        self.at.last().copied().unwrap_or(0)
    }
}

/// A walk over a level: along rows from left to right, the rows from top to bottom, or along
/// columns, the same way.
#[derive(Debug)]
pub(super) struct Walk {
    shape: Shape,
    /// Along columns; not known from one window.
    columns: Option<bool>,
    /// From the first to the last in the direction of the walk. Never empty.
    lines: VecDeque<Line>,
    /// The least distance between two windows of a line, and between two lines; 0 when unknown.
    step: i64,
    pitch: i64,
    scan: bool,
    /// Windows read on the lines before the last one since it began.
    back: usize,
}

impl Walk {
    pub(super) fn new(shape: Shape, x: i64, y: i64) -> Walk {
        Walk {
            shape,
            columns: None,
            lines: VecDeque::from([Line {
                line: y,
                at: vec![x],
            }]),
            step: 0,
            pitch: 0,
            scan: false,
            back: 0,
        }
    }

    /// A line is long enough for a scan.
    pub(super) fn is_scan(&self) -> bool {
        self.scan
    }

    /// The place of the window at (`x`, `y`).
    pub(super) fn place(&self, x: i64, y: i64) -> Place {
        if self.columns == Some(true) {
            Place { line: x, at: y }
        } else {
            Place { line: y, at: x }
        }
    }

    /// The window at `place`.
    pub(super) fn window(&self, place: Place) -> Rect {
        let (x, y) = if self.columns == Some(true) {
            (place.line, place.at)
        } else {
            (place.at, place.line)
        };
        Rect::new(x, y, self.shape.w, self.shape.h)
    }

    /// The line being read.
    pub(super) fn last_line(&self) -> i64 {
        self.lines.back().map_or(0, |l| l.line)
    }

    /// The size of a window along a line, and across.
    fn sizes(&self) -> (i64, i64) {
        let (w, h) = (i64::from(self.shape.w), i64::from(self.shape.h));
        if self.columns == Some(true) {
            (h, w)
        } else {
            (w, h)
        }
    }

    pub(super) fn along(&self) -> i64 {
        self.sizes().0
    }

    /// How far apart along a line the readers of the walk may be.
    fn reach(&self) -> i64 {
        self.along().max(self.step).saturating_mul(SPREAD)
    }

    /// Takes the window at (`x`, `y`) of `shape` into the walk when it continues it.
    pub(super) fn takes(&mut self, shape: Shape, x: i64, y: i64) -> Taken {
        // the window at the end of a line, or of a level, may be cut there
        let same = Shape {
            w: self.shape.w,
            h: self.shape.h,
            ..shape
        } == self.shape;
        if !same || shape.w > self.shape.w || shape.h > self.shape.h {
            return Taken::No;
        }
        if self.columns.is_none() {
            let (x0, y0) = self.lines.front().map_or((x, y), |l| (l.first(), l.line));
            match (near(x, x0), near(y, y0)) {
                (true, true) => return Taken::Again,
                (true, false) => {
                    self.columns = Some(true);
                    self.lines = VecDeque::from([Line {
                        line: x0,
                        at: vec![y0],
                    }]);
                }
                (false, true) => self.columns = Some(false),
                (false, false) => return Taken::No,
            }
            let taken = self.join(self.place(x, y));
            if taken != Taken::No {
                return taken;
            }
            // nothing was learnt from a window too far on the same line
            self.columns = None;
            self.lines = VecDeque::from([Line {
                line: y0,
                at: vec![x0],
            }]);
            return Taken::No;
        }
        self.join(self.place(x, y))
    }

    fn join(&mut self, p: Place) -> Taken {
        let reach = self.reach();
        let (along, across) = self.sizes();
        if let Some(i) = self.lines.iter().position(|l| near(l.line, p.line)) {
            let line = &mut self.lines[i];
            if p.at < line.first().saturating_sub(reach)
                || p.at > line.last().saturating_add(reach)
                || line.at.len() >= MOST_IN_LINE
            {
                return Taken::No;
            }
            let next = line.at.partition_point(|&a| a < p.at);
            let gap = [next.checked_sub(1), Some(next)]
                .into_iter()
                .flatten()
                .filter_map(|n| line.at.get(n))
                .map(|a| p.at.saturating_sub(*a).saturating_abs())
                .min()
                .unwrap_or(along);
            if gap <= OFF {
                return Taken::Again;
            }
            if gap < along / LEAST_STEP {
                return Taken::No;
            }
            line.at.insert(next, p.at);
            self.step = if self.step == 0 {
                gap
            } else {
                self.step.min(gap)
            };
            let long = line.at.len() >= LONG;
            if i + 1 < self.lines.len() {
                self.back = self.back.saturating_add(1);
            }
            let last = self.lines.back().map_or(0, |l| l.at.len());
            if self.back > last + usize::try_from(SPREAD).unwrap_or(0) {
                // the lines grow together: a screen that moves along them
                self.scan = false;
            } else if long && (self.lines.len() == 1 || self.back * 2 <= last) {
                self.scan = true;
            }
            return Taken::Yes;
        }
        // a new line, after the last one or between two
        let next = self.lines.partition_point(|l| l.line < p.line);
        let Some(before) = next.checked_sub(1).and_then(|n| self.lines.get(n)) else {
            return Taken::No;
        };
        let gap = p.line.saturating_sub(before.line);
        if gap > across.saturating_mul(LINES_APART)
            || gap < across / LEAST_STEP
            || p.at < before.first().saturating_sub(reach)
            || p.at > before.last().saturating_add(reach)
        {
            return Taken::No;
        }
        self.pitch = if self.pitch == 0 {
            gap
        } else {
            self.pitch.min(gap)
        };
        if next == self.lines.len() {
            self.back = 0;
        }
        self.lines.insert(
            next,
            Line {
                line: p.line,
                at: vec![p.at],
            },
        );
        if self.lines.len() > LINES {
            self.lines.pop_front();
        }
        Taken::Yes
    }

    /// The readers have left `p` behind: a window there will not be read any more.
    pub(super) fn passed(&self, p: Place) -> bool {
        let Some(last) = self.lines.back() else {
            return false;
        };
        let behind = last.last().saturating_sub(self.reach());
        if p.line >= last.line.saturating_sub(OFF) {
            return near(p.line, last.line) && p.at < behind;
        }
        // on an earlier line: the readers may still end it until the last line is well begun
        self.lines.front().is_some_and(|l| p.line < l.line - OFF) || last.first() < behind
    }

    /// Nothing yet says that the window at `p` exists: it is on a line after the one being read, on
    /// the first line, whose end is not known, or past the last window read on an earlier line.
    pub(super) fn is_guess(&self, p: Place) -> bool {
        let Some(last) = self.lines.back().filter(|_| self.lines.len() > 1) else {
            return true;
        };
        if near(p.line, last.line) {
            return false;
        }
        p.line > last.line
            || self
                .lines
                .iter()
                .find(|l| near(l.line, p.line))
                .is_none_or(|l| p.at > l.last())
    }

    /// The next `most` windows after the first reader, on its line and at most `lines` after it,
    /// those past the end of the level left out. Of these, those past `told`.
    /// The windows of a line are where those of the line before it were: a scan of tissue leaves
    /// the same holes in two lines side by side.
    pub(super) fn next(
        &self,
        extent: Extent,
        most: usize,
        lines: usize,
        told: Option<Place>,
    ) -> Vec<Place> {
        let mut out = Vec::new();
        let is_new = |p: &Place| told.is_none_or(|told| *p > told && !p.is(told));
        let Some(last) = self.lines.back().filter(|_| self.scan && self.step > 0) else {
            return out;
        };
        let side = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
        let (end_at, end_line) = if self.columns == Some(true) {
            (side(extent.h), side(extent.w))
        } else {
            (side(extent.w), side(extent.h))
        };
        let Some(before) = self.lines.len().checked_sub(2).map(|n| &self.lines[n]) else {
            // the first line: its end is not known
            let mut at = last.last();
            for _ in 0..most.min(last.at.len() / 2) {
                at = at.saturating_add(self.step);
                if at >= end_at {
                    break;
                }
                out.extend(
                    Some(Place {
                        line: last.line,
                        at,
                    })
                    .filter(is_new),
                );
            }
            return out;
        };
        let after = |from: i64, places: &[i64]| -> Vec<i64> {
            let next = places.partition_point(|&a| a <= from.saturating_add(OFF));
            places.get(next..).unwrap_or_default().to_vec()
        };
        // the line before, and its end from the one before that while its readers are not done
        let mut whole = before.at.clone();
        if last.last() < last.first().saturating_add(self.reach())
            && let Some(older) = self.lines.len().checked_sub(3).map(|n| &self.lines[n])
        {
            whole.extend(after(before.last(), &older.at));
        }
        let mut line = last.line;
        let mut lines = lines;
        let mut most = most;
        let rest = after(last.last(), &whole);
        // the lines after this one: as far as it was read, then as the line before it
        let mut full = last.at.clone();
        full.extend_from_slice(&rest);
        if last.last() < last.first().saturating_add(self.reach()) {
            full = whole;
        }
        let mut places = &rest;
        loop {
            let count = places.partition_point(|&at| at < end_at).min(most);
            most -= count;
            // a line told whole is only counted: they may be hundreds of windows
            if told.is_none_or(|told| line >= told.line) {
                let here = places.iter().take(count);
                out.extend(here.map(|&at| Place { line, at }).filter(is_new));
            }
            line = line.saturating_add(self.pitch);
            if most == 0 || self.pitch == 0 || lines == 0 || line >= end_line {
                return out;
            }
            lines -= 1;
            places = &full;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::test_rng::Rng;

    const SHAPE: Shape = Shape {
        image: 0,
        level: 1,
        reduce: 0,
        w: 256,
        h: 256,
    };
    const LEVEL: Extent = Extent {
        w: 20_000,
        h: 9_000,
    };

    /// A walk that took all of `at`.
    fn walk(at: &[(i64, i64)]) -> Walk {
        let mut w = Walk::new(SHAPE, at[0].0, at[0].1);
        for &(x, y) in &at[1..] {
            assert_eq!(w.takes(SHAPE, x, y), Taken::Yes, "({x}, {y})");
        }
        w
    }

    fn windows(w: &Walk, most: usize) -> Vec<(i64, i64)> {
        w.next(LEVEL, most, usize::MAX, None)
            .into_iter()
            .map(|p| w.window(p))
            .map(|r| (r.x, r.y))
            .collect()
    }

    /// 40 windows a line, 10 lines, by rows or by columns, `step` pixels apart.
    fn grid(columns: bool, step: i64) -> Vec<(i64, i64)> {
        (0..10)
            .flat_map(|l| (0..30).map(move |a| (100 + a * step, 500 + l * step)))
            .map(|(a, l)| if columns { (l, a) } else { (a, l) })
            .collect()
    }

    /// Windows side by side, overlapping, or apart: once two lines were seen, the next windows
    /// are those of the scan, in its order.
    #[test]
    fn a_scan_tells_its_next_windows() {
        for (columns, step) in [(false, 256), (true, 256), (false, 200), (true, 280)] {
            let at = grid(columns, step);
            for read in [35, 59, 60, 61, 100, 239] {
                let walk = walk(&at[..read]);
                assert_eq!(windows(&walk, 50), at[read..read + 50]);
                let line = walk.next(LEVEL, 50, 0, None).len();
                assert_eq!(line, (30 - read % 30) % 30, "what is left of its line");
            }
            let first = windows(&walk(&at[..20]), 50);
            assert_eq!(
                first,
                at[20..30],
                "half as far again as the first line came"
            );
        }
    }

    /// A screen of 5 x 3 windows moved along its rows, one column at a time: its rows get long, and
    /// grow together.
    #[test]
    fn a_screen_that_moves_is_no_scan() {
        let mut walk = Walk::new(SHAPE, 0, 0);
        let first = (0..3).flat_map(|r| (0..5).map(move |c| (c, r)));
        let moved = (5..60).flat_map(|c| (0..3).map(move |r| (c, r)));
        for (c, r) in first.chain(moved).skip(1) {
            assert_eq!(walk.takes(SHAPE, c * 256, r * 256), Taken::Yes);
            assert!(!walk.is_scan(), "column {c}, row {r}");
        }
    }

    #[test]
    fn a_line_of_a_screen_is_no_scan() {
        let screen: Vec<(i64, i64)> = (0..5)
            .flat_map(|r| (0..10).map(move |c| (c * 256, r * 256)))
            .collect();
        assert!(!walk(&screen).is_scan());
    }

    /// Readers that finish out of order do not change what comes next.
    #[test]
    fn readers_out_of_order_make_one_walk() {
        let at = grid(true, 256);
        for readers in [2, 4, 16] {
            let mut mixed = at[..120].to_vec();
            let mut rng = Rng::new(3);
            for group in mixed.chunks_mut(readers) {
                for i in (1..group.len()).rev() {
                    let j = usize::try_from(rng.below(i as u64 + 1)).unwrap();
                    group.swap(i, j);
                }
            }
            assert_eq!(windows(&walk(&mixed), 8), at[120..128], "{readers} readers");
        }
    }

    /// The holes a tissue mask leaves in a line are expected in the next one.
    #[test]
    fn holes_are_repeated() {
        let tissue = |c: i64| !(8..14).contains(&c);
        let at: Vec<(i64, i64)> = (0..4)
            .flat_map(|r| (0..30).map(move |c| (c, r)))
            .filter(|(c, _)| tissue(*c))
            .map(|(c, r)| (c * 256, r * 256))
            .collect();
        assert_eq!(windows(&walk(&at[..30]), 40), at[30..70]);
    }

    #[test]
    fn nothing_past_the_level_is_expected() {
        let level = Extent { w: 7800, h: 1100 };
        let w = walk(&grid(false, 256)[..45]);
        let next = w.next(level, 1000, usize::MAX, None);
        assert!(!next.is_empty());
        for p in next {
            assert!(p.at < 7800 && p.line < 1100, "{p:?}");
        }
    }

    /// Any reads, at the ends of the coordinates too: no panic, no endless loop, never more windows
    /// than asked for, and past a window told before the same ones as without it.
    #[test]
    fn any_reads_are_taken_or_refused() {
        let mut rng = Rng::new(11);
        let ends = [i64::MIN, i64::MIN + 1, -1, 0, i64::MAX - 1, i64::MAX];
        for _ in 0..200 {
            let mut w = Walk::new(SHAPE, 0, 0);
            for _ in 0..200 {
                let mut side = || {
                    if rng.below(20) == 0 {
                        rng.pick(&ends)
                    } else {
                        rng.range_i64(0, 40) * 128
                    }
                };
                let (x, y) = (side(), side());
                let _ = w.takes(SHAPE, x, y);
                assert!(w.lines.len() <= LINES);
                for l in &w.lines {
                    assert!(l.at.is_sorted() && !l.at.is_empty());
                }
                for extent in [
                    LEVEL,
                    Extent {
                        w: u64::MAX,
                        h: u64::MAX,
                    },
                ] {
                    let next = w.next(extent, 9, usize::MAX, None);
                    assert!(next.len() <= 9);
                    let Some(&told) = next.get(4) else { continue };
                    let mut past = next;
                    past.retain(|p| *p > told && !p.is(told));
                    assert_eq!(w.next(extent, 9, usize::MAX, Some(told)), past);
                }
            }
        }
    }
}
