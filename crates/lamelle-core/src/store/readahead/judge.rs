//! The state of one file's readahead, and whether it pays.

use std::{
    collections::BTreeMap,
    ops::Range,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use super::{MAX_METADATA, NEAR, recent::Recent};
use crate::{
    core::{log, sync::lock},
    store::blocks::Blocks,
};

/// Fetched for work ahead of the reads before the use of whole chunks is judged.
const SPARE_JUDGED_BYTES: u64 = 48 << 20;

/// The readahead of one file.
#[derive(Default)]
pub(in crate::store) struct Readahead {
    pub(super) recent: Mutex<Recent>,
    pub(super) counts: Mutex<Counts>,
    probes: AtomicU64,
    /// Readahead is backing off on this file (logged on changes only).
    pub(super) off: AtomicBool,
    /// Reads sent to the store that continued one below them, or one above (decaying): files
    /// read downwards (BIF levels, rows stored right to left and bottom to top) prefetch the
    /// chunks before a read.
    pub(super) up: AtomicU64,
    pub(super) down: AtomicU64,
    /// The file was advised `Sequential`: every read continues.
    pub(super) sequential: AtomicBool,
    /// The file was advised `Led`: no read starts anything.
    led: AtomicBool,
    /// Bytes of chunks fetched for work ahead of the reads, and bytes it asked for (decaying). Once
    /// too few are used, the file's exact ranges are fetched instead.
    spare_fetched: AtomicU64,
    spare_used: AtomicU64,
    spare_off: AtomicBool,
    /// A prefetch was started on this file: from then on, the reads `try_get` answers are
    /// noted too. Before it, they are the open's metadata reads (headers, tables), never
    /// noted.
    pub(super) started: AtomicBool,
    /// With the disk tier: the chunks readahead fetched, one bit each (made on the first
    /// prefetch). Their bytes stay on disk after the memory cache drops them, and a read of
    /// them from there was served by readahead all the same: a scan across hundreds of
    /// streams (the columns of an SVS level) comes back to a chunk long after it left memory.
    pub(super) on_disk: OnceLock<Box<[AtomicU64]>>,
    /// The ranges of the file read as metadata (start -> end, apart and not touching): its
    /// first block, which its open fetched, and the reads of `Access::Metadata` that reach the
    /// fetch path (one `try_get` answers is not marked: a table in a block already in memory is
    /// then noted as a read of tiles when read again). Whole ranges: tile reads inside one are
    /// not noted either. `try_get`
    /// cannot tell a table from a tile, and notes no read inside them: only the
    /// reads of tiles are noted. Past [`MAX_METADATA`] ranges, new ones are not kept (their reads
    /// are then noted, as reads of tiles).
    pub(super) metadata: Mutex<BTreeMap<u64, u64>>,
}

/// What was read ahead, and what of it served reads (decaying).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Counts {
    /// Bytes prefetched and bytes served from prefetched chunks: readahead evicted before use
    /// (scans wider than the cache, strided reads) turns it off.
    pub fetched: u64,
    pub used: u64,
    /// Prefetch requests sent, and reads served from chunks instead of the store: readahead must
    /// save requests, not only move bytes early.
    pub prefetches: u64,
    pub hits: u64,
}

/// How a file reads ahead: its chunks, the most bytes ahead of a read, and the least.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::store) struct Ahead {
    /// The chunks: where they are cached, and their size.
    pub chunks: Blocks,
    pub max: u64,
    pub least: u64,
}

impl Readahead {
    /// Every read of the file continues the one before it (`Advice::Sequential`).
    pub(in crate::store) fn set_sequential(&self) {
        self.sequential.store(true, Ordering::Relaxed);
    }

    /// Something else asks for what the scans of the file read next (`Advice::Led`).
    pub(in crate::store) fn set_led(&self, on: bool) {
        self.led.store(on, Ordering::Relaxed);
    }

    pub(super) fn is_led(&self) -> bool {
        self.led.load(Ordering::Relaxed)
    }

    /// Work ahead of the reads asked for `asked` bytes, for which chunks of `fetched` bytes have to
    /// be fetched.
    pub(in crate::store) fn spare(&self, asked: u64, fetched: u64) {
        let add = |sum: &AtomicU64, n: u64| sum.fetch_add(n, Ordering::Relaxed).saturating_add(n);
        let all = add(&self.spare_fetched, fetched);
        let used = add(&self.spare_used, asked);
        if all > 2 * SPARE_JUDGED_BYTES {
            self.spare_fetched.store(all / 2, Ordering::Relaxed);
            self.spare_used.store(used / 2, Ordering::Relaxed);
        }
        if all >= SPARE_JUDGED_BYTES && used.saturating_mul(8) < all {
            self.spare_off.store(true, Ordering::Relaxed);
        }
    }

