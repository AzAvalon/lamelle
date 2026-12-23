//! The memory tier of the store: a cache of aligned blocks serving metadata reads (headers,
//! tile tables, codeblock tables), and every read of files that fetch whole blocks
//! (`Policy::block_reads`). The readahead chunks of files that read exact ranges are kept
//! there too, within a budget of their own.

mod cache;
mod flights;
#[cfg(test)]
mod tests;

use std::ops::Range;

use super::policy::Policy;

pub(super) use self::{cache::BlockCache, flights::Spec};

/// The block size of a policy: `Policy::block_bytes`, a power of two from 4 KiB to 64 MiB.
pub(super) fn block_size(p: &Policy) -> u64 {
    p.block_bytes.clamp(4 << 10, 64 << 20).next_power_of_two()
}

/// The key of the blocks of `block` bytes of the object version `id` (`version`) in the block
/// cache.
pub(super) fn block_key(id: u64, block: u64) -> u64 {
    id << 6 | u64::from(block.trailing_zeros())
}

/// In a key, what marks the readahead chunks of a file that reads exact ranges: block sizes
/// take the five bits below it (64 MiB at most: 26).
const CHUNKS: u64 = 1 << 5;

/// The key of the readahead chunks of `chunk` bytes of the object version `id`, for a file
/// that reads exact ranges: apart from its blocks of the same size, and kept within the
/// chunks' budget.
pub(super) fn chunk_key(id: u64, chunk: u64) -> u64 {
    block_key(id, chunk) | CHUNKS
}

/// The most bytes of readahead chunks kept, within the block cache (the readahead
/// budget: 128 MiB, 64 MiB on 32-bit targets), and half the block cache at most.
pub(super) const CHUNK_BYTES: u64 = if usize::BITS < 64 {
    64 << 20
} else {
    128 << 20
};

/// Bytes of block `k` of an object of `len` bytes, in blocks of `block` bytes.
///
/// The end is the object's end when the block runs past it. A length comes from the server,
/// and the last block of an object in the top of the `u64` range has an end that does not fit
/// beside its start in a `u64`, so that end saturates at `len`. A block past the object is
/// empty.
pub(super) fn block_span(k: u64, block: u64, len: u64) -> Range<u64> {
    let start = k.saturating_mul(block).min(len);
    let end = start.saturating_add(block).min(len);
    start..end
}

/// Most bytes one prefetch fetches: the ranges it is given come from the file (tile tables),
/// and past this the reads fetch on demand.
pub(super) const MAX_PREFETCH_BYTES: u64 = 64 << 20;

/// The blocks of `block` bytes holding `ranges` of an object of `len` bytes that are not
/// `cached`, in order, within [`MAX_PREFETCH_BYTES`] of blocks looked at (each once, however
/// many ranges share it).
pub(super) fn uncached_blocks(
    ranges: &[Range<u64>],
    len: u64,
    block: u64,
    cached: impl Fn(u64) -> bool,
) -> Vec<u64> {
    let mut spans: Vec<(u64, u64)> = ranges
        .iter()
        .filter(|r| r.start < r.end && r.start < len)
        .map(|r| (r.start / block, (r.end.min(len) - 1) / block + 1))
        .collect();
    spans.sort_unstable();
    let mut left = (MAX_PREFETCH_BYTES / block).max(1);
    let (mut blocks, mut next) = (Vec::new(), 0);
    for (a, b) in spans {
        // blocks from `next` on are not looked at yet
        let a = a.max(next);
        let n = b.saturating_sub(a).min(left);
        blocks.extend((a..a + n).filter(|&k| !cached(k)));
        left -= n;
        next = next.max(a + n);
        if left == 0 {
            break;
        }
    }
    blocks
}

/// Runs of consecutive `blocks` (sorted), at most `max` blocks each: one request each.
pub(super) fn runs_of(blocks: &[u64], max: u64) -> Vec<(u64, u64)> {
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for &b in blocks {
        match runs.last_mut() {
            Some((start, end)) if *end == b && b - *start < max => *end = b + 1,
            _ => runs.push((b, b + 1)),
        }
    }
    runs
}

/// How a file is cut into blocks: their size, and the id they are cached under (the file's id
/// with the block size, so that the blocks it read before its format was known, of another
/// size, are not taken for its blocks). A read takes it once and uses it throughout: the
/// policy may be set by another thread meanwhile, and a block of one size must never be filed
/// or looked up as a block of another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Blocks {
    pub id: u64,
    pub block: u64,
}

impl Blocks {
    /// The blocks of the object version `id` under `policy`.
    pub(super) fn of(id: u64, policy: &Policy) -> Blocks {
        let block = block_size(policy);
        Blocks {
            id: block_key(id, block),
            block,
        }
    }

    /// The indices of the blocks holding `r`; none for an empty range.
    pub(super) fn holding(&self, r: &Range<u64>) -> Range<u64> {
        if r.start >= r.end {
            return 0..0;
        }
        r.start / self.block..(r.end - 1) / self.block + 1
    }

    /// The bytes of the blocks holding `r`, of an object of `len` bytes; none for an empty range.
    pub(super) fn whole(&self, r: &Range<u64>, len: u64) -> Range<u64> {
        let k = self.holding(r);
        block_span(k.start, self.block, len).start..block_span(k.end, self.block, len).start
    }
}
