//! Readahead for scans (`StoreOptions::readahead`): when a read starts near where one of the
//! last reads of the same file ended (the next tile of a row, a Deep Zoom column scan coming
//! back to a row), the next chunks of the file (its policy's; by default 512 KiB chunks, twice
//! the read's length, up to 2 MiB) are fetched in the background, and later reads inside them
//! wait for those chunks instead of sending their own. Reads walking a row keep the lookahead
//! going; in files read towards their start (BIF rows stored right to left), the chunks before
//! a read are fetched too. Isolated reads (random access) do not start it, and it backs off on
//! files where prefetched chunks go unused. A read marked `Access::Scan`, and every read of a
//! file advised `Sequential`, counts as continuing without the detector.
//!
//! The chunks are flights into the store's table and blocks of its block cache: for a file
//! that reads whole blocks the chunks are its blocks; for one that reads exact ranges, blocks
//! of the chunk size kept under their own id, in the block cache's part for chunks (128 MiB,
//! the readahead budget). Readahead owns no cache.
//!
//! Readahead sees every read of tiles the store answers: those of `get`, and, once it has
//! started on a file, those `try_get` answers from memory, without waiting for anything (the
//! executor takes bytes with `try_get` first, so a scan running on chunks fetched ahead
//! reaches the store only there). `try_get` is not told what a read is for: the bytes the file
//! read as metadata (its first block, and the reads of `Access::Metadata`) are not noted when
//! it reads them again. A prefetch runs on the store's spawner; nobody waits for it, and it
//! ends with the file that started it. It ends too, before it is sent, when the read that started it
//! is dropped before its own bytes are here.
//!
//! The rest of the store uses three things of it: [`RemoteBlob::ahead_of`] (does this file read
//! ahead, and in which chunks), [`RemoteBlob::note`] (a read, and where it found its bytes) and
//! [`Readahead`] (its state, told what the file read as metadata and that it is read in order).

mod judge;
mod recent;
#[cfg(test)]
mod tests;

