//! The bytes of the tables a read needs: one need round, from the ranges asked to the bytes at
//! hand.

use std::{collections::HashMap, ops::Range, sync::Arc};

use bytes::Bytes;

use crate::core::{
    cursor::{saturating_usize, wide},
    error::{CorruptKind, Result, corrupt},
    io::{Access, Blob, METADATA_BLOCK_BYTES, local_file, read_many},
    plan::{self, PlanError, Tables},
    source::BlobId,
};

/// `r` cut into consecutive ranges of `n` bytes at most (one empty range for an empty `r`).
pub(super) fn windows(r: &Range<u64>, n: u64) -> impl Iterator<Item = Range<u64>> + '_ {
    let n = n.max(1);
    let count = (r.end - r.start).div_ceil(n).max(1);
    (0..count).map(move |k| {
        let a = r.start.saturating_add(k * n).min(r.end);
        a..a.saturating_add(n).min(r.end)
    })
}

/// The bytes of `range` when `blob` holds them all at hand, of exactly its length.
pub(super) fn held(blob: &dyn Blob, range: &Range<u64>) -> Option<Bytes> {
    blob.try_get(range.clone())
        .filter(|b| b.len() as u64 == range.end - range.start)
}

/// `pieces` merged where they overlap or touch, by start.
pub(super) fn stretches<'a>(pieces: impl Iterator<Item = &'a Range<u64>>) -> Vec<Range<u64>> {
    let mut v: Vec<Range<u64>> = pieces.cloned().collect();
    v.sort_unstable_by_key(|r| r.start);
    let mut out: Vec<Range<u64>> = Vec::with_capacity(v.len());
    for r in v {
        match out.last_mut() {
            Some(m) if r.start <= m.end => m.end = m.end.max(r.end),
            _ => out.push(r),
        }
    }
    out
}

/// The bytes of `range`, a scan piece, from the stretch (`stretches`, by start, with their
/// bytes `whole`) holding it: a slice, no copy.
pub(super) fn piece_of(
    stretches: &[Range<u64>],
    whole: &[Option<Bytes>],
    range: &Range<u64>,
) -> Result<Bytes> {
    let k = stretches.partition_point(|s| s.start <= range.start);
    let found = k.checked_sub(1).and_then(|k| {
        let (s, b) = (stretches.get(k)?, whole.get(k)?.as_ref()?);
        let (a, z) = (
            range.start.checked_sub(s.start)?,
            range.end.checked_sub(s.start)?,
        );
        (range.end <= s.end && z <= wide(b.len()))
            .then(|| b.slice(saturating_usize(a)..saturating_usize(z)))
    });
    found.ok_or_else(|| {
        corrupt(
            CorruptKind::Inconsistent,
            "a scan piece outside the stretches read",
        )
    })
}

/// A scan piece from the `parts` its windows were read as. Their blocks are cached now: the
/// piece is a slice of one of them, or put together by the store when it spans several; the
/// windows are put together only when the store let them go meanwhile (a copy of
/// every piece cost a DICOM walk 4 % of its tiles/s and 150 MiB of peak memory).
pub(super) fn of_windows(blob: &dyn Blob, range: &Range<u64>, parts: &[Bytes]) -> Bytes {
    held(blob, range).unwrap_or_else(|| {
        let mut b = Vec::with_capacity(saturating_usize(range.end - range.start));
        for p in parts {
            b.extend_from_slice(p);
        }
        Bytes::from(b)
    })
}

