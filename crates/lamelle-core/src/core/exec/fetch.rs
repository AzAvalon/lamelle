//! The bytes of a read's stored chunks: one request per blob, whoever the chunks are for.

use std::ops::Range;

use bytes::Bytes;
use futures_util::future::join_all;

use super::{read::ReadJob, unit::Item};
use crate::core::{
    cursor::saturating_usize,
    error::{CorruptKind, Result, corrupt},
    io::{Access, read_many},
};

/// Fetches every located chunk not fetched yet, the read's items and their stored inputs. Each
/// gets its parts, one per range of its location: a location of no ranges (an iSyntax tile
/// without codeblocks) gets none and is decoded as it is. Left unfetched, its claim would never
/// be published, and a piece of the same read waiting on that chunk would wait forever
/// (invariant I5).
/// A chunk's parts as they are fetched: a slot per range.
pub(super) type Parts = Vec<Option<Bytes>>;

/// The bytes one blob is asked for in one batch from which its ranges are looked over for those
/// it would give several times: a read of a few chunks asks for less and pays nothing.
pub(super) const SHARED_FROM: u64 = 16 << 20;

/// How many times over the ranges of such a batch may cover the bytes they name, identical ranges
/// counted once. The chunks of a file do not overlap, or by the few bytes a writer rounds up; a
/// source that copies (a store, a file not mapped) allocates each range it is asked for.
pub(super) const OVERLAP: u64 = 4;

