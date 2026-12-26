//! The byte spans of an object that are on disk.

use std::{collections::BTreeMap, ops::Range};

/// What is left of `parts` without the bytes of `hole` (not empty).
pub(super) fn outside(parts: Vec<Range<u64>>, hole: &Range<u64>) -> Vec<Range<u64>> {
    parts
        .into_iter()
        .flat_map(|p| [p.start..p.end.min(hole.start), p.start.max(hole.end)..p.end])
        .filter(|p| p.start < p.end)
        .collect()
}

/// `parts`, in order and apart, those closer than `bridge` merged.
pub(super) fn bridged(parts: Vec<Range<u64>>, bridge: u64) -> Vec<Range<u64>> {
    let mut merged: Vec<Range<u64>> = Vec::new();
    for p in parts {
        match merged.last_mut() {
            Some(m) if p.start - m.end < bridge => m.end = p.end,
            _ => merged.push(p),
        }
    }
    merged
}

/// The byte spans of an object already on disk: start -> end, disjoint, not touching.
#[derive(Clone, Default)]
pub(super) struct Spans(pub(super) BTreeMap<u64, u64>);

impl Spans {
    /// The span holding `r` entirely, if any.
    pub(super) fn covers(&self, r: &Range<u64>) -> bool {
        r.is_empty()
            || self
                .0
                .range(..=r.start)
                .next_back()
                .is_some_and(|(_, &e)| e >= r.end)
    }

    /// From the first byte of `r` not on disk to the last one (empty when all are).
    #[cfg(test)]
    fn missing(&self, r: &Range<u64>) -> Range<u64> {
        let mut start = r.start;
        // skip the span covering the start of `r`
        if let Some((_, &e)) = self.0.range(..=start).next_back() {
            start = start.max(e);
        }
        if start >= r.end {
            return r.end..r.end;
        }
        let mut end = r.end;
        // skip the span covering the end of `r`
        if let Some((&s, &e)) = self.0.range(..r.end).next_back()
            && e >= r.end
            && s > start
        {
            end = s;
        }
        start..end
    }

    /// The parts of `r` not on disk, gaps closer than `bridge` merged (a few bytes fetched again
    /// cost less than one more request).
    pub(super) fn gaps(&self, r: &Range<u64>, bridge: u64) -> Vec<Range<u64>> {
        if r.is_empty() {
            return Vec::new();
        }
        let mut out: Vec<Range<u64>> = Vec::new();
        let mut pos = r.start;
        // `r.start < r.end`: `r.start + 1` does not overflow
        let spans = self
            .0
            .range(..=r.start)
            .next_back()
            .into_iter()
            .chain(self.0.range(r.start + 1..r.end));
        for (&a, &b) in spans {
            if b <= pos {
                continue;
            }
            if a > pos {
                out.push(pos..a.min(r.end));
            }
            pos = pos.max(b);
            if pos >= r.end {
                break;
            }
        }
        if pos < r.end {
            out.push(pos..r.end);
        }
        bridged(out, bridge)
    }

    /// These spans without the bytes of `holes`, which come in the order of their starts.
    pub(super) fn without(&self, holes: &[Range<u64>]) -> Spans {
        let mut left = Vec::new();
        // both lists are in order: one pass over them
        let mut next = 0;
        for (&a, &b) in &self.0 {
            while holes.get(next).is_some_and(|h| h.end <= a) {
                next += 1;
            }
            let mut from = a;
            // an empty hole would split a span into two touching ones
            for h in holes[next..]
                .iter()
                .take_while(|h| h.start < b)
                .filter(|h| !h.is_empty())
            {
                if from < h.start {
                    left.push((from, h.start));
                }
                from = from.max(h.end);
            }
            if from < b {
                left.push((from, b));
            }
        }
        Spans(left.into_iter().collect())
    }

    /// Adds `r`; returns how many of its bytes were new.
    pub(super) fn add(&mut self, r: Range<u64>) -> u64 {
        // an empty span would break "disjoint, not touching"
        if r.is_empty() {
            return 0;
        }
        let (mut s, mut e) = (r.start, r.end);
        let mut covered = 0;
        let mut merged = Vec::new();
        // spans touching [s, e]: the one starting before s (a span starting at s is in the
        // second range: counting it twice once made the new bytes underflow), and those starting
        // inside
        if let Some((&a, &b)) = self.0.range(..s).next_back()
            && b >= s
        {
            merged.push((a, b));
        }
        merged.extend(self.0.range(s..=e).map(|(&a, &b)| (a, b)));
        for (a, b) in merged {
            covered += b.min(r.end).saturating_sub(a.max(r.start));
            s = s.min(a);
            e = e.max(b);
            self.0.remove(&a);
        }
        self.0.insert(s, e);
        (r.end - r.start) - covered
    }

    pub(super) fn bytes(&self) -> u64 {
        self.0.iter().map(|(s, e)| e - s).sum()
    }