/// The answer of `question`, asked again each time the bytes it misses are read, or another read
/// has built a table it waited for. It is asked at most
/// [`Limits::plan_rounds`](crate::core::limits::Limits::plan_rounds) charged times, and the
/// claims of the tables it was to build are given up when this ends, however it ends.
///
/// # Errors
///
/// Those of `question`, or its tables cannot be read.
pub(super) async fn ask<T>(
    blobs: &[Arc<dyn Blob>],
    tables: &Tables<'_>,
    mut question: impl FnMut(&Tables<'_>) -> std::result::Result<T, PlanError>,
) -> Result<T> {
    let _claims = tables.need_loop();
    loop {
        match question(tables) {
            Ok(answer) => return Ok(answer),
            Err(missing) => bring(blobs, tables, missing).await?,
        }
    }
}

/// Brings what a question missed: the bytes it needs, or the table another read builds.
///
/// # Errors
///
/// That of a question that failed, or its tables cannot be read.
pub(super) async fn bring(
    blobs: &[Arc<dyn Blob>],
    tables: &Tables<'_>,
    missing: PlanError,
) -> Result<()> {
    match missing {
        PlanError::Need(need) => satisfy(blobs, tables, need).await,
        PlanError::Wait(wait) => tables.wait(wait).await,
        PlanError::Fail(e) => Err(e),
    }
}

async fn satisfy(blobs: &[Arc<dyn Blob>], tables: &Tables<'_>, need: plan::Need) -> Result<()> {
    let mut seen: std::collections::HashSet<(u32, u64, u64)> =
        std::collections::HashSet::with_capacity(need.wants.len());
    let mut unique = Vec::with_capacity(need.wants.len());
    for (blob, range) in need.wants {
        // a range named twice (by two pieces, or twice by one) is fetched, pinned and counted
        // once
        if seen.insert((blob.0, range.start, range.end)) {
            unique.push((blob, range));
        }
    }
    // the scan pieces of the last round are dropped, those of this one fitted to the room
    // left; the round is charged unless the pieces as fetched only move scans forward
    let scans = tables
        .begin_round(&mut unique, |wants, scans, room| {
            fit_scans(wants, scans, room);
        })
        .map_err(|err| match err {
            PlanError::Fail(e) => e,
            PlanError::Need(_) | PlanError::Wait(_) => {
                corrupt(CorruptKind::PlanLoop, "a need round returned another need")
            }
        })?;
    // The bytes are counted against `tile_table_bytes` before they are fetched, not after.
    let asked = unique.iter().fold(0u64, |n, (_, r)| {
        n.saturating_add(r.end.saturating_sub(r.start))
    });
    tables.within(asked).map_err(|err| match err {
        PlanError::Fail(e) => e,
        PlanError::Need(_) | PlanError::Wait(_) => {
            corrupt(CorruptKind::PlanLoop, "a limit check asked for tables")
        }
    })?;
    // a scan piece walks bytes the tiles read next (DICOM fragments, restart segments): on a
    // store it is asked for in ranges the store reads through its blocks and keeps
    // whole; any other range, and any range of a local file
    // (nothing keeps its blocks), as it is
    let mut grouped: HashMap<u32, Vec<(Range<u64>, bool)>> = HashMap::new();
    for ((blob, range), scan) in unique.iter().zip(&scans) {
        grouped
            .entry(blob.0)
            .or_default()
            .push((range.clone(), scan.is_some()));
    }
    let mut fetched: HashMap<(u32, u64, u64), Bytes> = HashMap::new();
    for (blob_id, wanted) in grouped {
        let Some(blob) = blobs.get(saturating_usize(u64::from(blob_id))) else {
            return Err(corrupt(
                CorruptKind::OutOfRange,
                format!("blob {blob_id} is not one of this slide's blobs"),
            ));
        };
        let windowed = wanted.iter().any(|(_, scan)| *scan) && !local_file(blob.as_ref());
        // the scan pieces of a store, as stretches of the pieces that overlap or touch (a scan
        // resumes from the last row it kept): each stretch read once, in windows, put together
        // once, and every piece a slice of it, as the store's blocks served such a round
        let stretches = if windowed {
            stretches(wanted.iter().filter(|(_, scan)| *scan).map(|(r, _)| r))
        } else {
            Vec::new()
        };
        let mut ranges = Vec::with_capacity(wanted.len());
        let mut spans = Vec::with_capacity(wanted.len());
        let mut whole: Vec<Option<Bytes>> = Vec::with_capacity(stretches.len());
        let mut cut = Vec::with_capacity(stretches.len());
        for s in &stretches {
            let first = ranges.len();
            // a stretch whose blocks are all cached: a slice of its block when it lies in one
            let at_hand = held(blob.as_ref(), s);
            if at_hand.is_none() {
                ranges.extend(windows(s, METADATA_BLOCK_BYTES));
            }
            whole.push(at_hand);
            cut.push(first..ranges.len());
        }
        for (range, scan) in &wanted {
            let first = ranges.len();
            if !(*scan && windowed) {
                ranges.push(range.clone());
            }
            spans.push(first..ranges.len());
        }
        let got = match read_many(blob.as_ref(), &ranges, Access::Metadata).await {
            Ok(got) => got,
            Err(e) => return Err(tables.fail_claims(e)),
        };
        for ((s, w), c) in stretches.iter().zip(&mut whole).zip(cut) {
            if w.is_none() {
                *w = Some(match &got[c] {
                    [one] => one.clone(),
                    parts => of_windows(blob.as_ref(), s, parts),
                });
            }
        }
        for ((range, scan), span) in wanted.into_iter().zip(spans) {
            let bytes = if scan && windowed {
                piece_of(&stretches, &whole, &range)?
            } else {
                match &got[span] {
                    [one] => one.clone(),
                    _ => {
                        return Err(corrupt(
                            CorruptKind::Inconsistent,
                            "a table range was read as another count of ranges",
                        ));
                    }
                }
            };
            fetched.insert((blob_id, range.start, range.end), bytes);
        }
    }
    for ((blob, range), scan) in unique.into_iter().zip(scans) {
        let Some(bytes) = fetched.get(&(blob.0, range.start, range.end)).cloned() else {
            return Err(corrupt(
                CorruptKind::Inconsistent,
                "a table range was fetched and then missing",
            ));
        };
        let kept = if scan.is_some() {
            // held for the next call only, never remembered: the scan keeps what it finds
            tables.hold(blob, range, bytes)
        } else {
            tables.pin(blob, range.clone(), bytes.clone()).map(|()| {
                tables.remember(blob, range, bytes);
            })
        };
        kept.map_err(|err| match err {
            PlanError::Fail(e) => e,
            PlanError::Need(_) | PlanError::Wait(_) => {
                corrupt(CorruptKind::PlanLoop, "pinning a table asked for another")
            }
        })?;
    }
    Ok(())
}

/// Shortens the scan pieces of a round (`scans`: the range missed in each, `None` for the other
/// wants) so that the round fits `room` bytes of tables: the room left after the other wants is
/// shared among the pieces in proportion to what each asked past its least, the end of the
/// range it missed. A piece keeps its start and is cut to whole lengths of its missed range from
/// there (the scan reads that much at a time), never to end before the missed range does. When
/// the leasts do not fit together, the round serves the pieces whose least fits seven eighths
/// of the room, in order (the rest is left for the tables the served scans build from their
/// pieces while those are held), and leaves the others out: their scans ask again in a later
/// round, from where they were. When not one fits, they are asked as their least and the limit
/// check fails.
pub(super) fn fit_scans(
    wants: &mut Vec<(BlobId, Range<u64>)>,
    scans: &mut Vec<Option<Range<u64>>>,
    room: u64,
) {
    let len = |r: &Range<u64>| r.end.saturating_sub(r.start);
    // where each scan piece may end at the earliest: past its missed range, and not empty
    let least = |r: &Range<u64>, m: &Range<u64>| m.end.max(r.start.saturating_add(1)).min(r.end);
    let (mut other, mut floor) = (0u64, 0u64);
    for ((_, r), scan) in wants.iter().zip(scans.iter()) {
        match scan {
            Some(m) => floor = floor.saturating_add(least(r, m) - r.start),
            None => other = other.saturating_add(len(r)),
        }
    }
    let room = room.saturating_sub(other);
    // when the leasts do not fit together, an eighth of the room is left for the tables the
    // served scans build from their pieces while those are held
    let room = if floor > room { room - room / 8 } else { room };
    // the pieces whose least fits what the ones before them left
    let mut left = room;
    let keep: Vec<bool> = wants
        .iter()
        .zip(scans.iter())
        .map(|((_, r), scan)| match scan {
            Some(m) => {
                let least = least(r, m) - r.start;
                let fits = least <= left;
                if fits {
                    left -= least;
                }
                fits
            }
            None => true,
        })
        .collect();
    let served = keep
        .iter()
        .zip(scans.iter())
        .any(|(&k, s)| k && s.is_some());
    if served && keep.contains(&false) {
        let mut k = keep.iter();
        wants.retain(|_| k.next() == Some(&true));
        let mut k = keep.iter();
        scans.retain(|_| k.next() == Some(&true));
    }
    let (mut asked, mut floor) = (0u64, 0u64);
    for ((_, r), scan) in wants.iter().zip(scans.iter()) {
        if let Some(m) = scan {
            asked = asked.saturating_add(len(r));
            floor = floor.saturating_add(least(r, m) - r.start);
        }
    }
    let slack = asked - floor;
    if asked <= room || slack == 0 {
        return;
    }
    let spare = room.saturating_sub(floor);
    for ((_, r), scan) in wants.iter_mut().zip(scans.iter()) {
        let Some(m) = scan else { continue };
        let min_end = least(r, m);
        // spare <= slack: the share is at most what the piece asked past its least
        let share = u128::from(r.end - min_end) * u128::from(spare) / u128::from(slack);
        let n = (min_end - r.start).saturating_add(u64::try_from(share).unwrap_or(u64::MAX));
        let unit = len(m).max(1);
        r.end = r.start + (n / unit * unit).max(min_end - r.start);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bytes::Bytes;

    use super::{fit_scans, of_windows, piece_of, stretches, windows};
    use crate::core::{
        chunk::SlideId,
        io::{Access, Blob, METADATA_BLOCK_BYTES, MemBlob},
        plan::{PlanError, Tables},
        source::BlobId,
    };

    /// A piece inside an earlier one does not shorten its stretch.
    #[test]
    #[allow(
        clippy::single_range_in_vec_init,
        reason = "the stretches of the pieces: one range"
    )]
    fn contained_piece_keeps_the_stretch() {
        let pieces = [0..100, 10..20, 30..40, 100..101];
        assert_eq!(stretches(pieces.iter()), [0..101]);
    }

    /// Objects in memory behind a store, each with its own entity tag.
    struct Objects(Vec<(&'static str, Bytes)>);

    impl Objects {
        fn find(&self, key: &str) -> crate::core::error::Result<&Bytes> {
            self.0
                .iter()
                .find(|(k, _)| key.ends_with(k))
                .map(|(_, b)| b)
                .ok_or_else(|| crate::core::error::Error::NotFound { path: key.into() })
        }

        fn meta(&self, key: &str) -> crate::core::error::Result<crate::store::ObjectMeta> {
            let b = self.find(key)?;
            Ok(crate::store::ObjectMeta {
                len: b.len() as u64,
                version: crate::store::object_version(Some(&format!("\"{key}\"")), b.len() as u64),
            })
        }
    }

    impl crate::store::Backend for Objects {
        fn head<'a>(
            &'a self,
            key: &'a str,
        ) -> crate::core::io::BoxFut<'a, crate::core::error::Result<crate::store::ObjectMeta>>
        {
            Box::pin(std::future::ready(self.meta(key)))
        }

        fn open<'a>(
            &'a self,
            key: &'a str,
            first: u64,
            _: Option<&'a crate::core::io::Version>,
        ) -> crate::core::io::BoxFut<'a, crate::core::error::Result<crate::store::Opened>> {
            let got = self.meta(key).and_then(|meta| {
                let b = self.find(key)?;
                let n = (first as usize).min(b.len());
                Ok(crate::store::Opened::Fresh {
                    meta,
                    first: b.slice(..n),
                })
            });
            Box::pin(std::future::ready(got))
        }

        fn get_ranges<'a>(
            &'a self,
            key: &'a str,
            _: Option<&'a crate::core::io::Version>,
            ranges: &'a [std::ops::Range<u64>],
        ) -> crate::core::io::BoxFut<'a, crate::core::error::Result<Vec<Bytes>>> {
            let got = self.find(key).map(|b| {
                ranges
                    .iter()
                    .map(|r| b.slice(r.start as usize..r.end as usize))
                    .collect()
            });
            Box::pin(std::future::ready(got))
        }

        fn list<'a>(
            &'a self,
            _: &'a str,
            _: usize,
        ) -> crate::core::io::BoxFut<'a, crate::core::error::Result<Vec<crate::core::io::Entry>>>
        {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }
    }

    /// A scan stretch of blob 1 is read from blob 1, also when blob 0 of
    /// the same store holds other bytes at the same offsets in its cached blocks (the files of
    /// a DICOM series or a MIRAX slide): nothing of blob 1 is cached, so its windows are read
    /// and the stretch is put together from its own blocks.
    #[test]
    fn a_stretch_is_read_from_its_own_blob() {
        use crate::{
            core::{io::read, plan::MetaCache, task::block_on},
            store::{Store, StoreOptions},
        };

        const MIB: u64 = 1 << 20;
        let len = 3 * MIB;
        let zero: Bytes = (0..len).map(|i| (i % 7) as u8).collect::<Vec<u8>>().into();
        let one: Bytes = (0..len)
            .map(|i| (i % 251) as u8 ^ 0x5a)
            .collect::<Vec<u8>>()
            .into();
        let objects = Arc::new(Objects(vec![("zero", zero.clone()), ("one", one.clone())]));
        let store = Store::new(
            StoreOptions::default(),
            crate::core::limits::Limits::default(),
            super::super::checks::CountSpawn::new(),
        )
        .unwrap();
        let dir = store.dir(objects, "");
        let blobs: Vec<Arc<dyn Blob>> = vec![
            block_on(dir.open("zero")).unwrap(),
            block_on(dir.open("one")).unwrap(),
        ];
        // the block at 1 MiB of blob 0, cached by a short metadata read
        block_on(read(&*blobs[0], MIB + 10..MIB + 20, Access::Metadata)).unwrap();
        let piece = MIB + 100..MIB + (300 << 10) + 7;
        let meta = MetaCache::new(1 << 30);
        let limits = crate::core::limits::Limits::default();
        let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
        let b = BlobId(1);
        let Err(PlanError::Need(need)) = t.scan_bytes(b, piece.clone()) else {
            panic!("at hand before the round");
        };
        block_on(super::satisfy(&blobs, &t, need)).unwrap();
        let got = t.scan_bytes(b, piece.clone()).ok().unwrap();
        let want = one.slice(piece.start as usize..piece.end as usize);
        assert!(got == want, "not blob 1's bytes");
    }

    /// The scan pieces of a round that overlap or touch (a scan resuming from the
    /// last row it kept) are one stretch, read and put together once; each piece is a slice
    /// of it, not a copy of its own.
    #[test]
    fn overlapping_scan_pieces_are_slices_of_one_stretch() {
        let pieces = [30..40, 0..10, 5..20, 40..50, 60..61];
        assert_eq!(stretches(pieces.iter()), [0..20, 30..50, 60..61]);
        let s = stretches(pieces.iter());
        let whole: Vec<Option<Bytes>> = s
            .iter()
            .map(|r| {
                Some(Bytes::from(
                    (r.start..r.end).map(|i| i as u8).collect::<Vec<u8>>(),
                ))
            })
            .collect();
        for p in &pieces {
            let got = piece_of(&s, &whole, p).unwrap();
            assert_eq!(
                &got[..],
                &(p.start..p.end).map(|i| i as u8).collect::<Vec<u8>>()[..]
            );
            let k = s
                .iter()
                .position(|r| r.start <= p.start && p.end <= r.end)
                .unwrap();
            let base = whole[k].as_ref().unwrap().as_ptr() as usize;
            assert_eq!(
                got.as_ptr() as usize,
                base + (p.start - s[k].start) as usize,
                "a copy"
            );
        }
        assert!(
            piece_of(&s, &whole, &(15..35)).is_err(),
            "across two stretches"
        );
    }

    /// A scan piece read in windows is the blob's own bytes once the blob holds it
    /// at hand (a store's cached block), not a copy of its windows; put together from the
    /// windows only when the blob does not hold it.
    #[test]
    fn a_piece_read_in_windows_is_not_copied() {
        let at_hand = MemBlob::new((0..300u32 << 10).map(|i| i as u8).collect::<Vec<u8>>());
        let range = 1000..(200 << 10) + 7;
        let parts: Vec<Bytes> = windows(&range, METADATA_BLOCK_BYTES)
            .map(|w| at_hand.try_get(w).unwrap())
            .collect();
        assert_eq!(parts.len(), 4);
        let held = at_hand.try_get(range.clone()).unwrap();
        let got = of_windows(&at_hand, &range, &parts);
        assert_eq!(got, held);
        assert_eq!(got.as_ptr(), held.as_ptr(), "a copy");
        // a blob that holds nothing at hand: the windows put together
        struct Gone(MemBlob);
        impl Blob for Gone {
            fn len(&self) -> u64 {
                self.0.len()
            }
            fn version(&self) -> Option<crate::core::io::Version> {
                None
            }
            fn try_get(&self, _: std::ops::Range<u64>) -> Option<Bytes> {
                None
            }
            fn get<'a>(
                &'a self,
                ranges: &'a [std::ops::Range<u64>],
                why: Access,
            ) -> crate::core::io::BoxFut<'a, crate::core::error::Result<Vec<Bytes>>> {
                self.0.get(ranges, why)
            }
        }
        let gone = Gone(MemBlob::new(held.to_vec()));
        assert_eq!(of_windows(&gone, &range, &parts), held);
    }

    /// The scan pieces of a round share the room left by the other wants
    /// in proportion to what each asked past its missed range, cut to whole lengths of that
    /// range from their start, never short of it; a round that fits is left alone.
    #[test]
    fn scan_pieces_share_the_room_of_a_round() {
        let b = BlobId(0);
        let fit = |wants: &[(u64, u64)], scans: &[Option<(u64, u64)>], room: u64| {
            let mut w: Vec<_> = wants.iter().map(|&(s, e)| (b, s..e)).collect();
            let mut m: Vec<_> = scans.iter().map(|m| m.map(|(s, e)| s..e)).collect();
            fit_scans(&mut w, &mut m, room);
            w.into_iter()
                .map(|(_, r)| (r.start, r.end))
                .collect::<Vec<_>>()
        };
        let three = [(0, 600), (1000, 1600), (2000, 2600)];
        let missed = [Some((0, 100)), Some((1000, 1100)), Some((2000, 2100))];
        assert_eq!(fit(&three, &missed, 1800), three, "fits");
        // 700 spare over the misses, 233 each, cut to 100s
        assert_eq!(
            fit(&three, &missed, 1000),
            [(0, 300), (1000, 1300), (2000, 2300)]
        );
        assert_eq!(
            fit(&three, &missed, 10),
            [(0, 100), (1000, 1100), (2000, 2100)],
            "never short of the missed range"
        );
        // The misses do not fit together; the first two do and are served,
        // sharing what is left, the third waits for a later round
        assert_eq!(fit(&three, &missed, 250), [(0, 100), (1000, 1100)]);
        // a later piece whose miss fits is served after one that does not
        assert_eq!(
            fit(
                &[(0, 600), (1000, 1050)],
                &[Some((0, 300)), Some((1000, 1050))],
                100
            ),
            [(1000, 1050)]
        );
        // the other wants always stay: with no room for a piece, nothing is left out
        assert_eq!(
            fit(&[(0, 50), (100, 200)], &[None, Some((100, 200))], 120),
            [(0, 50), (100, 200)]
        );
        // a table range takes its room first; a piece that starts before its miss keeps
        // the bytes up to it
        assert_eq!(
            fit(
                &[(0, 50), (100, 1100), (5000, 6000)],
                &[None, Some((400, 500)), Some((5000, 5100))],
                1050
            ),
            [(0, 50), (100, 700), (5000, 5400)]
        );
    }

    /// A piece that starts before its miss, by a length that is not a
    /// whole number of misses, still ends past the miss; pieces that cannot shrink and do not
    /// fit are left as they are (the limit check fails), without a panic.
    #[test]
    fn a_scan_piece_ends_past_its_miss_and_unfit_pieces_stay() {
        let b = BlobId(0);
        let fit = |wants: &[(u64, u64)], scans: &[Option<(u64, u64)>], room: u64| {
            let mut w: Vec<_> = wants.iter().map(|&(s, e)| (b, s..e)).collect();
            let mut m: Vec<_> = scans.iter().map(|m| m.map(|(s, e)| s..e)).collect();
            fit_scans(&mut w, &mut m, room);
            w.into_iter()
                .map(|(_, r)| (r.start, r.end))
                .collect::<Vec<_>>()
        };
        let got = fit(
            &[(150, 1150), (5000, 6000)],
            &[Some((400, 500)), Some((5000, 5100))],
            500,
        );
        assert!(got[0].1 >= 500 && got[1].1 >= 5100, "{got:?}");
        assert!(got[0].1 - got[0].0 + got[1].1 - got[1].0 <= 500, "{got:?}");
        let tight = [(0, 100), (200, 300)];
        assert_eq!(fit(&tight, &[Some((0, 100)), Some((200, 300))], 50), tight);
    }
}
