//! The requests of one batch of ranges: which ranges share a request, and how each gets its
//! bytes back from the reply.

use std::ops::Range;

use bytes::Bytes;

use crate::core::{
    cursor::{saturating_usize, wide},
    error::{Corrupt, CorruptKind, Error, Result, StorageClass, StorageError},
};

/// Largest merged request.
pub(super) const MAX_MERGED: u64 = 8 << 20;

/// Whether `r` (starting at or after `m.start`) joins the merged request `m`, whose ranges hold
/// `useful` bytes. A gap is bridged when it is at most `gap` bytes, or when the bytes wasted
/// stay below the useful bytes of the request (up to 1 MiB): requests cost more than bytes, but
/// not unboundedly more. Large requests stay apart: parallel streams beat one long transfer.
pub(super) fn joins(m: &Range<u64>, r: &Range<u64>, useful: u64, gap: u64) -> bool {
    joins_within(m, r, useful, gap, MAX_MERGED)
}

/// [`joins`] with merged requests of `max` bytes at most.
fn joins_within(m: &Range<u64>, r: &Range<u64>, useful: u64, gap: u64, max: u64) -> bool {
    // saturating: a gap of u64::MAX means "always bridge"
    r.start <= m.end.saturating_add(gap.max(useful.min(1 << 20)))
        && r.end.max(m.end) - m.start <= max
}

/// One request of a batch: the bytes it asks for, and the ranges of the batch it serves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Merged {
    pub range: Range<u64>,
    /// Its ranges: a run of the ranges sorted by start (indices into the order of the batch).
    pub members: Range<usize>,
}

/// The requests of one batch.
pub(super) struct Batch {
    /// The ranges of the batch by increasing start: indices into the ranges asked.
    pub order: Vec<usize>,
    pub merged: Vec<Merged>,
}

impl Batch {
    /// The requests for `ranges`: ranges at most `gap` apart share one (the rule of [`joins`]);
    /// with `blocks` (the file reads whole blocks, which merge by themselves) only overlapping
    /// ranges do.
    pub(super) fn of(ranges: &[Range<u64>], gap: u64, blocks: bool) -> Batch {
        Batch::merge(ranges, gap, blocks, MAX_MERGED)
    }

    /// The reads of `ranges` from a copy of the object that may lack some of its bytes. Ranges that
    /// touch or overlap are one read, and so are ranges at most `gap` bytes apart when the copy
    /// `holds` them and the bytes between them: a read costs more than the few bytes it takes along.
    /// A gap is never bridged for the size of the read alone, as it is for a request ([`joins`]).
    /// Large reads stay apart, so that the tiles of one do not wait for, nor keep, the bytes of many.
    pub(super) fn of_held(
        ranges: &[Range<u64>],
        gap: u64,
        holds: impl Fn(&Range<u64>) -> bool,
    ) -> Batch {
        let mut order: Vec<usize> = (0..ranges.len()).collect();
        order.sort_unstable_by_key(|&i| ranges[i].start);
        let mut merged: Vec<Merged> = Vec::with_capacity(ranges.len());
        for (k, &i) in order.iter().enumerate() {
            let r = &ranges[i];
            if let Some(m) = merged.last_mut() {
                let both = m.range.start..m.range.end.max(r.end);
                let near = r.start <= m.range.end || (r.start - m.range.end <= gap && holds(&both));
                if near && both.end - both.start <= MAX_MERGED {
                    m.range = both;
                    m.members.end = k + 1;
                    continue;
                }
            }
            merged.push(Merged {
                range: r.clone(),
                members: k..k + 1,
            });
        }
        Batch { order, merged }
    }

    /// The runs of the exact ranges of a metadata read: ranges join as in [`Batch::of`], with
    /// no cap on a run's length; [`spread`] cuts a long run into the requests it is sent as.
    pub(super) fn runs(ranges: &[Range<u64>], gap: u64) -> Batch {
        Batch::merge(ranges, gap, false, u64::MAX)
    }

