//! The long ranges of a metadata read: exactly their bytes, in parallel requests.

use std::ops::Range;

use bytes::Bytes;
use futures_util::future::try_join_all;

use crate::{
    core::{
        cursor::{saturating_usize, wide},
        error::{Error, Result},
        io::Access,
    },
    store::{
        blob::RemoteBlob,
        blocks::Blocks,
        flights::Part,
        request::{Batch, short, spread},
    },
};

impl RemoteBlob {
    /// The long ranges of a metadata read (over [`META_BLOCK_BYTES`] each), exactly: nothing
    /// is kept in the block cache. Ranges join into runs as exact ranges do, a run without a
    /// cap on its length. A run is served from disk or from its blocks when it is all there
    /// (an earlier read, a prefetch, the blocks of a replayed open), and joins its blocks'
    /// flights when they are all cached or on their way. Otherwise the cached blocks at its
    /// ends are taken off and the rest is sent as parallel requests ([`spread`]), each a flight
    /// of exact bytes ([`Self::exact`]): the reads asking the same bytes at once share it, and
    /// it goes through the disk tier and the request slots as any request.
    pub(super) async fn exact_metadata(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>> {
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        let policy = self.policy();
        let at = Blocks::of(self.id, &policy);
        let batch = Batch::runs(ranges, policy.merge_gap);
        let slots = self.store.limiter.slots_of_one();
        let disk = self.target.disk.as_deref();
        let plans: Vec<Run> = batch
            .merged
            .iter()
            .map(|q| {
                let r = &q.range;
                if let Some(d) = disk
                    && let Some(Ok(Some(b))) = d.read_nowait(std::slice::from_ref(r)).pop()
                {
                    return Run::Ready(b);
                }
                if let Some(b) = self.store.blocks.range(at.id, at.block, self.len, r) {
                    return Run::Ready(b);
                }
                if self.held_or_flying(at, r)
                    && let Some(parts) = self
                        .blocks_of(at, std::slice::from_ref(r), Access::Metadata)
                        .pop()
                        .flatten()
                {
                    return Run::Blocks(parts);
                }
                let (head, rest, tail) = self.cached_ends(at, r);
                let members: Vec<Range<u64>> = batch.order[q.members.clone()]
                    .iter()
                    .map(|&i| ranges[i].start.max(rest.start)..ranges[i].end.min(rest.end))
                    .filter(|m| m.start < m.end)
                    .collect();
                let pieces = if rest.is_empty() {
                    Vec::new()
                } else {
                    spread(&rest, &members, slots)
                };
                Run::Pieces { head, pieces, tail }
            })
            .collect();
        // every request of the read is awaited together: each sends when first polled
        let runs = batch.merged.iter().zip(plans).map(|(q, plan)| async move {
            let start = q.range.start;
            Ok::<_, Error>(match plan {
                Run::Ready(b) => vec![(start, b)],
                Run::Blocks(parts) => {
                    vec![(
                        start,
                        self.request(q.range.clone(), Some((at, parts))).await?,
                    )]
                }
                Run::Pieces { head, pieces, tail } => {
                    let got = try_join_all(pieces.iter().map(|p| self.exact(p.clone()))).await?;
                    let mut segs = Vec::with_capacity(got.len() + 2);
                    if let Some(h) = head {
                        segs.push((start, h));
                    }
                    segs.extend(pieces.iter().map(|p| p.start).zip(got));
                    if let Some(t) = tail {
                        segs.push((q.range.end - wide(t.len()), t));
                    }
                    segs
                }
            })
        });
        let got = try_join_all(runs).await?;
        let key = &self.target.key;
        let mut out = vec![Bytes::new(); ranges.len()];
        for (q, segs) in batch.merged.iter().zip(&got) {
            for &i in &batch.order[q.members.clone()] {
                out[i] = from_segments(&ranges[i], segs, key)?;
            }
        }
        Ok(out)
    }
}

/// How a run of an exact metadata read gets its bytes.
enum Run {
    /// All of it, from disk or from cached blocks.
    Ready(Bytes),
    /// From its blocks, cached or on their way.
    Blocks(Vec<Part>),
    /// The cached blocks at its ends, and the requests for the rest.
    Pieces {
        head: Option<Bytes>,
        pieces: Vec<Range<u64>>,
        tail: Option<Bytes>,
    },
}

/// The bytes of `r` from `segs`, the bytes of a run by start (each at its offset, none
/// overlapping): a slice of the one holding `r`, else a copy of the parts of those it crosses.
/// Bytes of `r` that no part holds are a short read.
fn from_segments(r: &Range<u64>, segs: &[(u64, Bytes)], location: &str) -> Result<Bytes> {
    let end_of = |(at, b): &(u64, Bytes)| at.saturating_add(wide(b.len()));
    if let Some(seg) = segs.iter().find(|s| s.0 <= r.start && r.end <= end_of(s)) {
        let a = saturating_usize(r.start - seg.0);
        return Ok(seg.1.slice(a..a + saturating_usize(r.end - r.start)));
    }
    let mut out = Vec::new();
    let mut pos = r.start;
    for s in segs {
        let end = end_of(s);
        if end <= pos || s.0 >= r.end {
            continue;
        }
        if s.0 > pos {
            break;
        }
        if out.is_empty() {
            // every part is in memory already: no larger than what the replies hold
            out.reserve_exact(saturating_usize(r.end - r.start));
        }
        let a = saturating_usize(pos - s.0);
        let z = saturating_usize(end.min(r.end) - s.0);
        out.extend_from_slice(&s.1[a..z]);
        pos = end.min(r.end);
    }
    if pos != r.end {
        return Err(short(location, r, out.len()));
    }
    Ok(Bytes::from(out))
}
