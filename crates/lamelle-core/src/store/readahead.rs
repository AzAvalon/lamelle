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
//! ends with the file that started it.

use std::{
    collections::{BTreeMap, VecDeque, btree_map::Entry},
    ops::Range,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use futures_util::future::join_all;

use super::{
    blob::RemoteBlob,
    blocks::{Blocks, MAX_RUN_BYTES, Spec, block_size, block_span, chunk_key},
    flights::{Flight, Part},
};
use crate::core::{log, sync::lock};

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
/// The scale on which readahead judges whether it pays: past four times this much fetched,
/// the counts decay (the readahead budget: 128 MiB, 64 MiB on 32-bit targets).
const JUDGED_BYTES: u64 = if usize::BITS < 64 {
    64 << 20
} else {
    128 << 20
};

/// The last reads of a file.
#[derive(Default)]
struct Recent {
    /// (start, end), in arrival order.
    order: VecDeque<(u64, u64)>,
    /// Their starts and ends, sorted (offset -> how many reads).
    starts: BTreeMap<u64, u32>,
    ends: BTreeMap<u64, u32>,
}

/// Where a read sits among the last ones of its file.
#[derive(Debug, Default, PartialEq, Eq)]
struct Neighbours {
    /// It starts within `NEAR` of the end of one, on either side: a scan continuing.
    near_end: bool,
    /// One ends within `NEAR` below its start: a scan moving up the file.
    below: bool,
    /// One starts within `NEAR` above its end: a scan moving down the file.
    above: bool,
}

fn add(m: &mut BTreeMap<u64, u32>, k: u64) {
    *m.entry(k).or_default() += 1;
}

fn remove(m: &mut BTreeMap<u64, u32>, k: u64) {
    if let Entry::Occupied(mut e) = m.entry(k) {
        *e.get_mut() -= 1;
        if *e.get() == 0 {
            e.remove();
        }
    }
}

impl Recent {
    /// Records the read `r`, keeping the last `history` ones; where it sits among those before
    /// it.
    fn record(&mut self, r: &Range<u64>, history: usize) -> Neighbours {
        let near_end = r.start.saturating_sub(NEAR)..=r.start.saturating_add(NEAR);
        let n = Neighbours {
            near_end: self.ends.range(near_end).next().is_some(),
            below: self
                .ends
                .range(r.start.saturating_sub(NEAR)..=r.start)
                .next()
                .is_some(),
            above: self
                .starts
                .range(r.end..=r.end.saturating_add(NEAR))
                .next()
                .is_some(),
        };
        if self.order.len() >= history
            && let Some((s, e)) = self.order.pop_front()
        {
            remove(&mut self.starts, s);
            remove(&mut self.ends, e);
        }
        self.order.push_back((r.start, r.end));
        add(&mut self.starts, r.start);
        add(&mut self.ends, r.end);
        n
    }
}

/// The readahead of one file.
#[derive(Default)]
pub(super) struct Readahead {
    recent: Mutex<Recent>,
    /// Bytes prefetched and bytes served from prefetched chunks (decaying): readahead
    /// evicted before use (scans wider than the cache, strided reads) turns it off.
    fetched: AtomicU64,
    used: AtomicU64,
    /// Prefetch requests sent, and reads served from chunks instead of the store (decaying):
    /// readahead must save requests, not only move bytes early.
    prefetches: AtomicU64,
    hits: AtomicU64,
    probes: AtomicU64,
    /// Readahead is backing off on this file (logged on changes only).
    off: AtomicBool,
    /// Reads sent to the store that continued one below them, or one above (decaying): files
    /// read downwards (BIF levels, rows stored right to left and bottom to top) prefetch the
    /// chunks before a read.
    up: AtomicU64,
    down: AtomicU64,
    /// The file was advised `Sequential`: every read continues.
    sequential: AtomicBool,
    /// A prefetch was started on this file: from then on, the reads `try_get` answers are
    /// noted too. Before it, they are the open's metadata reads (headers, tables), never
    /// noted.
    started: AtomicBool,
    /// With the disk tier: the chunks readahead fetched, one bit each (made on the first
    /// prefetch). Their bytes stay on disk after the memory cache drops them, and a read of
    /// them from there was served by readahead all the same: a scan across hundreds of
    /// streams (the columns of an SVS level) comes back to a chunk long after it left memory.
    on_disk: OnceLock<Box<[AtomicU64]>>,
    /// The ranges of the file read as metadata (start -> end, apart and not touching): its
    /// first block, which its open fetched, and the reads of `Access::Metadata` that reach the
    /// fetch path (one `try_get` answers is not marked: a table in a block already in memory is
    /// then noted as a read of tiles when read again). Whole ranges: tile reads inside one are
    /// not noted either. `try_get`
    /// cannot tell a table from a tile, and notes no read inside them: only the
    /// reads of tiles are noted. Past [`MAX_METADATA`] ranges, new ones are not kept (their reads
    /// are then noted, as reads of tiles).
    metadata: Mutex<BTreeMap<u64, u64>>,
}

/// How a file reads ahead: its chunks, the most bytes ahead of a read, and the least.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Ahead {
    /// The chunks: where they are cached, and their size.
    pub chunks: Blocks,
    pub max: u64,
    pub least: u64,
}

impl Readahead {
    /// Every read of the file continues the one before it (`Advice::Sequential`).
    pub(super) fn set_sequential(&self) {
        self.sequential.store(true, Ordering::Relaxed);
    }

    /// A prefetch was started on this file.
    pub(super) fn started(&self) -> bool {
        self.started.load(Ordering::Relaxed)
    }

    /// Prefetch requests sent.
    #[cfg(test)]
    pub(super) fn prefetches(&self) -> u64 {
        self.prefetches.load(Ordering::Relaxed)
    }

    /// Reads served from prefetched chunks.
    #[cfg(test)]
    pub(super) fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    /// Bytes prefetched.
    #[cfg(test)]
    pub(super) fn fetched(&self) -> u64 {
        self.fetched.load(Ordering::Relaxed)
    }