    /// Whether whole chunks are worth fetching for work ahead of the reads of a file read by exact
    /// ranges: an eighth of their bytes is used.
    pub(in crate::store) fn spare_pays(&self) -> bool {
        !self.spare_off.load(Ordering::Relaxed)
    }

    /// A prefetch was started on this file.
    pub(in crate::store) fn started(&self) -> bool {
        self.started.load(Ordering::Relaxed)
    }

    /// Prefetch requests sent.
    #[cfg(test)]
    pub(in crate::store) fn prefetches(&self) -> u64 {
        lock(&self.counts).prefetches
    }

    /// Reads served from prefetched chunks.
    #[cfg(test)]
    pub(in crate::store) fn hits(&self) -> u64 {
        lock(&self.counts).hits
    }

    /// Bytes prefetched.
    #[cfg(test)]
    pub(in crate::store) fn fetched(&self) -> u64 {
        lock(&self.counts).fetched
    }

    /// The file read `r` as metadata: `try_get` notes no read inside it.
    pub(in crate::store) fn read_as_metadata(&self, r: &Range<u64>) {
        if r.is_empty() {
            return;
        }
        let mut m = lock(&self.metadata);
        // the ranges `r` touches: the one starting at or below it, and those starting in it
        let below = m
            .range(..=r.start)
            .next_back()
            .filter(|(_, e)| **e >= r.start)
            .map(|(s, e)| (*s, *e));
        let inside: Vec<(u64, u64)> = m.range(r.start..=r.end).map(|(s, e)| (*s, *e)).collect();
        if below.is_none() && inside.is_empty() && m.len() >= MAX_METADATA {
            return;
        }
        let (mut start, mut end) = (r.start, r.end);
        for (s, e) in below.into_iter().chain(inside) {
            m.remove(&s);
            start = start.min(s);
            end = end.max(e);
        }
        m.insert(start, end);
    }

    /// `r` lies inside what the file read as metadata.
    pub(super) fn is_metadata(&self, r: &Range<u64>) -> bool {
        lock(&self.metadata)
            .range(..=r.start)
            .next_back()
            .is_some_and(|(_, e)| *e >= r.end)
    }

    /// `r` starts after a range the file read as metadata, within `NEAR` of its end.
    pub(super) fn follows_metadata(&self, r: &Range<u64>) -> bool {
        lock(&self.metadata)
            .range(..=r.start)
            .next_back()
            .is_some_and(|(_, e)| *e <= r.start && r.start - *e <= NEAR)
    }

    /// A read was served from prefetched chunks, `bytes` of them useful.
    pub(in crate::store) fn served(&self, bytes: u64) {
        let mut c = lock(&self.counts);
        c.hits = c.hits.saturating_add(1);
        c.used = c.used.saturating_add(bytes);
    }

    /// `requests` were sent for `bytes` ahead of the reads.
    pub(super) fn sent(&self, requests: u64, bytes: u64) {
        let mut c = lock(&self.counts);
        c.prefetches = c.prefetches.saturating_add(requests);
        c.fetched = c.fetched.saturating_add(bytes);
    }

    /// How many bytes to prefetch after a sequential read of `len` bytes: twice its length (at
    /// least `least`, at most `max`) while readahead pays off: of the bytes it fetched, one in
    /// `one_in` was used, and each prefetch request saved at least two requests (files whose requests
    /// already merge well, like MRXS, gain nothing but extra bytes to receive). When it does not, one
    /// sequential read in 512 still prefetches a chunk, so a change of access pattern is seen.
    pub(super) fn ahead(
        &self,
        judged: u64,
        one_in: u64,
        a: Ahead,
        len: u64,
        location: &str,
    ) -> u64 {
        let chunk = a.chunks.block;
        let full = (2 * len).clamp(a.least.max(chunk), a.max.max(a.least).max(chunk));
        let mut counts = lock(&self.counts);
        let Counts {
            fetched: f,
            used: u,
            prefetches: p,
            hits: h,
        } = *counts;
        // judged once more than the scale's worth was fetched: before that, a scan has not
        // come back to what it prefetched
        if f > 4 * judged {
            (counts.fetched, counts.used) = (f / 2, u / 2);
        }
        if p > 4096 {
            (counts.prefetches, counts.hits) = (p / 2, h / 2);
        }
        drop(counts);
        let saves_requests = p < 64 || h >= 2 * p;
        let pays = (f < judged || u.saturating_mul(one_in) >= f) && saves_requests;
        if self.off.swap(!pays, Ordering::Relaxed) == pays {
            if pays {
                log::debug!("{location}: readahead back on");
            } else {
                log::debug!(
                    "{location}: readahead off, prefetched data goes unused ({f} bytes \
                     fetched, {u} used, {p} prefetches, {h} requests saved)"
                );
            }
        }
        if pays {
            return full;
        }
        if self
            .probes
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(512)
        {
            chunk
        } else {
            0
        }
    }
}
