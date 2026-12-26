//! The reads of a file in a store. One path, two modes chosen by the file's policy: reads that
//! fetch the blocks holding their bytes, kept in the block cache, and reads that fetch exactly
//! their bytes. Where the bytes come from is decided in `source`.

mod metadata;
mod prefetch;
mod source;
mod spare;
#[cfg(test)]
mod tests;

use std::ops::Range;

use bytes::Bytes;
use futures_util::future::{try_join, try_join_all};

use self::source::{Source, send};
use super::{
    blob::RemoteBlob,
    flights::{Part, assemble},
    request::{reply_of, within},
};
use crate::core::{
    error::{Error, Limit, Result},
    io::{Access, METADATA_BLOCK_BYTES},
};

/// The bytes of each of `members` (indices into `ranges`) of the request `m`, whose blocks of
/// `chunk` bytes from the one holding `m.start` are `parts`: a slice of its block when a range
/// lies in one, else put together from its own blocks only. `None` when a block failed or is
/// short: the request is then read as one.
async fn apart(
    ranges: &[Range<u64>],
    members: &[usize],
    m: &Range<u64>,
    chunk: u64,
    parts: &[Part],
) -> Option<Vec<Bytes>> {
    send(parts).await;
    let mut got = Vec::with_capacity(parts.len());
    for p in parts {
        got.push(match p {
            Ok(b) => b.clone(),
            Err(f) => f.clone().await.ok()?,
        });
    }
    let first = m.start / chunk;
    let mut out = Vec::with_capacity(members.len());
    for &i in members {
        let r = &ranges[i];
        if r.is_empty() {
            out.push(Bytes::new());
            continue;
        }
        let k0 = usize::try_from(r.start / chunk - first).ok()?;
        let k1 = usize::try_from((r.end - 1) / chunk - first).ok()?;
        let own: Vec<Part> = got.get(k0..=k1)?.iter().cloned().map(Ok).collect();
        out.push(assemble(r, chunk, own).await.ok()?);
    }
    Some(out)
}

impl RemoteBlob {
    /// Fetches many ranges concurrently. Ranges at most the policy's gap apart share a
    /// request. Files with block reads, and the metadata ranges of [`METADATA_BLOCK_BYTES`] at
    /// most, fetch the blocks holding the ranges instead (only overlapping ranges merge), and
    /// so do ranges whose blocks an earlier read brought in. Longer metadata ranges are read
    /// exactly ([`Self::exact_metadata`]). Results are slices of the replies (no copy, except
    /// requests across blocks).
    pub(super) async fn fetch_ranges(
        &self,
        ranges: &[Range<u64>],
        why: Access,
    ) -> Result<Vec<Bytes>> {
        self.check(ranges)?;
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        if why != Access::Metadata {
            return self.fetch_batch(ranges, why).await;
        }
        for r in ranges {
            self.ra.read_as_metadata(r);
        }
        let large = |r: &Range<u64>| r.end - r.start > METADATA_BLOCK_BYTES;
        if !ranges.iter().any(large) {
            return self.fetch_batch(ranges, why).await;
        }
        // the long ranges exactly, the others through blocks, all sent together
        let (long, short): (Vec<usize>, Vec<usize>) =
            (0..ranges.len()).partition(|&i| large(&ranges[i]));
        let pick =
            |ix: &[usize]| -> Vec<Range<u64>> { ix.iter().map(|&i| ranges[i].clone()).collect() };
        let (long_ranges, short_ranges) = (pick(&long), pick(&short));
        let (got_long, got_short) = try_join(
            self.exact_metadata(&long_ranges),
            self.fetch_batch(&short_ranges, why),
        )
        .await?;
        let mut out = vec![Bytes::new(); ranges.len()];
        for (i, b) in long
            .into_iter()
            .zip(got_long)
            .chain(short.into_iter().zip(got_short))
        {
            out[i] = b;
        }
        Ok(out)
    }

    /// Counts the bytes `ranges` ask for, and refuses a range past the end of the file or over the
    /// most a read may ask for.
    fn check(&self, ranges: &[Range<u64>]) -> Result<()> {
        let asked = ranges
            .iter()
            .fold(0u64, |n, r| n.saturating_add(r.end.saturating_sub(r.start)));
        self.store.limiter.meter().asked(asked);
        // a range past the end of the object (offsets from a file's tables, not bounded by
        // its reader) fails the fetch, as it fails a local read: nothing is fetched for it
        within(ranges, self.len, &self.target.key)?;
        // the object's length comes from the server: within it is not a bound
        for r in ranges {
            self.store
                .limits
                .within(Limit::ReadBytes, r.end - r.start)?;
        }
        Ok(())
    }

    /// [`Self::fetch_ranges`] of checked ranges, by the sources of its plan ([`Self::plan`]).
    async fn fetch_batch(&self, ranges: &[Range<u64>], why: Access) -> Result<Vec<Bytes>> {
        let (requests, prefetches) = self.plan(ranges, why);
        let read = self.start_for_read(prefetches);
        let got = try_join_all(requests.into_iter().map(|q| async move {
            // The short ranges of a metadata read merged over several blocks (the 64 KiB windows of
            // a scan piece): each cut from its own blocks, not from a copy of the whole request.
            // Tiles keep the one copy: their ranges overlap (a shared header), which a cut per
            // range would copy again for each.
            if why == Access::Metadata
                && let Source::Parts(at, parts) = &q.from
                && q.members.len() > 1
                && parts.len() > 1
                && let Some(each) = apart(ranges, &q.members, &q.range, at.block, parts).await
            {
                self.taken(*at, &q.range);
                return Ok((q.members, each));
            }
            let b = self.bytes(q.range.clone(), q.from).await?;
            let each = q
                .members
                .iter()
                .map(|&i| reply_of(&q.range, &b, &ranges[i], &self.target.key))
                .collect::<Result<Vec<Bytes>>>()?;
            Ok::<_, Error>((q.members, each))
        }))
        .await?;
        if let Some(read) = read {
            read.done();
        }
        let mut out = vec![Bytes::new(); ranges.len()];
        for (members, each) in got {
            for (i, b) in members.into_iter().zip(each) {
                out[i] = b;
            }
        }
        Ok(out)
    }
}