    /// Spans made of `list`, added in order.
    #[cfg(test)]
    pub(super) fn of(list: &[(u64, u64)]) -> Spans {
        let mut s = Spans::default();
        for &(a, b) in list {
            s.add(a..b);
        }
        s
    }

    /// The spans, in order.
    #[cfg(test)]
    pub(super) fn listed(&self) -> Vec<(u64, u64)> {
        self.0.iter().map(|(&a, &b)| (a, b)).collect()
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn spans(list: &[(u64, u64)]) -> Spans {
        Spans::of(list)
    }

    fn listed(s: &Spans) -> Vec<(u64, u64)> {
        s.listed()
    }

    #[rstest]
    #[case::three_holes(&[(0, 100), (200, 300)], &[(0, 10), (50, 60), (250, 400)], &[(10, 50), (60, 100), (200, 250)])]
    #[case::no_holes(&[(0, 100)], &[], &[(0, 100)])]
    #[case::hole_over_everything(&[(0, 100), (200, 300)], &[(0, u64::MAX)], &[])]
    #[case::holes_touching_the_span(&[(10, 20)], &[(0, 10), (20, 30)], &[(10, 20)])]
    #[case::hole_exactly_the_span(&[(10, 20), (30, 40)], &[(10, 20)], &[(30, 40)])]
    #[case::overlapping_holes(&[(0, 100)], &[(10, 50), (40, 60)], &[(0, 10), (60, 100)])]
    #[case::one_byte_left(&[(0, 100)], &[(0, 99)], &[(99, 100)])]
    // an empty hole leaves the span it falls in whole
    #[case::empty_hole(&[(0, 10)], &[(5, 5)], &[(0, 10)])]
    fn spans_without_holes(
        #[case] have: &[(u64, u64)],
        #[case] holes: &[(u64, u64)],
        #[case] left: &[(u64, u64)],
    ) {
        let holes: Vec<Range<u64>> = holes.iter().map(|&(a, b)| a..b).collect();
        let w = spans(have).without(&holes);
        assert_eq!(listed(&w), left);
        assert_eq!(w.bytes(), left.iter().map(|(a, b)| b - a).sum::<u64>());
    }

    /// Every choice of spans and holes over eight bytes leaves the bytes of the ones that are in
    /// none of the others.
    #[test]
    fn spans_without_any_holes() {
        let ranges = |bytes: u8| {
            let mut s = Spans::default();
            for at in (0..8).filter(|at| bytes >> at & 1 == 1) {
                s.add(at..at + 1);
            }
            s
        };
        for have in 0..=u8::MAX {
            for hole in 0..=u8::MAX {
                let holes: Vec<Range<u64>> =
                    listed(&ranges(hole)).iter().map(|&(a, b)| a..b).collect();
                assert_eq!(
                    listed(&ranges(have).without(&holes)),
                    listed(&ranges(have & !hole)),
                    "{have:08b} without {hole:08b}"
                );
            }
        }
    }

    /// Two holes that overlap, lie one in the other, touch or are empty leave the bytes in neither.
    #[test]
    fn spans_without_holes_that_overlap() {
        let mask = |r: &Range<u64>| r.clone().fold(0u8, |m, at| m | 1 << at);
        let of = |bytes: u8| {
            let mut s = Spans::default();
            for at in (0..6).filter(|at| bytes >> at & 1 == 1) {
                s.add(at..at + 1);
            }
            s
        };
        let holes: Vec<Range<u64>> = (0..=6).flat_map(|a| (a..=6).map(move |b| a..b)).collect();
        for have in 0..64 {
            for a in &holes {
                for b in holes.iter().filter(|b| a.start <= b.start) {
                    assert_eq!(
                        listed(&of(have).without(&[a.clone(), b.clone()])),
                        listed(&of(have & !mask(a) & !mask(b))),
                        "{have:06b} without {a:?} and {b:?}"
                    );
                }
            }
        }
    }

    /// `add` returns the bytes new to the spans, and leaves them disjoint and not touching.
    #[rstest]
    #[case::first(&[], 10..20, 10, &[(10, 20)])]
    #[case::apart(&[(10, 20)], 30..40, 10, &[(10, 20), (30, 40)])]
    #[case::bridging_two(&[(10, 20), (30, 40)], 15..35, 10, &[(10, 40)])]
    #[case::touching_after(&[(10, 40)], 40..50, 10, &[(10, 50)])]
    #[case::touching_before(&[(10, 20)], 0..10, 10, &[(0, 20)])]
    // concurrent fetches of one range write it twice at the same offset
    #[case::same_twice(&[(100, 200)], 100..200, 0, &[(100, 200)])]
    #[case::inside(&[(100, 200)], 100..150, 0, &[(100, 200)])]
    #[case::extends_end(&[(100, 200)], 100..250, 50, &[(100, 250)])]
    #[case::over_three(&[(0, 10), (20, 30), (40, 50)], 5..45, 20, &[(0, 50)])]
    #[case::covering_all(&[(10, 20), (30, 40)], 0..100, 80, &[(0, 100)])]
    #[case::starting_on_a_span(&[(10, 20), (30, 40)], 30..35, 0, &[(10, 20), (30, 40)])]
    #[case::starting_on_a_span_end(&[(10, 20), (30, 40)], 20..30, 10, &[(10, 40)])]
    #[case::last_byte_of_the_space(&[(0, 1)], u64::MAX - 1..u64::MAX, 1, &[(0, 1), (u64::MAX - 1, u64::MAX)])]
    // an empty range adds no span
    #[case::empty_apart(&[(0, 3)], 5..5, 0, &[(0, 3)])]
    #[case::empty_inside(&[(0, 10)], 5..5, 0, &[(0, 10)])]
    #[case::empty_at_end(&[(0, 10)], 10..10, 0, &[(0, 10)])]
    fn spans_merge_and_report_new_bytes(
        #[case] have: &[(u64, u64)],
        #[case] r: Range<u64>,
        #[case] new: u64,
        #[case] after: &[(u64, u64)],
    ) {
        let mut s = spans(have);
        let before = s.bytes();
        assert_eq!(s.add(r), new);
        assert_eq!(listed(&s), after);
        assert_eq!(s.bytes(), before + new);
    }

    #[rstest]
    #[case::inside(15..30, true)]
    #[case::exact(10..40, true)]
    #[case::before_start(9..12, false)]
    #[case::past_end(35..41, false)]
    #[case::second_span(50..60, true)]
    #[case::across_the_hole(30..55, false)]
    #[case::in_the_hole(42..48, false)]
    #[case::empty_in_a_hole(45..45, true)]
    #[case::empty_far(1000..1000, true)]
    #[case::last_byte(39..40, true)]
    #[case::first_byte(10..11, true)]
    fn spans_cover(#[case] r: Range<u64>, #[case] covered: bool) {
        let s = spans(&[(10, 40), (50, 60)]);
        assert_eq!(s.covers(&r), covered, "{r:?}");
    }

    #[rstest]
    #[case::between(&[(0, 100), (200, 300)], 50..250, 100..200)]
    #[case::to_the_end(&[(0, 100), (200, 300)], 50..350, 100..350)]
    #[case::all_on_disk(&[(0, 100), (200, 300)], 250..280, 280..280)]
    #[case::none_on_disk(&[(0, 100), (200, 300)], 400..500, 400..500)]
    // a hole in the middle only: still one span from the first missing byte to the last
    #[case::spans_inside(&[(0, 100), (120, 130), (200, 300)], 50..250, 100..200)]
    #[case::empty(&[(0, 100)], 500..500, 500..500)]
    #[case::ends_on_a_span_start(&[(100, 200)], 50..100, 50..100)]
    fn missing_spans_the_bytes_not_on_disk(
        #[case] have: &[(u64, u64)],
        #[case] r: Range<u64>,
        #[case] gap: Range<u64>,
    ) {
        assert_eq!(spans(have).missing(&r), gap);
    }

    #[rstest]
    #[case::two_gaps(50..450, 0, vec![100..200, 300..400])]
    // the 100-byte span between is fetched again
    #[case::bridged(50..450, 101, vec![100..400])]
    #[case::bridge_one_short(50..450, 100, vec![100..200, 300..400])]
    #[case::all_on_disk(250..280, 0, vec![])]
    #[case::from_a_span(450..600, 0, vec![500..600])]
    #[case::past_everything(600..700, 0, vec![600..700])]
    #[case::into_a_span(150..250, 0, vec![150..200])]
    #[case::exactly_a_gap(100..200, 0, vec![100..200])]
    #[case::exactly_a_span(200..300, 0, vec![])]
    #[case::from_zero(0..1000, 0, vec![100..200, 300..400, 500..1000])]
    #[case::bridge_everything(0..1000, u64::MAX, vec![100..1000])]
    #[case::one_byte_gap(99..101, 0, vec![100..101])]
    // an empty request has no gap
    #[case::empty(150..150, 0, vec![])]
    #[case::empty_on_a_span(50..50, 0, vec![])]
    fn gaps_are_the_bytes_not_on_disk_small_holes_bridged(
        #[case] r: Range<u64>,
        #[case] bridge: u64,
        #[case] gaps: Vec<Range<u64>>,
    ) {
        let s = spans(&[(0, 100), (200, 300), (400, 500)]);
        assert_eq!(s.gaps(&r, bridge), gaps);
    }

    #[test]
    fn gaps_of_an_empty_object() {
        let s = Spans::default();
        assert_eq!(s.gaps(&(0..10), 0), vec![0..10]);
        assert_eq!(
            s.gaps(&(u64::MAX - 1..u64::MAX), 0),
            vec![u64::MAX - 1..u64::MAX]
        );
    }
}