use std::{
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

use futures_util::future::join_all;

pub(super) use self::judge::{Ahead, Readahead};
use super::{
    blob::RemoteBlob,
    blocks::{Blocks, CHUNK_BYTES, Spec, block_size, block_span, chunk_key},
    flights::Flight,
    request::MAX_REQUEST_BYTES,
};
use crate::core::{
    io::{Access, BoxFut},
    sync::lock,
};

/// A read starting this close to a recent end continues it.
const NEAR: u64 = 1 << 20;
/// Read ends remembered per file.
const HISTORY: usize = 256;
/// Read ends remembered per file with the disk tier: a row of Deep Zoom tiles over a level
/// stored column by column (SVS) sends one read per tile column (hundreds) before it comes back
/// to the first one, where it continues the read of the row before. The chunks prefetched for
/// every column outlive the memory cache on disk only.
pub(super) const DISK_HISTORY: usize = 4096;
/// Most words of the bitmap of chunks readahead brought to disk (1 MiB: 2^23 chunks, 16 TiB
/// of the 2 MiB chunks the disk tier reads ahead in at least). Bounded before it is allocated:
/// it is sized by the object's length, which comes from the server (I8).
const MAX_DISK_BITS: u64 = 1 << 17;
/// Most ranges read as metadata remembered per file (merged when they touch): the tables a
/// slide reads are fewer.
const MAX_METADATA: usize = 4096;
/// Most bytes in one prefetch request: longer runs of chunks go out as parallel requests, which
/// arrive sooner than one long transfer (a cloud store gives a stream 50-100 MB/s).
const MAX_PREFETCH_REQUEST: u64 = 4 << 20;
/// What brings the chunks a read asked for ahead of itself: started by the caller, which knows when
/// nobody wants them any more.
pub(super) type Prefetches = Vec<BoxFut<'static, ()>>;

/// Where a read found its bytes.
#[derive(Clone, Copy, Debug)]
pub(super) enum Found {
    /// In memory, before the read asked for anything: in the chunks of its [`Ahead`] (`chunks`),
    /// or in blocks that are not. `started`: readahead had started when the read began (the later
    /// ranges of a batch are not credited for the prefetch its first one started).
    InMemory { chunks: bool, started: bool },
    /// On disk.
    OnDisk,
    /// In chunks in memory or on their way; `useful` bytes of them serve the read.
    InChunks { useful: u64 },
    /// Not in chunks: in blocks, or in the store.
    Nowhere,
}

impl RemoteBlob {
    /// How this file reads ahead now, cut as `at` (its blocks): `None` when it does not (the
    /// store's readahead is less than a chunk, its policy has no lookahead, or there is no block
    /// cache to keep chunks in).
    pub(super) fn ahead_of(&self, at: Blocks) -> Option<Ahead> {
        if self.store.readahead == 0 || !self.store.blocks.enabled() {
            return None;
        }
        let p = self.policy();
        if p.max_ahead_bytes == 0 {
            return None;
        }
        // with the disk tier, chunks prefetched that leave memory before use are read from disk
        // instead of being fetched again: the least is raised, larger profiles are kept
        let (least, max) = if self.target.disk.is_some() {
            let t = &self.store.tuning;
            (
                p.chunk_bytes.max(t.disk_chunk_bytes),
                p.max_ahead_bytes.max(t.disk_ahead_bytes),
            )
        } else {
            (p.chunk_bytes, p.max_ahead_bytes)
        };
        // files with block reads read ahead in blocks; the others in chunks of their own, kept
        // apart from their blocks
        let chunks = if p.block_reads {
            at
        } else {
            let c = block_size(&p.with_block_bytes(least));
            Blocks {
                id: chunk_key(self.id, c),
                block: c,
            }
        };
        let most = self.store.readahead;
        (chunks.block <= most).then(|| Ahead {
            chunks,
            max: max.min(most),
            least: least.min(most),
        })
    }

    /// With the disk tier: every chunk of `r` was fetched by readahead.
    fn brought(&self, a: Ahead, r: &Range<u64>) -> bool {
        let Some(bits) = self.ra.on_disk.get() else {
            return false;
        };
        !r.is_empty()
            && a.chunks.holding(r).all(|c| {
                usize::try_from(c / 64)
                    .ok()
                    .and_then(|i| bits.get(i))
                    .is_some_and(|w| w.load(Ordering::Relaxed) & (1 << (c % 64)) != 0)
            })
    }

    /// A read of `r`, and where it found its bytes (`found`). Everything readahead learns of the
    /// reads of its file, it learns here. What fetches the chunks after it, when it pays, is
    /// for the caller to start.
    pub(super) fn note(&self, a: Ahead, r: &Range<u64>, found: Found, why: Access) -> Prefetches {
        // a read of nothing says nothing of a scan
        if r.is_empty() {
            return Prefetches::new();
        }
        if why == Access::Metadata {
            self.remember(r);
            return Prefetches::new();
        }
        if self.ra.is_led() {
            self.remember(r);
            return Prefetches::new();
        }
        let scan = why == Access::Scan;
        match found {
            Found::InMemory { chunks, started } => {
                // `try_get` cannot tell a table from a tile: what the file read as metadata is
                // metadata when it is read again
                if self.ra.is_metadata(r) {
                    self.remember(r);
                    Prefetches::new()
                } else if self.ra.started() {
                    if chunks && started {
                        self.ra.served(r.end - r.start);
                    }
                    self.advance(a, r, !chunks, scan, 0)
                } else if self.ra.follows_metadata(r) {
                    // The first tiles of a level, in the block its tables came in: the first
                    // prefetch of the file, started by a read that sent nothing. One chunk more,
                    // the one the next read would have sent with those ahead in its own request.
                    self.advance(a, r, !chunks, scan, a.chunks.block)
                } else {
                    // no read is credited to readahead before its first prefetch: its blocks came
                    // with other reads
                    self.remember(r);
                    Prefetches::new()
                }
            }
            Found::OnDisk => {
                // In chunks readahead brought there, it is a scan going on. Bytes an earlier read
                // kept say nothing of the bytes after them: a file read at random before holds
                // bytes near every read, and reading ahead of each would fetch the file. That read
                // is only remembered, and the first one near it that the disk misses reads ahead.
                let brought = self.brought(a, r);
                if brought {
                    self.ra.served(r.end - r.start);
                }
                if brought || scan {
                    self.advance(a, r, false, scan, 0)
                } else {
                    self.remember(r);
                    Prefetches::new()
                }
            }
            Found::InChunks { useful } => {
                self.ra.served(useful);
                self.advance(a, r, false, scan, 0)
            }
            Found::Nowhere => self.advance(a, r, true, scan, 0),
        }
    }

    /// Remembers where a read that is not judged ended: it starts no prefetch, but the first read
    /// of tiles near it (the tiles stored next to a level's tables) continues it, and fetches its
    /// chunks ahead with its own blocks, in one request, instead of in a round trip after them.
    fn remember(&self, m: &Range<u64>) {
        let _ = lock(&self.ra.recent).record(m, self.history());
    }

    /// How many read ends this file remembers.
    fn history(&self) -> usize {
        if self.target.disk.is_some() {
            DISK_HISTORY
        } else {
            HISTORY
        }
    }

    /// Records a read of `m` (`fresh`: its bytes are not in chunks), continuing (`continues`:
    /// a scan says so) or not; a sequential one prefetches the chunks after it (`more` bytes past
    /// what readahead sizes), and in a file read downwards the chunks before it.
    fn advance(
        &self,
        a: Ahead,
        m: &Range<u64>,
        fresh: bool,
        continues: bool,
        more: u64,
    ) -> Prefetches {
        let mut works = Prefetches::new();
        let ra = &self.ra;
        let mut n = lock(&ra.recent).record(m, self.history());
        n.near_end |= continues || ra.sequential.load(Ordering::Relaxed);
        let (up, down) = (&ra.up, &ra.down);
        if fresh && n.below != n.above {
            if up.load(Ordering::Relaxed) + down.load(Ordering::Relaxed) > 256 {
                up.store(up.load(Ordering::Relaxed) / 2, Ordering::Relaxed);
                down.store(down.load(Ordering::Relaxed) / 2, Ordering::Relaxed);
            }
            if n.below { up } else { down }.fetch_add(1, Ordering::Relaxed);
        }
        // most reads sent to the store continued one above them: the scan moves down
        let downwards = n.above && {
            let (u, d) = (up.load(Ordering::Relaxed), down.load(Ordering::Relaxed));
            d >= 8 && d > 2 * u
        };
        let ahead = if n.near_end || downwards {
            // judged on the scale of the chunks kept: past four times that, the counts decay. On
            // disk they outlive a small cache
            let judged = if self.target.disk.is_some() {
                CHUNK_BYTES
            } else {
                self.store.blocks.chunk_budget()
            };
            ra.ahead(judged, a, m.end - m.start, &self.target.key)
        } else {
            0
        };
        if ahead == 0 || self.len == 0 {
            return works;
        }
        let ahead = ahead.saturating_add(more);
        let chunk = a.chunks.block;
        let last = (self.len - 1) / chunk;
        // with block reads the chunks are the blocks the read itself needs: a read that missed
        // them sends them in the request of its chunks ahead (prefetch
        // sizing), one GET where the read and the readahead after it sent two; the blocks it
        // has are skipped as any cached chunk
        let own = (fresh && a.chunks == self.blocks() && !m.is_empty()).then_some(m);
        if n.near_end {
            let end = m.end.saturating_add(ahead - 1);
            let first = own.map_or(m.end, |m| m.start) / chunk;
            works.extend(self.prefetch_chunks(a, first, (end / chunk).min(last), own));
        }
        if downwards && m.start > 0 {
            let to = own.map_or(m.start, |m| m.end) - 1;
            works.extend(self.prefetch_chunks(
                a,
                m.start.saturating_sub(ahead) / chunk,
                (to / chunk).min(last),
                own,
            ));
        }
        works
    }

    /// What fetches the chunks `first..=last`, except those cached or on their
    /// way; consecutive missing chunks share a request, up to `MAX_PREFETCH_REQUEST`. Chunks
    /// past the end of the file are not asked for. The chunks holding `own` are a read's own
    /// blocks: fetched with the others, they are not counted as read ahead.
    fn prefetch_chunks(
        &self,
        a: Ahead,
        first: u64,
        last: u64,
        own: Option<&Range<u64>>,
    ) -> Option<BoxFut<'static, ()>> {
        if self.len == 0 {
            return None;
        }
        let at = a.chunks;
        // the chunks of the file only: a read past its end (offsets from its tables) asks
        // for none past the last one
        let last = last.min((self.len - 1) / at.block);
        if first > last {
            return None;
        }
        let store = &self.store;
        let disk = self.target.disk.as_deref();
        // the chunks neither in memory nor on disk, before the table of flights is locked: a
        // scan answered from memory finds its next chunks there most of the time. Looking at
        // the disk tier does not wait: an eviction swaps the spans out and truncates after,
        // and a busy spans lock skips the chunk (a missed prefetch)
        let absent: Vec<u64> = (first..=last)
            .filter(|&c| store.blocks.peek(at.id, c).is_none())
            .filter(|&c| {
                disk.is_none_or(|d| d.has(&block_span(c, at.block, self.len)) == Some(false))
            })
            .collect();
        if absent.is_empty() {
            return None;
        }
        let own = own.map_or(0..0, |m| at.holding(m));
        // the read's own blocks go out in runs as long as its own requests would be
        // (`MAX_REQUEST_BYTES`), the chunks ahead of them with the first run
        let own_bytes_wanted = (own.end - own.start).saturating_mul(at.block);
        let max_run = own_bytes_wanted.clamp(MAX_PREFETCH_REQUEST, MAX_REQUEST_BYTES);
        let mut started: Vec<Flight> = Vec::new();
        let (requests, bytes, missing) = {
            let mut air = store.flights.table();
            let missing: Vec<u64> = absent
                .into_iter()
                .filter(|&c| air.get(&self.block_flight(at, c)).is_none())
                .collect();
            // nothing ahead to fetch: the read sends its own blocks, as a read (no prefetch)
            if missing.iter().all(|&c| own.contains(&c)) {
                return None;
            }
            // the read's own blocks are a read's, not speculation's
            let spec = Spec::Ahead { but: &own };
            let (requests, bytes) = self.start_runs(
                &self.target,
                at,
                &missing,
                max_run,
                &mut air,
                &mut started,
                spec,
            );
            (requests, bytes, missing)
        };
        let asked = missing.iter().map(|&c| block_span(c, at.block, self.len));
        store.limiter.changes().recorded(self.id, asked);
        let own_bytes: u64 = missing
            .iter()
            .filter(|&&c| own.contains(&c))
            .map(|&c| {
                let r = block_span(c, at.block, self.len);
                r.end - r.start
            })
            .sum();
        if disk.is_some() {
            // the chunks readahead brought to disk: a read of them later was served by it
            // the object's length comes from the server: past `MAX_DISK_BITS` words the
            // bitmap is not made, and reads of chunks on disk are not credited to readahead
            let bits = self.ra.on_disk.get_or_init(|| {
                let words = self.len.div_ceil(at.block).div_ceil(64);
                if words > MAX_DISK_BITS {
                    return Box::default();
                }
                (0..words).map(|_| AtomicU64::new(0)).collect()
            });
            for c in missing.into_iter().filter(|&c| !own.contains(&c)) {
                if let Some(w) = usize::try_from(c / 64).ok().and_then(|i| bits.get(i)) {
                    w.fetch_or(1 << (c % 64), Ordering::Relaxed);
                }
            }
        }
        if started.is_empty() {
            return None;
        }
        self.ra
            .fetched
            .fetch_add(bytes.saturating_sub(own_bytes), Ordering::Relaxed);
        self.ra.prefetches.fetch_add(requests, Ordering::Relaxed);
        store.limiter.count_prefetches(requests);
        self.ra.started.store(true, Ordering::Relaxed);
        Some(Box::pin(async move {
            join_all(started).await;
        }))
    }
}