pub(super) async fn fetch(job: &ReadJob<'_>, access: Access, items: &mut [Item]) -> Result<bool> {
    enum At {
        Item(usize, usize),
        Input(usize, usize),
    }
    // what each range fetched is for: a chunk's slot (an index in `item_parts` or
    // `input_parts`) and its range there, and where it is in its blob's request (`asks`)
    let mut wants: Vec<(At, usize, usize)> = Vec::new();
    // the parts of each chunk fetched, a slot per range: by item, and by (item, input)
    let mut item_parts: Vec<(usize, Parts)> = Vec::new();
    let mut input_parts: Vec<((usize, usize), Parts)> = Vec::new();
    // one request per blob: its ranges in the order wanted (a read names one blob or a few)
    let mut asks: Vec<(u32, Vec<Range<u64>>)> = Vec::new();
    let mut ask = |blob: u32, range: Range<u64>| -> (usize, usize) {
        let a = match asks.iter().position(|(b, _)| *b == blob) {
            Some(a) => a,
            None => {
                asks.push((blob, Vec::new()));
                asks.len() - 1
            }
        };
        asks[a].1.push(range);
        (a, asks[a].1.len() - 1)
    };
    for (i, item) in items.iter().enumerate() {
        if item.ready.is_some() {
            continue;
        }
        if let Some(stored) = &item.stored
            && stored.parts.is_none()
            && let Some(loc) = &stored.loc
        {
            let k = item_parts.len();
            item_parts.push((i, vec![None; loc.ranges.len()]));
            for (r, range) in loc.ranges.iter().cloned().enumerate() {
                let (a, n) = ask(loc.blob.0, range);
                wants.push((At::Item(k, r), a, n));
            }
        }
        if let Some(dv) = &item.derived
            && let Some(inputs) = &dv.inputs
        {
            for (j, inp) in inputs.iter().enumerate() {
                // A waiter does not fetch the chunk another read owns. Fetching it
                // would decode it too, so a shared input would be produced twice.
                if inp.ready.is_some() || inp.parts.is_some() || inp.waiter.is_some() {
                    continue;
                }
                if let Some(loc) = &inp.loc {
                    let k = input_parts.len();
                    input_parts.push(((i, j), vec![None; loc.ranges.len()]));
                    for (r, range) in loc.ranges.iter().cloned().enumerate() {
                        let (a, n) = ask(loc.blob.0, range);
                        wants.push((At::Input(k, r), a, n));
                    }
                }
            }
        }
    }
    if item_parts.is_empty() && input_parts.is_empty() {
        return Ok(false);
    }
    // chunks may name the same bytes (one blank tile stored once): past `SHARED_FROM` each range
    // is asked for once, and `places` holds, by blob, where each one wanted is in the request
    let mut places: Vec<Vec<usize>> = Vec::new();
    for (blob_id, ranges) in &mut asks {
        let mut place = Vec::new();
        let bytes = |ranges: &[Range<u64>]| {
            ranges
                .iter()
                .fold(0u64, |sum, r| sum.saturating_add(r.end - r.start))
        };
        if ranges.len() > 1 && bytes(ranges) > SHARED_FROM {
            let mut order: Vec<usize> = (0..ranges.len()).collect();
            order.sort_unstable_by_key(|&i| (ranges[i].start, ranges[i].end));
            let mut once: Vec<Range<u64>> = Vec::new();
            place.resize(ranges.len(), 0);
            // the bytes named, each counted once, and the end of those counted
            let (mut named, mut upto) = (0u64, 0u64);
            for i in order {
                let r = &ranges[i];
                if once.last() != Some(r) {
                    named += r.end.saturating_sub(upto.max(r.start));
                    upto = upto.max(r.end);
                    once.push(r.clone());
                }
                place[i] = once.len() - 1;
            }
            let asked = bytes(&once);
            if asked > named.saturating_mul(OVERLAP) {
                return Err(corrupt(
                    CorruptKind::Inconsistent,
                    format!(
                        "chunks of a read ask blob {blob_id} for {asked} bytes in ranges that \
                         overlap, of {named} bytes"
                    ),
                ));
            }
            // nothing named twice: asked for in the order wanted
            if once.len() < ranges.len() {
                *ranges = once;
            } else {
                place.clear();
            }
        }
        places.push(place);
    }
    let mut blobs = Vec::with_capacity(asks.len());
    for (blob_id, _) in &asks {
        let Some(blob) = job
            .slide
            .desc
            .blobs
            .get(saturating_usize(u64::from(*blob_id)))
        else {
            return Err(corrupt(
                CorruptKind::OutOfRange,
                format!("blob {blob_id} is not one of this slide's blobs"),
            ));
        };
        blobs.push(blob.as_ref());
    }
    // One request batch per blob, all in the air together: a read over several data files
    // (MIRAX) waits for the slowest, not for their sum.
    let replies = join_all(
        asks.iter()
            .zip(&blobs)
            .map(|((_, ranges), blob)| read_many(*blob, ranges, access)),
    )
    .await;
    let mut got = Vec::with_capacity(replies.len());
    for bytes in replies {
        got.push(bytes?);
    }
    for (at, a, n) in wants {
        let n = places.get(a).and_then(|p| p.get(n)).copied().unwrap_or(n);
        let bytes = got.get(a).and_then(|b| b.get(n)).cloned().ok_or_else(|| {
            corrupt(
                CorruptKind::Inconsistent,
                "a chunk range was fetched and then missing",
            )
        })?;
        let slot = match at {
            At::Item(k, r) => item_parts.get_mut(k).and_then(|(_, p)| p.get_mut(r)),
            At::Input(k, r) => input_parts.get_mut(k).and_then(|(_, p)| p.get_mut(r)),
        };
        if let Some(slot) = slot {
            *slot = Some(bytes);
        }
    }
    for (i, parts) in item_parts {
        if let Some(stored) = items[i].stored.as_mut() {
            stored.parts = Some(parts.into_iter().flatten().collect());
        }
    }
    for ((i, j), parts) in input_parts {
        if let Some(inp) = items[i]
            .derived
            .as_mut()
            .and_then(|d| d.inputs.as_mut())
            .and_then(|inps| inps.get_mut(j))
        {
            inp.parts = Some(parts.into_iter().flatten().collect());
        }
    }
    Ok(true)
}