    fn merge(ranges: &[Range<u64>], gap: u64, blocks: bool, max: u64) -> Batch {
        let mut order: Vec<usize> = (0..ranges.len()).collect();
        order.sort_unstable_by_key(|&i| ranges[i].start);
        let mut merged: Vec<Merged> = Vec::with_capacity(ranges.len());
        let mut useful = 0u64;
        for (k, &i) in order.iter().enumerate() {
            let r = &ranges[i];
            let len = r.end - r.start;
            match merged.last_mut() {
                Some(Merged { range: m, members })
                    if (blocks && r.start <= m.end)
                        || (!blocks && joins_within(m, r, useful, gap, max)) =>
                {
                    m.end = m.end.max(r.end);
                    members.end = k + 1;
                    useful += len;
                }
                _ => {
                    merged.push(Merged {
                        range: r.clone(),
                        members: k..k + 1,
                    });
                    useful = len;
                }
            }
        }
        Batch { order, merged }
    }

    /// The bytes of each of `ranges`, in the order asked, cut from `got`: the reply of each
    /// request of the batch. A reply that does not hold a range of its request is a short read.
    pub(super) fn slices(
        &self,
        ranges: &[Range<u64>],
        got: &[Bytes],
        location: &str,
    ) -> Result<Vec<Bytes>> {
        let mut out = vec![Bytes::new(); ranges.len()];
        for (Merged { range: m, members }, b) in self.merged.iter().zip(got) {
            for &i in &self.order[members.clone()] {
                out[i] = reply_of(m, b, &ranges[i], location)?;
            }
        }
        Ok(out)
    }
}

/// The bytes of `r`, inside the request `m`, from `b`, its reply; a reply that does not hold
/// `r` is a short read.
pub(super) fn reply_of(m: &Range<u64>, b: &Bytes, r: &Range<u64>, location: &str) -> Result<Bytes> {
    let (a, z) = (
        saturating_usize(r.start - m.start),
        saturating_usize(r.end - m.start),
    );
    if z > b.len() {
        return Err(short(location, m, b.len()));
    }
    Ok(b.slice(a..z))
}

/// Least bytes of one request of a run spread over parallel requests ([`spread`]).
pub(super) const SPREAD_PIECE_BYTES: u64 = 2 << 20;

/// Most parallel requests a run is spread over ([`spread`]), within the store's request
/// slots.
pub(super) const SPREAD_REQUESTS: usize = 32;

/// The requests `run` is sent as: the bytes of a run of exact metadata ranges, `members` its
/// ranges clipped to it, by start. A long transfer is bound by the bandwidth of many streams,
/// not of a few long ones (an iSyntax seek table's 2.5 MiB requests, a DICOM walk's
/// windows of 2 MiB), so the run is spread over parallel requests of `piece` bytes at least:
/// the run over `slots` of them (the store's request slots, [`SPREAD_REQUESTS`] at most), and
/// [`SPREAD_PIECE_BYTES`] at least. A request ends where a range ends, once it holds `piece`
/// bytes, so that each range is one request's (no copy), and the next starts where the next
/// range starts (no gap fetched); a stretch over twice `piece` bytes with no such end (a long
/// range) is cut evenly. A rest shorter than `piece` joins the request before it. A run shorter
/// than twice `piece` is one request.
pub(super) fn spread(run: &Range<u64>, members: &[Range<u64>], slots: usize) -> Vec<Range<u64>> {
    let most = wide(slots.clamp(1, SPREAD_REQUESTS));
    let piece = (run.end - run.start).div_ceil(most).max(SPREAD_PIECE_BYTES);
    let mut out: Vec<Range<u64>> = Vec::new();
    let (mut at, mut end) = (run.start, run.start);
    for (i, m) in members.iter().enumerate() {
        end = end.max(m.end);
        let next = members.get(i + 1).map(|n| n.start);
        // no range of the run goes on across `end`
        let clean = next.is_none_or(|n| n >= end);
        if clean && end - at >= piece {
            cut(&mut out, at..end, piece);
            at = next.unwrap_or(end);
        }
    }
    if at < run.end {
        match out.last_mut() {
            Some(last) => last.end = run.end,
            None => out.push(at..run.end),
        }
    }
    out
}