    /// The file read `r` as metadata: `try_get` notes no read inside it.
    pub(super) fn read_as_metadata(&self, r: &Range<u64>) {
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
    fn is_metadata(&self, r: &Range<u64>) -> bool {
        lock(&self.metadata)
            .range(..=r.start)
            .next_back()
            .is_some_and(|(_, e)| *e >= r.end)
    }

    /// `r` starts after a range the file read as metadata, within `NEAR` of its end.
    fn follows_metadata(&self, r: &Range<u64>) -> bool {
        lock(&self.metadata)
            .range(..=r.start)
            .next_back()
            .is_some_and(|(_, e)| *e <= r.start && r.start - *e <= NEAR)
    }

    /// A read was served from prefetched chunks, `bytes` of them useful.
    pub(super) fn served(&self, bytes: u64) {
        self.hits.fetch_add(1, Ordering::Relaxed);
        self.used.fetch_add(bytes, Ordering::Relaxed);
    }

    /// How many bytes to prefetch after a sequential read of `len` bytes: twice its length (at
    /// least `least`, at most `max`) while readahead pays off: a quarter of the bytes it fetched
    /// were used, and each prefetch request saved at least two requests (files whose requests
    /// already merge well, like MRXS, gain nothing but extra bytes to receive). When it does
    /// not, one sequential read in 512 still prefetches a chunk, so a change of access pattern
    /// is seen.
    fn ahead(&self, judged: u64, a: Ahead, len: u64, location: &str) -> u64 {
        let chunk = a.chunks.block;
        let full = (2 * len).clamp(a.least.max(chunk), a.max.max(a.least).max(chunk));
        let (f, u) = (
            self.fetched.load(Ordering::Relaxed),
            self.used.load(Ordering::Relaxed),
        );
        // judged once more than the scale's worth was fetched: before that, a scan has not
        // come back to what it prefetched
        if f > 4 * judged {
            self.fetched.store(f / 2, Ordering::Relaxed);
            self.used.store(u / 2, Ordering::Relaxed);
        }
        let (p, h) = (
            self.prefetches.load(Ordering::Relaxed),
            self.hits.load(Ordering::Relaxed),
        );
        if p > 4096 {
            self.prefetches.store(p / 2, Ordering::Relaxed);
            self.hits.store(h / 2, Ordering::Relaxed);
        }
        let saves_requests = p < 64 || h >= 2 * p;
        let pays = (f < judged || u * 4 >= f) && saves_requests;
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

impl RemoteBlob {
    /// How this file reads ahead now, cut as `at` (its blocks): `None` when it does not (the
    /// store's readahead is off, its policy has no lookahead, or there is no block cache to
    /// keep chunks in).
    pub(super) fn ahead_of(&self, at: Blocks) -> Option<Ahead> {
        if !self.store.readahead || !self.store.blocks.enabled() {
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
        Some(Ahead { chunks, max, least })
    }

    /// With the disk tier: every chunk of `r` was fetched by readahead.
    pub(super) fn prefetched(&self, a: Ahead, r: &Range<u64>) -> bool {
        let Some(bits) = self.ra.on_disk.get() else {
            return false;
        };
        let chunk = a.chunks.block;
        !r.is_empty()
            && (r.start / chunk..=(r.end - 1) / chunk).all(|c| {
                usize::try_from(c / 64)
                    .ok()
                    .and_then(|i| bits.get(i))
                    .is_some_and(|w| w.load(Ordering::Relaxed) & (1 << (c % 64)) != 0)
            })
    }

    /// The chunks covering `r`, when every one is cached or being fetched.
    pub(super) fn chunked(&self, a: Ahead, r: &Range<u64>) -> Option<Vec<Part>> {
        if r.is_empty() {
            return Some(Vec::new());
        }
        let Blocks { id, block: chunk } = a.chunks;
        let mut v = Vec::new();
        let mut air = None;
        for c in r.start / chunk..=(r.end - 1) / chunk {
            if let Some(b) = self.store.blocks.get(id, c) {
                v.push(Ok(b));
                continue;
            }
            let air = air.get_or_insert_with(|| self.store.flights.table());
            v.push(Err(air.get(&self.block_flight(a.chunks, c))?));
        }
        Some(v)
    }

    /// A read of `r` that `try_get` answered from memory, `from_chunks` (the chunks of `a`) or
    /// from blocks that are not chunks: noted as `fetch_ranges` notes the requests of tiles it
    /// serves from memory (a read `try_get` answers once readahead has started on the file, a
    /// read of chunks from the first one), unless the file read it as metadata. It may start a
    /// prefetch, which it does not wait for. Before the first prefetch, no read is credited to
    /// readahead: its blocks came with other reads. `started`: readahead had started when the
    /// read began (a batch's later ranges are not credited for the prefetch its first started).
    pub(super) fn note_answered(&self, a: Ahead, r: &Range<u64>, from_chunks: bool, started: bool) {
        if r.is_empty() {
            return;
        }
        if self.ra.is_metadata(r) {
            self.remember(r);
            return;
        }
        if self.ra.started() {
            if from_chunks && started {
                self.ra.served(r.end - r.start);
            }
            self.note(a, r, !from_chunks, false);
            return;
        }
        // before the first prefetch, only the tiles stored right after tables the file read
        // (a level's first tiles, in their block) start one; the others are remembered, as
        // before (a read that sends its own request is noted there, with its chunks ahead)
        if !self.ra.follows_metadata(r) {
            self.remember(r);
            return;
        }
        // the first prefetch of the file, started by a read that sent nothing: one chunk more,
        // the one the next read would have sent with those ahead in its own request
        self.note_ahead(a, r, !from_chunks, false, a.chunks.block);
    }

    /// Remembers where a read that is not noted ended (a metadata read, a read `try_get`
    /// answered before readahead started): it starts no prefetch and is not judged, but the
    /// first read of tiles near it (the tiles stored next to a level's tables) continues it, as
    /// as every read is noted. That read then fetches its chunks ahead with
    /// its own blocks, in one request, instead of in a round trip after them.
    pub(super) fn remember(&self, m: &Range<u64>) {
        if m.is_empty() {
            return;
        }
        let history = if self.target.disk.is_some() {
            DISK_HISTORY
        } else {
            HISTORY
        };
        let _ = lock(&self.ra.recent).record(m, history);
    }

    /// Records a read of `m` (`fresh`: its bytes are not in chunks), continuing (`continues`:
    /// a scan says so) or not; a sequential one prefetches the chunks after it, and in a file
    /// read downwards the chunks before it.
    pub(super) fn note(&self, a: Ahead, m: &Range<u64>, fresh: bool, continues: bool) {
        self.note_ahead(a, m, fresh, continues, 0);
    }

    /// [`Self::note`], prefetching `more` bytes past what readahead sizes.
    fn note_ahead(&self, a: Ahead, m: &Range<u64>, fresh: bool, continues: bool, more: u64) {
        let ra = &self.ra;
        let history = if self.target.disk.is_some() {
            DISK_HISTORY
        } else {
            HISTORY
        };
        let mut n = lock(&ra.recent).record(m, history);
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
            ra.ahead(JUDGED_BYTES, a, m.end - m.start, &self.target.key)
        } else {
            0
        };
        if ahead == 0 || self.len == 0 {
            return;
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
            self.prefetch_chunks(a, first, (end / chunk).min(last), own);
        }
        if downwards && m.start > 0 {
            let to = own.map_or(m.start, |m| m.end) - 1;
            self.prefetch_chunks(
                a,
                m.start.saturating_sub(ahead) / chunk,
                (to / chunk).min(last),
                own,
            );
        }
    }

    /// Fetches the chunks `first..=last` in the background, except those cached or on their
    /// way; consecutive missing chunks share a request, up to `MAX_PREFETCH_REQUEST`. Chunks
    /// past the end of the file are not asked for. The chunks holding `own` are a read's own
    /// blocks: fetched with the others, they are not counted as read ahead.
    fn prefetch_chunks(&self, a: Ahead, first: u64, last: u64, own: Option<&Range<u64>>) {
        if self.len == 0 {
            return;
        }
        let at = a.chunks;
        // the chunks of the file only: a read past its end (offsets from its tables) asks
        // for none past the last one
        let last = last.min((self.len - 1) / at.block);
        if first > last {
            return;
        }
        let store = &self.store;
        // A run can include the read's own blocks. Refuse before registering
        // any flights so the ordinary demand path still sees those misses.
        let Some(permit) = store.speculation.try_acquire() else {
            return;
        };
        let disk = self.target.disk.as_deref();
        // the chunks neither in memory nor on disk, before the table of flights is locked: a
        // scan answered from memory finds its next chunks there most of the time. Looking at
        // the disk tier does not wait: an eviction swaps the spans out and truncates after,
        // and a busy spans lock skips the chunk (a missed prefetch)
        let absent: Vec<u64> = (first..=last)
            .filter(|&c| store.blocks.peek(at.id, c).is_none())
            .filter(|&c| !disk.is_some_and(|d| d.has(&block_span(c, at.block, self.len))))
            .collect();
        if absent.is_empty() {
            return;
        }
        let is_own =
            |c: u64| own.is_some_and(|m| c >= m.start / at.block && c <= (m.end - 1) / at.block);
        // the read's own blocks go out in runs as long as its own requests would be
        // (`MAX_RUN_BYTES`), the chunks ahead of them with the first run
        let own_bytes_wanted = own.map_or(0, |m| {
            let (a, b) = (m.start / at.block, (m.end - 1) / at.block);
            (b - a + 1).saturating_mul(at.block)
        });
        let max_run = own_bytes_wanted.clamp(MAX_PREFETCH_REQUEST, MAX_RUN_BYTES);
        let mut started: Vec<Flight> = Vec::new();
        let (requests, bytes, missing) = {
            let mut air = store.flights.table();
            let missing: Vec<u64> = absent
                .into_iter()
                .filter(|&c| air.get(&self.block_flight(at, c)).is_none())
                .collect();
            // nothing ahead to fetch: the read sends its own blocks, as a read (no prefetch)
            if missing.iter().all(|&c| is_own(c)) {
                return;
            }
            // the read's own blocks are a read's, not speculation's
            let spec = own.map_or(Spec::AHEAD, |m| Spec::Ahead {
                first: m.start / at.block,
                last: (m.end - 1) / at.block,
            });
            let (requests, bytes) =
                self.start_runs(at, &missing, max_run, &mut air, &mut started, spec);
            (requests, bytes, missing)
        };
        let own_bytes: u64 = missing
            .iter()
            .filter(|&&c| is_own(c))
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
            for c in missing.into_iter().filter(|&c| !is_own(c)) {
                if let Some(w) = usize::try_from(c / 64).ok().and_then(|i| bits.get(i)) {
                    w.fetch_or(1 << (c % 64), Ordering::Relaxed);
                }
            }
        }
        if started.is_empty() {
            return;
        }
        self.ra
            .fetched
            .fetch_add(bytes.saturating_sub(own_bytes), Ordering::Relaxed);
        self.ra.prefetches.fetch_add(requests, Ordering::Relaxed);
        store.limiter.count_prefetches(requests);
        self.ra.started.store(true, Ordering::Relaxed);
        // ended with the file: a prefetch for a slide dropped meanwhile is never sent
        store.spawner.spawn(self.alive.bound(Box::pin(async move {
            let _permit = permit;
            join_all(started).await;
        })));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rstest::rstest;

    use bytes::Bytes;

    use super::*;
    use crate::{
        core::{
            io::{Access, Advice, Blob, BoxFut, ProfileId, Version, read},
            limits::Limits,
            task::block_on,
        },
        store::{
            Claimed, DiskObject, DiskStats, DiskTier, OnDisk, StoreOptions,
            blob::RemoteDir,
            blocks::CHUNK_BYTES,
            mem::{Inline, Parked, Rig, pattern},
        },
    };

    const KIB: u64 = 1 << 10;
    const MIB: u64 = 1 << 20;
    const S: u64 = 0x1000_0000;
    const E: u64 = S + 100;

    /// Deep Zoom rows over a level stored column by column: each tile of a row is a column of
    /// its own, 4 MiB apart, and the next row continues each of them after a thousand other
    /// requests.
    #[test]
    fn requests_continue_ends_far_back() {
        let mut recent = Recent::default();
        let (column, tile) = (4 << 20, 10_000);
        for row in 0..3u64 {
            for c in 0..1000u64 {
                let start = c * column + row * tile;
                let n = recent.record(&(start..start + tile), DISK_HISTORY);
                assert_eq!(n.near_end, row > 0, "row {row} column {c}");
                assert_eq!(n.below, row > 0, "row {row} column {c}");
                assert!(!n.above, "row {row} column {c}");
            }
        }
        // forgotten after `DISK_HISTORY` requests elsewhere
        let far = u64::MAX / 2;
        for k in 0..DISK_HISTORY as u64 {
            recent.record(&(far + k * column..far + k * column + 1), DISK_HISTORY);
        }
        assert!(!recent.record(&(3 * tile..4 * tile), DISK_HISTORY).near_end);
        assert_eq!(recent.order.len(), DISK_HISTORY);
        assert_eq!(recent.ends.values().sum::<u32>() as usize, DISK_HISTORY);
        assert_eq!(recent.starts.values().sum::<u32>() as usize, DISK_HISTORY);
        // without the disk tier, a thousand requests back is too far
        let mut recent = Recent::default();
        for c in 0..1000u64 {
            recent.record(&(c * column..c * column + tile), HISTORY);
        }
        assert!(!recent.record(&(tile..2 * tile), HISTORY).near_end);
        assert!(
            recent
                .record(&(999 * column + tile..999 * column + 2 * tile), HISTORY)
                .near_end
        );
    }

    /// Tiles read right to left in a row stored left to right: each request sits below the one
    /// before it.
    #[test]
    fn requests_moving_down_the_file() {
        let mut recent = Recent::default();
        let tile = 300_000;
        let first = recent.record(&(100 * tile..101 * tile), HISTORY);
        assert!(!first.above && !first.below);
        for k in (0..100u64).rev() {
            let n = recent.record(&(k * tile..(k + 1) * tile), HISTORY);
            assert!(n.above && !n.below, "tile {k}");
        }
    }

    /// Where a request sits after one earlier request `S..E`: the bounds of `NEAR` on each
    /// side, inclusive.
    #[rstest]
    #[case::continues(E..E + 10, (true, true, false))]
    #[case::at_near_after(E + NEAR..E + NEAR + 10, (true, true, false))]
    #[case::one_past_near_after(E + NEAR + 1..E + NEAR + 10, (false, false, false))]
    #[case::starts_before_the_end(E - NEAR..E - NEAR + 10, (true, false, true))]
    #[case::one_before_near(E - NEAR - 1..E - NEAR, (false, false, true))]
    #[case::ends_on_its_start(S - 10..S, (true, false, true))]
    #[case::ends_near_below_its_start(S - NEAR - 10..S - NEAR, (false, false, true))]
    #[case::ends_one_past_near_below(S - NEAR - 11..S - NEAR - 1, (false, false, false))]
    #[case::the_same_range(S..E, (true, false, false))]
    fn neighbours_of_one_request(#[case] r: Range<u64>, #[case] want: (bool, bool, bool)) {
        let mut recent = Recent::default();
        recent.record(&(S..E), HISTORY);
        let n = recent.record(&r, HISTORY);
        assert_eq!((n.near_end, n.below, n.above), want, "{r:?}");
    }

    /// Requests at both ends of the offsets: the windows saturate instead of wrapping.
    #[rstest]
    #[case::at_zero(0..10, 0..5, (true, false, false))]
    #[case::at_the_top(u64::MAX - 10..u64::MAX, u64::MAX..u64::MAX, (true, true, false))]
    #[case::empty_at_zero(0..0, 0..0, (true, true, true))]
    fn neighbours_at_the_ends_of_the_offsets(
        #[case] first: Range<u64>,
        #[case] r: Range<u64>,
        #[case] want: (bool, bool, bool),
    ) {
        let mut recent = Recent::default();
        recent.record(&first, HISTORY);
        let n = recent.record(&r, HISTORY);
        assert_eq!((n.near_end, n.below, n.above), want);
    }

    /// The history keeps the last `history` requests, duplicates counted one by one.
    #[rstest]
    #[case::one(1)]
    #[case::two(2)]
    #[case::many(HISTORY)]
    fn history_keeps_the_last_requests(#[case] history: usize) {
        let mut recent = Recent::default();
        let far = 64 * NEAR;
        // the same request twice, then others far away
        recent.record(&(0..10), history);
        recent.record(&(0..10), history);
        for k in 1..=history as u64 {
            recent.record(&(k * far..k * far + 10), history);
            assert!(recent.order.len() <= history);
        }
        assert_eq!(recent.order.len(), history);
        assert_eq!(recent.ends.values().sum::<u32>() as usize, history);
        assert_eq!(recent.starts.values().sum::<u32>() as usize, history);
        // both copies of 0..10 are gone once `history` others came
        assert!(!recent.record(&(10..20), history).near_end);
    }

    /// With room for two, a request recorded twice is still known after one copy leaves.
    #[test]
    fn duplicate_requests_leave_one_at_a_time() {
        let mut recent = Recent::default();
        recent.record(&(0..10), 3);
        recent.record(&(0..10), 3);
        recent.record(&(64 * NEAR..64 * NEAR + 1), 3);
        // the first copy goes
        recent.record(&(128 * NEAR..128 * NEAR + 1), 3);
        assert_eq!(recent.ends.get(&10), Some(&1));
        assert!(recent.record(&(10..20), 3).near_end);
    }

    fn ahead_of(chunk: u64, max: u64, least: u64) -> Ahead {
        Ahead {
            chunks: Blocks {
                id: 1,
                block: chunk,
            },
            max,
            least,
        }
    }

    /// How far a sequential request reads ahead while readahead pays: twice its length, at
    /// least the larger of the chunk and the least, at most the larger of all three.
    #[rstest]
    #[case::small_request(512 * KIB, 2 * MIB, 512 * KIB, 100, 512 * KIB)]
    #[case::twice_the_length(512 * KIB, 2 * MIB, 512 * KIB, 300 * KIB, 600 * KIB)]
    #[case::capped(512 * KIB, 2 * MIB, 512 * KIB, 3 * MIB, 2 * MIB)]
    #[case::no_lookahead_one_chunk(256 * KIB, 0, 256 * KIB, MIB, 256 * KIB)]
    #[case::least_above_the_max(512 * KIB, 2 * MIB, 8 * MIB, 100, 8 * MIB)]
    #[case::chunk_above_the_max(4 * MIB, 2 * MIB, 512 * KIB, MIB, 4 * MIB)]
    #[case::empty_request(512 * KIB, 2 * MIB, 512 * KIB, 0, 512 * KIB)]
    #[case::largest_merge(MIB, 8 * MIB, 2 * MIB, 8 * MIB, 8 * MIB)]
    fn lookahead_while_it_pays(
        #[case] chunk: u64,
        #[case] max: u64,
        #[case] least: u64,
        #[case] len: u64,
        #[case] ahead: u64,
    ) {
        let ra = Readahead::default();
        assert_eq!(
            ra.ahead(128 * MIB, ahead_of(chunk, max, least), len, "x"),
            ahead
        );
    }

    /// Prefetched bytes going unused (a quarter used at least, once more than the scale was
    /// fetched): one sequential request in 512 still prefetches a chunk.
    #[test]
    fn unused_readahead_backs_off_to_a_probe() {
        let chunk = 512 * KIB;
        let a = ahead_of(chunk, 2 * MIB, chunk);
        let ra = Readahead::default();
        ra.fetched.store(5 * MIB, Ordering::Relaxed);
        let got: Vec<u64> = (0..1025).map(|_| ra.ahead(MIB, a, 100, "x")).collect();
        // halved once past four times the scale
        assert_eq!(ra.fetched.load(Ordering::Relaxed), 5 * MIB / 2);
        assert!(ra.off.load(Ordering::Relaxed));
        let probes: Vec<usize> = (0..got.len()).filter(|&i| got[i] != 0).collect();
        assert_eq!(probes, [0, 512, 1024]);
        assert!(probes.iter().all(|&i| got[i] == chunk));
        // used again: on at once
        ra.used.store(MIB, Ordering::Relaxed);
        assert_eq!(ra.ahead(MIB, a, 100, "x"), chunk);
        assert!(!ra.off.load(Ordering::Relaxed));
    }

    /// Readahead pays when a quarter of what it fetched was used, exactly.
    #[rstest]
    #[case::a_quarter_used(8 * MIB, 2 * MIB, true)]
    #[case::one_byte_less(8 * MIB, 2 * MIB - 1, false)]
    #[case::below_the_scale(4 * MIB - 1, 0, true)]
    #[case::at_the_scale(4 * MIB, 0, false)]
    fn readahead_pays_from_a_quarter_used(
        #[case] fetched: u64,
        #[case] used: u64,
        #[case] pays: bool,
    ) {
        let ra = Readahead::default();
        ra.fetched.store(fetched, Ordering::Relaxed);
        ra.used.store(used, Ordering::Relaxed);
        // the first probe of an unpaid readahead is a chunk too: take the second answer
        let a = ahead_of(512 * KIB, 2 * MIB, 0);
        ra.ahead(4 * MIB, a, 3 * MIB, "x");
        let second = ra.ahead(4 * MIB, a, 3 * MIB, "x");
        assert_eq!(second, if pays { 2 * MIB } else { 0 }, "{fetched} {used}");
    }

    /// Readahead must save requests: after 64 prefetch requests, two requests served from
    /// chunks for each.
    #[rstest]
    #[case::few_prefetches(63, 0, true)]
    #[case::two_saved_each(64, 128, true)]
    #[case::one_short(64, 127, false)]
    #[case::halved_past_4096(5000, 10_000, true)]
    #[case::halved_short(5000, 9_999, false)]
    fn readahead_pays_when_it_saves_requests(
        #[case] prefetches: u64,
        #[case] hits: u64,
        #[case] pays: bool,
    ) {
        let ra = Readahead::default();
        ra.prefetches.store(prefetches, Ordering::Relaxed);
        ra.hits.store(hits, Ordering::Relaxed);
        let a = ahead_of(512 * KIB, 2 * MIB, 0);
        ra.ahead(4 * MIB, a, 3 * MIB, "x");
        let second = ra.ahead(4 * MIB, a, 3 * MIB, "x");
        assert_eq!(second, if pays { 2 * MIB } else { 0 });
        if prefetches > 4096 {
            assert_eq!(ra.prefetches.load(Ordering::Relaxed), prefetches / 2);
            assert_eq!(ra.hits.load(Ordering::Relaxed), hits / 2);
        }
    }

    /// A fuzz crash (target `slide`): in a file read downwards, a request
    /// starting past the end prefetched the chunks below it up to its start, past the last
    /// chunk of the file. Prefetches stop at the file's last chunk.
    #[test]
    fn readahead_stays_inside_the_file() {
        let len = 3 * MIB;
        let rig = Rig::new();
        rig.mem.put("o", pattern(len as usize));
        rig.mem.put("empty", Vec::new());
        let f: Arc<RemoteBlob> = rig.open("o");
        let a = f.ahead_of(f.blocks()).expect("readahead on");
        let fetched = || f.ra.fetched.load(Ordering::Relaxed);
        // a scan moving down the file, its requests past the end
        f.ra.down.store(100, Ordering::Relaxed);
        let far = 40 * MIB;
        f.note(a, &(far..far + 100), true, false);
        f.note(a, &(far - 200..far - 100), true, false);
        assert_eq!(fetched(), 0, "nothing past the end");
        // chunks asked for past the end are not fetched; up to the end, they are
        let chunk = a.chunks.block;
        f.prefetch_chunks(a, len / chunk + 1, u64::MAX, None);
        f.prefetch_chunks(a, u64::MAX, u64::MAX, None);
        assert_eq!(fetched(), 0);
        // the first block came with the open: when the chunks are the blocks, it is cached
        let cached = if f.store.blocks.peek(a.chunks.id, 0).is_some() {
            chunk
        } else {
            0
        };
        f.prefetch_chunks(a, 0, u64::MAX, None);
        assert_eq!(fetched(), len - cached, "the whole file, once");
        // an empty object has no chunk
        let e = rig.open("empty");
        e.ra.down.store(100, Ordering::Relaxed);
        e.note(a, &(far..far + 100), true, false);
        e.note(a, &(far - 200..far - 100), true, false);
        e.prefetch_chunks(a, 0, u64::MAX, None);
        assert_eq!(e.ra.fetched.load(Ordering::Relaxed), 0);
    }

    /// A scan the way the executor reads: `try_get` first, `get` for what memory lacks.
    /// Returns the reads `try_get` did not answer.
    fn scan(f: &RemoteBlob, data: &[u8], from: u64, to: u64, step: u64) -> u64 {
        scan_with_gaps(f, data, from, to, step, step)
    }

    /// `scan` with reads of `size` bytes every `step` bytes: the tiles of a level, stored one
    /// after the other with what the scan does not read between them.
    fn scan_with_gaps(
        f: &RemoteBlob,
        data: &[u8],
        from: u64,
        to: u64,
        step: u64,
        size: u64,
    ) -> u64 {
        let mut missed = 0;
        let mut off = from;
        while off + step <= to {
            let r = off..off + size;
            let got = match f.try_get(r.clone()) {
                Some(b) => b,
                None => {
                    missed += 1;
                    let mut got = block_on(f.get(std::slice::from_ref(&r), Access::Tiles));
                    got.as_mut().unwrap().pop().unwrap()
                }
            };
            assert_eq!(&got[..], &data[r.start as usize..r.end as usize]);
            off += step;
        }
        missed
    }

    /// A scan whose reads `try_get` answers from the chunks read ahead keeps readahead going:
    /// after the two reads that start it, every read is in memory when it comes, in both read
    /// modes (block reads, whose chunks are the blocks; exact ranges, whose chunks are kept
    /// apart). Readahead that saw only `get` stalled at the end of each prefetch.
    #[rstest]
    #[case::blocks(ProfileId::GENERIC_TIFF)]
    #[case::exact_ranges(ProfileId::ISYNTAX)]
    fn a_scan_answered_by_try_get_keeps_reading_ahead(#[case] profile: ProfileId) {
        let len = 24 * MIB;
        let data = pattern(len as usize);
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(profile));
        let missed = scan(&f, &data, 2 * MIB, 22 * MIB, 64 * KIB);
        assert!(missed <= 2, "{missed} reads waited for a request");
        assert!(
            f.ra.hits() > 300,
            "{} reads served by readahead",
            f.ra.hits()
        );
        assert!(f.ra.prefetches() >= 5, "{} prefetches", f.ra.prefetches());
        // the store's count holds readahead's requests
        assert_eq!(rig.store.stats().prefetches, f.ra.prefetches());
    }

    /// The same with gaps between the reads, as a scan of tiles leaves them: no read continues
    /// the one before, and the reads `try_get` answers keep readahead going all the same. A
    /// window that sends nothing while one chunk is missing passes the back-to-back test above
    /// and fails this one.
    #[rstest]
    #[case::blocks(ProfileId::GENERIC_TIFF)]
    #[case::exact_ranges(ProfileId::ISYNTAX)]
    fn a_scan_with_gaps_answered_by_try_get_keeps_reading_ahead(#[case] profile: ProfileId) {
        let len = 24 * MIB;
        let data = pattern(len as usize);
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(profile));
        let missed = scan_with_gaps(&f, &data, 2 * MIB, 22 * MIB, 64 * KIB, 40 * KIB);
        assert!(missed <= 2, "{missed} reads waited for a request");
        assert!(
            f.ra.hits() > 300,
            "{} reads served by readahead",
            f.ra.hits()
        );
        assert!(f.ra.prefetches() >= 5, "{} prefetches", f.ra.prefetches());
    }

    /// Reads `try_get` answers before readahead started (an open's headers and tables) are
    /// not noted: they start nothing.
    #[test]
    fn try_get_notes_nothing_before_readahead_started() {
        let data = pattern((8 * MIB) as usize);
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::GENERIC_TIFF));
        f.advise(Advice::Sequential);
        for k in 0..16 {
            assert!(
                f.try_get(k * 4096..(k + 1) * 4096).is_some(),
                "the first block"
            );
        }
        assert!(!f.ra.started());
        assert_eq!((f.ra.fetched(), f.ra.hits()), (0, 0));
        assert_eq!(rig.mem.gets(), 0);
    }

    #[test]
    fn full_speculation_leaves_the_reads_own_blocks_to_demand() {
        let parked = Arc::new(Parked::default());
        let opts = StoreOptions::default().max_requests(1);
        let rig = Rig::with(opts, Limits::default(), parked.clone());
        rig.mem.put("other", pattern((3 * MIB) as usize));
        let data = pattern((6 * MIB) as usize);
        rig.mem.put("f", data.clone());
        let other = rig.open("other");
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::PHILIPS_TIFF));
        let flights = &rig.store.inner().flights;
        other.advise(Advice::WillNeed(vec![2 * MIB..2 * MIB + 10]));
        assert_eq!((parked.len(), flights.len()), (1, 1));

        // Neither another hint nor a mixed demand/readahead run can register.
        f.advise(Advice::WillNeed(vec![5 * MIB..5 * MIB + 10]));
        let gets = rig.mem.gets();
        let r = 3 * MIB - 10..3 * MIB;
        let got = block_on(read(&*f, r.clone(), Access::Scan)).unwrap();
        assert_eq!(&got[..], &data[r.start as usize..r.end as usize]);
        assert_eq!(rig.mem.gets(), gets + 1);
        assert_eq!((parked.len(), flights.len()), (1, 1));
        assert_eq!(rig.store.stats().prefetches, 1);
        assert!(!f.ra.started());

        // Cancellation releases admission without sending the parked request.
        drop(other);
        parked.run();
        assert_eq!(rig.mem.gets(), gets + 1);
        block_on(read(&*f, 4 * MIB - 10..4 * MIB, Access::Scan)).unwrap();
        assert!(f.ra.started());
        assert_eq!(parked.len(), 1);
        parked.run();
        assert!(rig.store.inner().speculation.try_acquire().is_some());
    }

    #[test]
    fn whole_object_prefetch_shares_the_batch_limit() {
        let parked = Arc::new(Parked::default());
        let opts = StoreOptions::default().max_requests(1);
        let rig = Rig::with(opts, Limits::default(), parked.clone());
        rig.store.set_disk(Arc::new(NoDisk));
        rig.mem.put("f", pattern((4 * MIB) as usize));
        let dir = RemoteDir::new(rig.store.inner().clone(), rig.mem.clone(), "").named("mem://x");
        let f = block_on(dir.open_remote("f")).unwrap();
        assert_eq!(parked.len(), 1);
        f.prefetch_whole(MIB);
        f.advise(Advice::WillNeed(vec![2 * MIB..2 * MIB + 10]));
        assert_eq!(parked.len(), 1);
        assert_eq!(rig.store.inner().flights.len(), 0);
        parked.run();
        assert!(rig.store.inner().speculation.try_acquire().is_some());
    }

    /// `try_get` answers at once when it starts a prefetch: the prefetch waits in the spawner,
    /// unsent, until the spawner runs it, and a held store does not hold `try_get` back.
    #[test]
    fn try_get_never_waits_for_the_prefetch_it_starts() {
        let len = 16 * MIB;
        let data = pattern(len as usize);
        let parked = Arc::new(Parked::default());
        let rig = Rig::with(StoreOptions::default(), Limits::default(), parked.clone());
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::ISYNTAX));
        // two reads in a row start readahead; its chunks land when the spawner runs
        for r in [2 * MIB..2 * MIB + 1000, 2 * MIB + 1000..2 * MIB + 2000] {
            block_on(read(&*f, r, Access::Tiles)).unwrap();
        }
        assert_eq!(parked.len(), 1);
        parked.run();
        let gets = rig.mem.gets();
        // a read in the last chunk fetched starts the next prefetch, and does not run it
        rig.mem.hold();
        let r = 2 * MIB + 2000..3 * MIB - 10;
        let hit = f.try_get(r.clone()).expect("in the chunks read ahead");
        assert_eq!(&hit[..], &data[r.start as usize..r.end as usize]);
        assert_eq!(parked.len(), 1, "a prefetch started");
        assert_eq!(rig.mem.gets(), gets, "and not sent");
        rig.mem.release();
        parked.run();
        assert!(rig.mem.gets() > gets, "sent when the spawner runs it");
    }

    /// A prefetch `try_get` started does not keep the store alive: dropped with its files
    /// before the spawner runs the prefetch, the store sends nothing.
    #[test]
    fn a_dropped_store_stops_the_prefetch_try_get_started() {
        let len = 16 * MIB;
        let data = pattern(len as usize);
        let parked = Arc::new(Parked::default());
        let rig = Rig::with(StoreOptions::default(), Limits::default(), parked.clone());
        rig.mem.put("f", data.clone());
        let mem = rig.mem.clone();
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::ISYNTAX));
        for r in [2 * MIB..2 * MIB + 1000, 2 * MIB + 1000..2 * MIB + 2000] {
            block_on(read(&*f, r, Access::Tiles)).unwrap();
        }
        parked.run();
        assert!(f.try_get(2 * MIB + 2000..3 * MIB - 10).is_some());
        assert_eq!(parked.len(), 1);
        let (gets, store) = (mem.gets(), Arc::downgrade(rig.store.inner()));
        drop(f);
        drop(rig);
        assert!(store.upgrade().is_none(), "the store is gone");
        parked.run();
        assert_eq!(mem.gets(), gets, "its prefetch sent nothing");
    }

    /// A prefetch started for a slide, waiting in the spawner's queue, is never sent once the
    /// slide is dropped, though the engine lives on.
    #[test]
    fn a_dropped_slide_does_not_fetch_ahead() {
        let parked = Arc::new(Parked::default());
        let rig = Rig::with(StoreOptions::default(), Limits::default(), parked.clone());
        rig.mem.put("f", pattern((16 * MIB) as usize));
        rig.mem.put("g", pattern((16 * MIB) as usize));
        // a prefetch `get` starts (f), and one `try_get` starts (g)
        let g = rig.open("g");
        g.advise(Advice::Profile(ProfileId::ISYNTAX));
        for r in [2 * MIB..2 * MIB + 1000, 2 * MIB + 1000..2 * MIB + 2000] {
            block_on(read(&*g, r, Access::Tiles)).unwrap();
        }
        parked.run();
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::ISYNTAX));
        for r in [2 * MIB..2 * MIB + 1000, 2 * MIB + 1000..2 * MIB + 2000] {
            block_on(read(&*f, r, Access::Tiles)).unwrap();
        }
        assert_eq!(parked.len(), 1, "the prefetch `get` started");
        assert!(g.try_get(2 * MIB + 2000..3 * MIB - 10).is_some());
        assert_eq!(parked.len(), 2, "and the one of `try_get`");
        let gets = rig.mem.gets();
        drop((f, g));
        parked.run();
        assert_eq!(rig.mem.gets(), gets, "a dropped slide's prefetch was sent");
        // the store lives on, and a slide open still reads ahead
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::ISYNTAX));
        for r in [5 * MIB..5 * MIB + 1000, 5 * MIB + 1000..5 * MIB + 2000] {
            block_on(read(&*f, r, Access::Tiles)).unwrap();
        }
        parked.run();
        assert!(
            rig.mem.gets() > gets + 2,
            "the live slide's prefetch was sent"
        );
    }

    /// A prefetch in the air when its slide is dropped is given up, its request cancelled,
    /// and nothing waits for its reply.
    #[test]
    fn a_dropped_slide_gives_up_its_prefetch_in_the_air() {
        let parked = Arc::new(Parked::default());
        let rig = Rig::with(StoreOptions::default(), Limits::default(), parked.clone());
        rig.mem.put("f", pattern((16 * MIB) as usize));
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::ISYNTAX));
        for r in [2 * MIB..2 * MIB + 1000, 2 * MIB + 1000..2 * MIB + 2000] {
            block_on(read(&*f, r, Access::Tiles)).unwrap();
        }
        assert_eq!(parked.len(), 1);
        rig.mem.hold();
        let (tx, rx) = std::sync::mpsc::channel();
        let runner = std::thread::spawn({
            let parked = parked.clone();
            move || {
                parked.run();
                let _ = tx.send(());
            }
        });
        let t = std::time::Instant::now();
        while rig.mem.flying() == 0 {
            assert!(t.elapsed().as_secs() < 10, "the prefetch was never sent");
            std::thread::yield_now();
        }
        drop(f);
        let ended = rx.recv_timeout(std::time::Duration::from_secs(10));
        rig.mem.release();
        runner.join().unwrap();
        assert!(ended.is_ok(), "the prefetch waited for its reply");
        assert_eq!(rig.mem.flying(), 0, "its request was cancelled");
    }

    /// The prefetch of an `Advice::WillNeed` (the iSyntax header windows, the replay of a
    /// slide's trace) ends with its file as readahead's do: dropped before the spawner runs
    /// it, the slide sends nothing.
    #[test]
    fn a_dropped_slide_sends_no_willneed_prefetch() {
        let parked = Arc::new(Parked::default());
        let rig = Rig::with(StoreOptions::default(), Limits::default(), parked.clone());
        rig.mem.put("f", pattern((16 * MIB) as usize));
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::ISYNTAX));
        f.advise(Advice::WillNeed(vec![4 * MIB..8 * MIB, 10 * MIB..12 * MIB]));
        assert_eq!(
            parked.len(),
            1,
            "the WillNeed prefetch waits in the spawner"
        );
        let gets = rig.mem.gets();
        drop(f);
        parked.run();
        assert_eq!(
            rig.mem.gets(),
            gets,
            "a dropped slide's WillNeed prefetch was sent"
        );
        // a live slide's is sent
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::ISYNTAX));
        f.advise(Advice::WillNeed(vec![4 * MIB..8 * MIB]));
        parked.run();
        assert!(
            rig.mem.gets() > gets,
            "a live slide's WillNeed prefetch was not sent"
        );
        assert!(f.try_get(5 * MIB..5 * MIB + 100).is_some());
    }

    /// A scan the way the executor reads, with `try_get` first.
    fn scan_tiles(f: &RemoteBlob, from: u64, to: u64, step: u64) {
        let mut off = from;
        while off + step <= to {
            let r = off..off + step;
            if f.try_get(r.clone()).is_none() {
                block_on(f.get(std::slice::from_ref(&r), Access::Tiles)).unwrap();
            }
            off += step;
        }
    }

    /// Once readahead started, a read of what the file read as metadata (its header, in the
    /// first block its open fetched) that `try_get` answers is no read of tiles: no readahead
    /// hit, no prefetch.
    #[test]
    fn metadata_answered_by_try_get_is_not_noted() {
        let rig = Rig::new();
        rig.mem.put("f", pattern((24 * MIB) as usize));
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::GENERIC_TIFF));
        block_on(read(&*f, 0..100, Access::Metadata)).unwrap();
        scan_tiles(&f, 8 * MIB, 12 * MIB, 64 * KIB);
        assert!(f.ra.started(), "the scan started readahead");
        let (hits, gets) = (f.ra.hits(), rig.mem.gets());
        for _ in 0..100 {
            assert!(f.try_get(0..100).is_some());
        }
        assert_eq!(f.ra.hits(), hits, "header reads counted as readahead hits");
        assert_eq!(rig.mem.gets(), gets, "header reads started prefetches");
    }

    /// The same with exact ranges (iSyntax): a table read with `Access::Metadata` and read again by
    /// `try_get` starts no prefetch of the chunks after it (2 MiB would be fetched). A read of
    /// tiles in the same block, outside the table, is noted.
    #[test]
    fn a_table_read_again_starts_no_prefetch() {
        let rig = Rig::new();
        rig.mem.put("f", pattern((24 * MIB) as usize));
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::ISYNTAX));
        // a table past the first block, read as metadata
        let table = 6 * MIB + 100..6 * MIB + 200;
        block_on(read(&*f, table.clone(), Access::Metadata)).unwrap();
        block_on(read(&*f, 100..200, Access::Metadata)).unwrap();
        scan_tiles(&f, 8 * MIB, 12 * MIB, 64 * KIB);
        assert!(f.ra.started(), "the scan started readahead");
        let (prefetches, bytes) = (f.ra.prefetches(), rig.mem.bytes());
        for _ in 0..4 {
            assert!(f.try_get(table.clone()).is_some());
            assert!(f.try_get(100..200).is_some());
            assert!(f.try_get(table.start + 10..table.end - 10).is_some());
        }
        assert_eq!(
            (f.ra.prefetches(), rig.mem.bytes()),
            (prefetches, bytes),
            "table re-reads started prefetches"
        );
        // bytes of the table's block outside the table are a read of tiles
        let tiles = table.end..table.end + 1000;
        assert!(f.try_get(tiles.clone()).is_some());
        assert!(f.try_get(tiles.end..tiles.end + 1000).is_some());
        assert!(f.ra.prefetches() > prefetches, "tile reads were not noted");
    }

    /// Only `Access::Metadata` reads are kept apart: a tile fetched by `get` and read again by
    /// `try_get` once readahead runs is a read of tiles, noted, and continued (tile reads kept
    /// as metadata would never be noted). Block reads only: with exact ranges,
    /// a tile `get` fetched outside the chunks read ahead is not kept for `try_get`.
    #[test]
    fn a_tile_fetched_by_get_and_read_again_by_try_get_is_noted() {
        let rig = Rig::new();
        rig.mem.put("f", pattern((24 * MIB) as usize));
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::GENERIC_TIFF));
        scan_tiles(&f, 8 * MIB, 12 * MIB, 64 * KIB);
        assert!(f.ra.started(), "the scan started readahead");
        let tile = 16 * MIB + 100..16 * MIB + 1100;
        block_on(f.get(std::slice::from_ref(&tile), Access::Tiles)).unwrap();
        let (prefetches, gets) = (f.ra.prefetches(), rig.mem.gets());
        for _ in 0..2 {
            assert!(f.try_get(tile.clone()).is_some(), "the tile is in memory");
        }
        assert!(
            f.ra.prefetches() > prefetches && rig.mem.gets() > gets,
            "a tile read again by try_get was not noted"
        );
    }

    /// What a file read as metadata is kept merged, and within its bound.
    #[test]
    fn ranges_read_as_metadata_merge_within_a_bound() {
        let ra = Readahead::default();
        ra.read_as_metadata(&(10..20));
        ra.read_as_metadata(&(30..40));
        ra.read_as_metadata(&(20..30));
        ra.read_as_metadata(&(5..5));
        assert_eq!(lock(&ra.metadata).len(), 1);
        assert!(ra.is_metadata(&(10..40)) && ra.is_metadata(&(15..16)));
        assert!(!ra.is_metadata(&(9..12)) && !ra.is_metadata(&(39..41)));
        ra.read_as_metadata(&(0..100));
        assert_eq!(lock(&ra.metadata).iter().collect::<Vec<_>>(), [(&0, &100)]);
        for k in 1..=2 * MAX_METADATA as u64 {
            ra.read_as_metadata(&(k * 1000..k * 1000 + 10));
        }
        assert_eq!(lock(&ra.metadata).len(), MAX_METADATA);
        // a range touching one kept still merges past the bound
        ra.read_as_metadata(&(1010..1020));
        assert!(ra.is_metadata(&(1000..1020)));
        assert_eq!(lock(&ra.metadata).len(), MAX_METADATA);
    }

    /// Readahead's chunks of a file that reads exact ranges stay within their part of the
    /// block cache (half of it, 128 MiB at most), and do not push the
    /// file's blocks out; the chunks of a file with block reads are its blocks.
    #[test]
    fn readahead_chunks_stay_within_their_budget() {
        // the default store: 128 MiB of a GiB for chunks (64 MiB of 128 on 32-bit targets)
        let (_, budget) = Rig::new().store.inner().blocks.chunk_usage();
        assert_eq!(budget, CHUNK_BYTES);
        let len = 24 * MIB;
        let data = pattern(len as usize);
        let opts = StoreOptions::default().block_cache_bytes(8 * MIB);
        let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
        rig.mem.put("f", data.clone());
        rig.mem.put("g", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::ISYNTAX));
        let blocks = &rig.store.inner().blocks;
        assert_eq!(blocks.chunk_usage().1, 4 * MIB);
        // a header block, read before the scan
        block_on(read(&*f, MIB + 10..MIB + 20, Access::Metadata)).unwrap();
        let missed = scan(&f, &data, 2 * MIB, 22 * MIB, 64 * KIB);
        assert!(missed < 32, "{missed} of 320 reads waited for a request");
        let (used, budget) = blocks.chunk_usage();
        assert!(f.ra.fetched() >= 16 * MIB, "the scan was read ahead");
        assert!(
            used > 0 && used <= budget,
            "{used} bytes of chunks held, {budget} budget"
        );
        assert!(
            f.try_get(MIB + 10..MIB + 20).is_some(),
            "the header block stays"
        );
        assert!(blocks.usage().0 <= 8 * MIB);
        // block reads: the chunks are the blocks, outside the chunks' part
        let g = rig.open("g");
        g.advise(Advice::Profile(ProfileId::GENERIC_TIFF));
        blocks.clear();
        scan(&g, &data, 2 * MIB, 4 * MIB, 64 * KIB);
        assert!(g.ra.fetched() > 0);
        assert_eq!(blocks.chunk_usage().0, 0);
    }

    /// A disk tier that keeps nothing: the readahead of a blob runs its disk path.
    struct NoDisk;
    struct NoDiskObject;

    impl DiskTier for NoDisk {
        fn object(&self, _: &str, _: &str, _: u64, _: &Version) -> Option<Arc<dyn DiskObject>> {
            Some(Arc::new(NoDiskObject))
        }

        fn stats(&self) -> DiskStats {
            DiskStats::default()
        }
    }

    impl DiskObject for NoDiskObject {
        fn has(&self, _: &Range<u64>) -> bool {
            false
        }

        fn read_nowait(&self, _: &Range<u64>) -> Result<Option<Bytes>, OnDisk> {
            Ok(None)
        }

        fn read(&self, _: Range<u64>) -> BoxFut<'static, Option<Bytes>> {
            Box::pin(async { None })
        }

        fn claim(&self, r: &Range<u64>, _: u64) -> Claimed {
            Claimed {
                gaps: vec![r.clone()],
                guard: None,
                waits: Vec::new(),
            }
        }

        fn write(&self, _: u64, _: &Bytes) {}
    }

    /// A disk tier whose first `has` after [`Gate::arm`] waits until released, as a look at
    /// the spans of a mirror waits while an eviction removes its file (`Mirror::clear`).
    #[derive(Default)]
    struct Gate {
        entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl Gate {
        /// (told when `has` waits, to tell it to go on).
        fn arm(&self) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
            let (in_tx, in_rx) = std::sync::mpsc::channel();
            let (go_tx, go_rx) = std::sync::mpsc::channel();
            *lock(&self.entered) = Some(in_tx);
            *lock(&self.release) = Some(go_rx);
            (in_rx, go_tx)
        }
    }

    struct GatedDisk(Arc<Gate>);
    struct GatedObject(Arc<Gate>);

    impl DiskTier for GatedDisk {
        fn object(&self, _: &str, _: &str, _: u64, _: &Version) -> Option<Arc<dyn DiskObject>> {
            Some(Arc::new(GatedObject(self.0.clone())))
        }

        fn stats(&self) -> DiskStats {
            DiskStats::default()
        }
    }

    impl DiskObject for GatedObject {
        fn has(&self, _: &Range<u64>) -> bool {
            let entered = lock(&self.0.entered).take();
            if let Some(tx) = entered {
                let _ = tx.send(());
                let go = lock(&self.0.release).take();
                if let Some(rx) = go {
                    let _ = rx.recv();
                }
            }
            false
        }

        fn read_nowait(&self, _: &Range<u64>) -> Result<Option<Bytes>, OnDisk> {
            Ok(None)
        }

        fn read(&self, _: Range<u64>) -> BoxFut<'static, Option<Bytes>> {
            Box::pin(async { None })
        }

        fn claim(&self, r: &Range<u64>, _: u64) -> Claimed {
            Claimed {
                gaps: vec![r.clone()],
                guard: None,
                waits: Vec::new(),
            }
        }

        fn write(&self, _: u64, _: &Bytes) {}
    }

    /// A prefetch that waits on the disk tier (its spans held by an eviction's file I/O) holds
    /// the table of flights meanwhile in no case: every fetch of the store takes it.
    /// `try_get` starts its prefetches here too.
    #[test]
    fn a_prefetch_waiting_on_the_disk_holds_no_lock_of_the_fetches() {
        let rig = Rig::new();
        let gate = Arc::new(Gate::default());
        rig.store.set_disk(Arc::new(GatedDisk(gate.clone())));
        rig.mem.put("f", pattern((16 * MIB) as usize));
        let dir = RemoteDir::new(rig.store.inner().clone(), rig.mem.clone(), "").named("mem://x");
        let f = block_on(dir.open_remote("f")).unwrap();
        let a = f.ahead_of(f.blocks()).expect("readahead on");
        let (entered, go) = gate.arm();
        let scan = std::thread::spawn({
            let f = f.clone();
            move || f.note(a, &(2 * MIB..2 * MIB + 10), true, true)
        });
        entered
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the prefetch looked at the disk");
        let (tx, rx) = std::sync::mpsc::channel();
        let fetch = std::thread::spawn({
            let inner = rig.store.inner().clone();
            move || {
                drop(inner.flights.table());
                let _ = tx.send(());
            }
        });
        let free = rx.recv_timeout(std::time::Duration::from_secs(2));
        go.send(()).unwrap();
        scan.join().unwrap();
        fetch.join().unwrap();
        assert!(free.is_ok(), "a fetch waited for the disk");
        assert!(f.ra.fetched() > 0, "the prefetch went on");
    }

    /// A disk tier whose spans lock is always busy: `has` answers `true` (a prefetch skips),
    /// `has_if_free` cannot tell, and no byte is on disk.
    struct BusyDisk;
    struct BusyObject;

    impl DiskTier for BusyDisk {
        fn object(&self, _: &str, _: &str, _: u64, _: &Version) -> Option<Arc<dyn DiskObject>> {
            Some(Arc::new(BusyObject))
        }

        fn stats(&self) -> DiskStats {
            DiskStats::default()
        }
    }

    impl DiskObject for BusyObject {
        fn has(&self, _: &Range<u64>) -> bool {
            true
        }

        fn has_if_free(&self, _: &Range<u64>) -> Option<bool> {
            None
        }

        fn read_nowait(&self, _: &Range<u64>) -> Result<Option<Bytes>, OnDisk> {
            Ok(None)
        }

        fn read(&self, _: Range<u64>) -> BoxFut<'static, Option<Bytes>> {
            Box::pin(async { None })
        }

        fn claim(&self, r: &Range<u64>, _: u64) -> Claimed {
            Claimed {
                gaps: vec![r.clone()],
                guard: None,
                waits: Vec::new(),
            }
        }

        fn write(&self, _: u64, _: &Bytes) {}
    }

    /// A fetch that finds the spans lock busy does not count its request as read from disk
    /// (`fetch_ranges`): it is a fresh request sent to the store, noted as one, and no read
    /// served by readahead. Here the second of two adjacent reads continues the first upwards.
    #[test]
    fn a_busy_spans_lock_is_not_a_disk_hit_for_a_fetch() {
        let rig = Rig::new();
        rig.store.set_disk(Arc::new(BusyDisk));
        rig.mem.put("f", pattern((16 * MIB) as usize));
        let dir = RemoteDir::new(rig.store.inner().clone(), rig.mem.clone(), "").named("mem://x");
        let f = block_on(dir.open_remote("f")).unwrap();
        assert!(f.ahead_of(f.blocks()).is_some(), "readahead on");
        block_on(f.get(&[2 * MIB..2 * MIB + 10], Access::Tiles)).unwrap();
        block_on(f.get(&[2 * MIB + 10..2 * MIB + 20], Access::Tiles)).unwrap();
        assert_eq!(
            f.ra.up.load(Ordering::Relaxed),
            1,
            "the second request was sent to the store"
        );
        assert_eq!(f.ra.hits.load(Ordering::Relaxed), 0);
    }

    /// I8: an object a server says is 2^62 bytes long makes no bitmap of its chunks on disk
    /// (256 GiB before the bound, the process aborted); its reads go on.
    #[test]
    fn the_on_disk_bitmap_of_a_huge_object_is_not_made() {
        let rig = Rig::new();
        rig.store.set_disk(Arc::new(NoDisk));
        rig.mem.put("f", pattern(64 << 10));
        let dir = RemoteDir::new(rig.store.inner().clone(), rig.mem.clone(), "").named("mem://x");
        let mut f = block_on(dir.open_remote("f")).unwrap();
        Arc::get_mut(&mut f).unwrap().len = 1 << 62;
        f.advise(Advice::Sequential);
        block_on(f.get(&[0..10], Access::Scan)).unwrap();
        assert!(f.ra.fetched() > 0, "a prefetch was asked for");
        assert!(f.ra.on_disk.get().is_some_and(|b| b.is_empty()));
        assert!(!f.prefetched(f.ahead_of(f.blocks()).unwrap(), &(0..10)));
        // a file within the bound has its bitmap
        let g = block_on(dir.open_remote("f")).unwrap();
        g.advise(Advice::Sequential);
        block_on(g.get(&[0..10], Access::Scan)).unwrap();
        assert!(g.ra.on_disk.get().is_some_and(|b| !b.is_empty()));
    }
}