/// `r` as one request, or cut into equal ones of `piece` bytes at least when it holds more
/// than two.
fn cut(out: &mut Vec<Range<u64>>, r: Range<u64>, piece: u64) {
    let len = r.end - r.start;
    let n = if len > piece.saturating_mul(2) {
        len / piece
    } else {
        1
    };
    let step = len.div_ceil(n);
    let mut a = r.start;
    while a < r.end {
        let z = a.saturating_add(step).min(r.end);
        out.push(a..z);
        a = z;
    }
}

/// The one reply of a request for `range`, when it is exactly that long. A back-end may answer
/// another count of replies, a shorter one (the object ends before), or a longer one: none of
/// them is cached, written to disk or sliced.
pub(super) fn exact(mut reply: Vec<Bytes>, range: &Range<u64>, location: &str) -> Result<Bytes> {
    let (Some(b), true) = (reply.pop(), reply.is_empty()) else {
        return Err(Error::Storage(
            StorageError::of(StorageClass::ShortRead, location)
                .with_source("another count of replies than the one range asked"),
        ));
    };
    if wide(b.len()) != range.end - range.start {
        return Err(short(location, range, b.len()));
    }
    Ok(b)
}

/// A reply of `got` bytes for the request `asked`.
#[cold]
pub(super) fn short(location: &str, asked: &Range<u64>, got: usize) -> Error {
    Error::Storage(
        StorageError::of(StorageClass::ShortRead, location).with_source(format!(
            "{got} bytes for the range {}..{}",
            asked.start, asked.end
        )),
    )
}

/// The first of `ranges` that is not a range of an object of `len` bytes, as the error of the
/// read. Offsets come from a file's tables: a range past the end fails the whole batch, as it
/// fails a local read, and nothing is fetched for it.
pub(super) fn within(ranges: &[Range<u64>], len: u64, location: &str) -> Result<()> {
    let Some(r) = ranges.iter().find(|r| r.start > r.end || r.end > len) else {
        return Ok(());
    };
    Err(Error::Corrupt(Corrupt {
        what: CorruptKind::OutOfRange,
        blob: None,
        offset: Some(r.start),
        detail: format!(
            "{location}: read of {} bytes at {} past the end ({len} bytes)",
            r.end.saturating_sub(r.start),
            r.start,
        )
        .into(),
    }))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    const KIB: u64 = 1 << 10;
    const MIB: u64 = 1 << 20;

    /// Ranges read from a copy: near ones together when the bytes between them are there too,
    /// else each with the ranges that touch or overlap it; the order asked does not matter.
    #[rstest]
    #[case::all_there(0..10_000, &[(0..700, 0..4), (5_000..5_100, 4..5)])]
    #[case::a_gap_is_not(0..300, &[(0..200, 0..2), (300..500, 2..3), (600..700, 3..4), (5_000..5_100, 4..5)])]
    #[case::nothing_there(0..0, &[(0..200, 0..2), (300..500, 2..3), (600..700, 3..4), (5_000..5_100, 4..5)])]
    fn held_ranges_are_read_together(
        #[case] there: Range<u64>,
        #[case] want: &[(Range<u64>, Range<usize>)],
    ) {
        let ranges = [300..500, 5_000..5_100, 100..200, 0..150, 600..700];
        let batch = Batch::of_held(&ranges, 100, |r| {
            there.start <= r.start && r.end <= there.end
        });
        let got: Vec<_> = batch
            .merged
            .iter()
            .map(|m| (m.range.clone(), m.members.clone()))
            .collect();
        assert_eq!(got, want);
        assert_eq!(batch.order, [3, 2, 0, 4, 1]);
    }

    /// Reads of a copy hold 8 MiB at most: longer runs of ranges are several reads.
    #[test]
    fn held_ranges_make_reads_of_8_mib_at_most() {
        let ranges = [0..5 * MIB, 5 * MIB..8 * MIB, 8 * MIB..8 * MIB + 10];
        let batch = Batch::of_held(&ranges, 100, |_| true);
        let got: Vec<_> = batch.merged.into_iter().map(|m| m.range).collect();
        assert_eq!(got, [0..8 * MIB, 8 * MIB..8 * MIB + 10]);
    }

    /// Whether a range joins the merged request before it: within the coalescing gap, or
    /// within the request's useful bytes (1 MiB at most), and the merge within 8 MiB.
    #[rstest]
    #[case::at_the_gap(0..100, 100 + 32 * KIB..200_000, 0, 32 * KIB, true)]
    #[case::one_past_the_gap(0..100, 101 + 32 * KIB..200_000, 0, 32 * KIB, false)]
    #[case::useful_bytes_bridge(0..100, 100 + 50_000..200_000, 50_000, 32 * KIB, true)]
    #[case::one_past_the_useful_bytes(0..100, 101 + 50_000..200_000, 50_000, 32 * KIB, false)]
    #[case::useful_capped_at_1_mib(0..100, 100 + MIB..2 * MIB, 10 * MIB, 0, true)]
    #[case::one_past_the_cap(0..100, 101 + MIB..2 * MIB, 10 * MIB, 0, false)]
    #[case::adjacent_no_gap(0..100, 100..200, 0, 0, true)]
    #[case::one_byte_apart_no_gap(0..100, 101..200, 0, 0, false)]
    #[case::overlapping(0..100, 50..80, 0, 0, true)]
    #[case::merge_of_8_mib(0..100, 200..8 * MIB, 0, 32 * KIB, true)]
    #[case::merge_past_8_mib(0..100, 200..8 * MIB + 1, 0, 32 * KIB, false)]
    #[case::inside_a_long_merge(0..8 * MIB, 10..20, 0, 0, true)]
    #[case::merge_from_an_offset(1000..2000, 2000..1000 + 8 * MIB, 0, 0, true)]
    #[case::merge_from_an_offset_past(1000..2000, 2000..1001 + 8 * MIB, 0, 0, false)]
    #[case::empty_range_at_the_end(0..100, 100..100, 0, 0, true)]
    // an unbounded coalescing gap does not overflow
    #[case::unbounded_gap(0..100, 5000..6000, 0, u64::MAX, true)]
    fn ranges_join_merged_requests(
        #[case] m: Range<u64>,
        #[case] r: Range<u64>,
        #[case] useful: u64,
        #[case] gap: u64,
        #[case] join: bool,
    ) {
        assert_eq!(joins(&m, &r, useful, gap), join);
    }

    fn requests(b: &Batch) -> Vec<(Range<u64>, Range<usize>)> {
        b.merged
            .iter()
            .map(|m| (m.range.clone(), m.members.clone()))
            .collect()
    }

    /// The requests of a batch: neighbours within the gap share one, in offset order, whatever
    /// the order asked; with block reads only overlapping ranges do.
    #[rstest]
    #[case::none(&[], false, &[])]
    #[case::one(&[5..9], false, &[(5..9, 0..1)])]
    #[case::neighbours(&[0..10, 20..30, 10_000_000..10_000_010], false, &[(0..30, 0..2), (10_000_000..10_000_010, 2..3)])]
    #[case::unsorted(&[10_000_000..10_000_010, 20..30, 0..10], false, &[(0..30, 0..2), (10_000_000..10_000_010, 2..3)])]
    #[case::at_the_gap(&[0..10, 10 + 32 * KIB..11 + 32 * KIB], false, &[(0..11 + 32 * KIB, 0..2)])]
    #[case::past_the_gap(&[0..10, 11 + 32 * KIB..12 + 32 * KIB], false, &[(0..10, 0..1), (11 + 32 * KIB..12 + 32 * KIB, 1..2)])]
    #[case::inside_another(&[0..100, 50..60], false, &[(0..100, 0..2)])]
    // an empty range is a range like another: within the gap it joins, and the request starts there
    #[case::duplicates_and_empty(&[7..9, 0..0, 7..9, 8..8], false, &[(0..9, 0..4)])]
    #[case::empty_far_away(&[7..9, 5_000_000..5_000_000, 8..8], false, &[(7..9, 0..2), (5_000_000..5_000_000, 2..3)])]
    // the useful bytes of a request add up range after range: 60 KiB of gap is bridged
    // after 70 KiB of ranges, where the first range alone (40 KiB) would not bridge it
    #[case::useful_bytes_add_up(&[0..40_000, 50_000..80_000, 140_000..140_010], false, &[(0..140_010, 0..3)])]
    #[case::useful_bytes_of_one_range_do_not_bridge(&[0..40_000, 100_000..100_010], false, &[(0..40_000, 0..1), (100_000..100_010, 1..2)])]
    #[case::blocks_keep_neighbours_apart(&[0..10, 20..30], true, &[(0..10, 0..1), (20..30, 1..2)])]
    #[case::blocks_merge_overlaps(&[0..10, 5..30, 30..40], true, &[(0..40, 0..3)])]
    fn batches_merge_neighbours(
        #[case] ranges: &[Range<u64>],
        #[case] blocks: bool,
        #[case] want: &[(Range<u64>, Range<usize>)],
    ) {
        let b = Batch::of(ranges, 32 * KIB, blocks);
        assert_eq!(requests(&b), want);
        let mut order = b.order.clone();
        order.sort_unstable();
        assert_eq!(order, (0..ranges.len()).collect::<Vec<_>>());
    }

    /// The requests of a long run of exact metadata ranges: cut where a range ends once a
    /// request holds a piece (2 MiB, or the run over the slots), a long range cut evenly, a
    /// short rest joined to the request before it, gaps at the cuts not asked for.
    #[rstest]
    #[case::short_run(0..3 * MIB, &[0..3 * MIB], 64, &[0..3 * MIB])]
    #[case::twice_the_piece(0..4 * MIB, &[0..4 * MIB], 64, &[0..4 * MIB])]
    #[case::past_twice(0..5 * MIB, &[0..5 * MIB], 64, &[0..5 * MIB / 2, 5 * MIB / 2..5 * MIB])]
    #[case::seek_table(
        0..10 * MIB,
        &[0..5 * MIB / 2, 5 * MIB / 2..5 * MIB, 5 * MIB..15 * MIB / 2, 15 * MIB / 2..10 * MIB],
        64,
        &[0..5 * MIB / 2, 5 * MIB / 2..5 * MIB, 5 * MIB..15 * MIB / 2, 15 * MIB / 2..10 * MIB]
    )]
    #[case::small_ranges_gather(
        0..6 * MIB,
        &[0..MIB, MIB..2 * MIB, 2 * MIB..3 * MIB, 3 * MIB..4 * MIB, 4 * MIB..5 * MIB, 5 * MIB..6 * MIB],
        64,
        &[0..2 * MIB, 2 * MIB..4 * MIB, 4 * MIB..6 * MIB]
    )]
    #[case::rest_joins_the_last(
        0..5 * MIB,
        &[0..2 * MIB, 2 * MIB..4 * MIB, 4 * MIB..5 * MIB],
        64,
        &[0..2 * MIB, 2 * MIB..5 * MIB]
    )]
    #[case::gap_skipped(
        0..5 * MIB,
        &[0..2 * MIB, 2 * MIB + 10..5 * MIB],
        64,
        &[0..2 * MIB, 2 * MIB + 10..5 * MIB]
    )]
    #[case::overlap_not_cut(
        0..6 * MIB,
        &[0..3 * MIB, MIB..4 * MIB, 4 * MIB..6 * MIB],
        64,
        &[0..4 * MIB, 4 * MIB..6 * MIB]
    )]
    #[case::slots(0..12 * MIB, &[0..12 * MIB], 3, &[0..4 * MIB, 4 * MIB..8 * MIB, 8 * MIB..12 * MIB])]
    #[case::one_slot(0..12 * MIB, &[0..12 * MIB], 1, &[0..12 * MIB])]
    #[case::from_an_offset(MIB..6 * MIB, &[MIB..6 * MIB], 64, &[MIB..7 * MIB / 2, 7 * MIB / 2..6 * MIB])]
    fn long_runs_are_spread(
        #[case] run: Range<u64>,
        #[case] members: &[Range<u64>],
        #[case] slots: usize,
        #[case] want: &[Range<u64>],
    ) {
        let got = spread(&run, members, slots);
        assert_eq!(got, want);
        // every member is covered
        for m in members {
            let mut at = m.start;
            for p in &got {
                if p.start <= at && at < p.end {
                    at = p.end.min(m.end);
                }
            }
            assert_eq!(at, m.end, "{m:?}");
        }
    }

    /// At most 32 requests, and the slots' count, whatever the run.
    #[rstest]
    fn spread_requests_are_bounded(
        #[values(MIB, 7 * MIB, 64 * MIB + 3, 1 << 34)] len: u64,
        #[values(1, 5, 32, 64, 1000)] slots: usize,
    ) {
        let members: Vec<Range<u64>> = (0..len.div_ceil(300 * KIB))
            .map(|k| k * 300 * KIB..((k + 1) * 300 * KIB).min(len))
            .collect();
        let got = spread(&(0..len), &members, slots);
        assert!(got.len() <= slots.min(32), "{} requests", got.len());
        assert_eq!(got.iter().map(|p| p.end - p.start).sum::<u64>(), len);
        assert!(got.iter().all(|p| p.end - p.start >= (2 * MIB).min(len)));
    }

    fn pattern(r: Range<u64>) -> Bytes {
        r.map(|i| (i * 31 % 251) as u8).collect::<Vec<u8>>().into()
    }

    /// Every range gets exactly its bytes back from the reply of its request, in the order
    /// asked; a reply that ends before a range is a short read.
    #[test]
    fn replies_are_sliced_back() {
        let ranges = [5000..5010, 20..30, 0..10, 25..25, 5005..5007];
        let b = Batch::of(&ranges, 32 * KIB, false);
        assert_eq!(requests(&b), [(0..5010, 0..5)]);
        let got = b.slices(&ranges, &[pattern(0..5010)], "o").unwrap();
        for (r, bytes) in ranges.iter().zip(&got) {
            assert_eq!(bytes, &pattern(r.clone()), "{r:?}");
        }
        match b.slices(&ranges, &[pattern(0..5009)], "s3://k:secret@b/o?sig=1") {
            Err(Error::Storage(e)) => {
                assert_eq!(e.class, StorageClass::ShortRead);
                assert!(!e.location.contains("secret") && !e.location.contains("sig"));
            }
            other => panic!("{other:?}"),
        }
    }

    /// A reply is taken when it is the one range asked, whole.
    #[rstest]
    #[case::whole(vec![pattern(10..20)], true)]
    #[case::short(vec![pattern(10..19)], false)]
    #[case::long(vec![pattern(10..21)], false)]
    #[case::none(vec![], false)]
    #[case::two(vec![pattern(10..20), pattern(10..20)], false)]
    fn replies_are_exactly_the_range(#[case] reply: Vec<Bytes>, #[case] taken: bool) {
        match exact(reply, &(10..20), "o") {
            Ok(b) => assert!(taken && b == pattern(10..20)),
            Err(Error::Storage(e)) => {
                assert!(!taken);
                assert_eq!(e.class, StorageClass::ShortRead);
            }
            Err(e) => panic!("{e:?}"),
        }
        assert_eq!(exact(vec![Bytes::new()], &(7..7), "o").unwrap(), "");
    }

    /// A range past the end of the object, or ending before it starts, fails the batch with
    /// the other ranges, as a local read past the end fails.
    #[rstest]
    #[case::past_the_end(3 * MIB..3 * MIB + 1, "read of 1 bytes at 3145728 past the end")]
    #[case::starts_past_the_end(40 * MIB..40 * MIB + 100, "read of 100 bytes at 41943040 past")]
    #[case::empty_past_the_end(40 * MIB..40 * MIB, "read of 0 bytes at 41943040 past")]
    #[case::inverted(Range { start: 10, end: 5 }, "read of 0 bytes at 10 past the end")]
    fn ranges_past_the_end_fail(#[case] bad: Range<u64>, #[case] want: &str) {
        let ranges = [0..10, bad.clone(), MIB..MIB + 10];
        match within(&ranges, 3 * MIB, "d") {
            Err(Error::Corrupt(c)) => {
                assert_eq!(
                    (c.what, c.offset),
                    (CorruptKind::OutOfRange, Some(bad.start))
                );
                assert!(c.detail.contains(want), "{}", c.detail);
                assert!(c.detail.ends_with("(3145728 bytes)"), "{}", c.detail);
            }
            other => panic!("{other:?}"),
        }
        assert!(within(&[0..10, 3 * MIB..3 * MIB, 0..3 * MIB], 3 * MIB, "d").is_ok());
        assert!(within(&[], 0, "d").is_ok());
    }
}
