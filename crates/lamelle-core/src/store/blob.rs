//! A file in a store: one version of an object.

use std::{
    ops::Range,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use bytes::Bytes;
use futures_util::future::{AbortHandle, Abortable, FutureExt, Shared, pending, select};

use super::{
    blocks::Blocks,
    limiter::Target,
    policy::Policy,
    readahead::{Ahead, Found, Prefetches, Readahead},
    state::Inner,
    trace::Recorder,
};
use crate::core::{
    cursor::wide,
    error::Result,
    io::{Access, Advice, Blob, BoxFut, METADATA_BLOCK_BYTES, MaybeSend, ToFetch, Version},
    sync::lock,
    task::Spawn,
};

/// The least step of a file that reads far ahead of its scans.
const LARGE_STEP: u64 = 2 << 20;

/// One version of an object in a store.
pub(super) struct RemoteBlob {
    pub(super) store: Arc<Inner>,
    /// The version ranged GETs ask for.
    pub(super) target: Target,
    pub(super) len: u64,
    /// The id of the object's version (`version`): its cached blocks are those of every open
    /// of this version.
    pub(super) id: u64,
    /// The fetch policy of the file's format, set once it is known.
    pub(super) profile: OnceLock<Policy>,
    /// Blocks read before the policy was set (blocks of the default size): if the format's
    /// blocks are smaller, they are cut into those.
    pub(super) early: Mutex<Vec<u64>>,
    /// What its last reads were, and whether reading ahead of them pays.
    pub(super) ra: Readahead,
    /// The ranges its open reads, while its open traces them.
    pub(super) trace: Recorder,
    /// [`Blob::store_waits`].
    pub(super) waits: AtomicU64,
    /// Ends the prefetches it started when it is dropped.
    pub(super) alive: Alive,
}

/// The life of a file, for the work it starts that nobody waits for (its prefetches): dropped
/// with the file, it ends that work, whether it waits in the spawner's queue (never sent) or is
/// in the air (its request cancelled). A flight a reader joined meanwhile is the reader's too,
/// and goes on for it. A read has one too, for the prefetches it starts, until its bytes are here.
pub(super) struct Alive {
    end: Option<AbortHandle>,
    /// Ready once the file is dropped.
    gone: Shared<BoxFut<'static, ()>>,
}

impl Default for Alive {
    fn default() -> Alive {
        let (end, on) = AbortHandle::new_pair();
        let gone: BoxFut<'static, ()> = Box::pin(Abortable::new(pending::<()>(), on).map(|_| ()));
        Alive {
            end: Some(end),
            gone: gone.shared(),
        }
    }
}

impl Drop for Alive {
    fn drop(&mut self) {
        if let Some(end) = &self.end {
            end.abort();
        }
    }
}

impl Alive {
    /// Leaves the work it started to go on.
    pub(super) fn done(mut self) {
        self.end = None;
    }

    /// Gives work that nobody waits for any more to `spawner`, while the file is there.
    pub(super) fn keeper(
        &self,
        spawner: &Arc<dyn Spawn>,
    ) -> impl FnOnce(BoxFut<'static, ()>) + MaybeSend + Unpin + 'static {
        let (end, gone, spawner) = (self.end.clone(), self.gone.clone(), Arc::downgrade(spawner));
        move |work| {
            if !end.is_some_and(|end| end.is_aborted())
                && let Some(spawner) = spawner.upgrade()
            {
                spawner.spawn(Box::pin(select(gone, work).map(drop)));
            }
        }
    }

    /// `work`, ended once the file is dropped: never started when the file is gone before
    /// it runs.
    pub(super) fn bound(&self, work: BoxFut<'static, ()>) -> BoxFut<'static, ()> {
        let gone = self.gone.clone();
        // the file's end first: work that waited past it never starts
        Box::pin(select(gone, work).map(|_| ()))
    }
}

/// Most blocks remembered as read before the format was known.
const MAX_EARLY: usize = 4096;

impl RemoteBlob {
    /// The fetch policy of the file's format, the table's unknown-format one until it is known.
    pub(super) fn policy(&self) -> Policy {
        self.profile
            .get()
            .copied()
            .unwrap_or_else(|| self.store.policy.unknown())
    }

    /// Sets the policy of the file's format (once, before reads; later calls are ignored).
    pub(super) fn set_policy(&self, p: Policy) {
        let old = self.blocks();
        if self.profile.set(p).is_err() {
            return;
        }
        // smaller blocks than before: the blocks the open fetched before its format was known
        // (the header, the directories) go on serving as the smaller blocks they hold
        let early = std::mem::take(&mut *lock(&self.early));
        let Blocks { id, block } = self.blocks();
        let (old_id, old_block) = (old.id, old.block);
        if block >= old_block {
            return;
        }
        let per = old_block / block;
        let step = usize::try_from(block).unwrap_or(usize::MAX);
        for b in early {
            if let Some(old) = self.store.blocks.peek(old_id, b) {
                for (k, a) in (0..old.len()).step_by(step).enumerate() {
                    let z = a.saturating_add(step).min(old.len());
                    self.store
                        .blocks
                        .insert_cut(id, b * per + wide(k), &old, a..z);
                }
            }
        }
    }

    /// Notes the blocks of `ranges`, cut as `at`, as read before the policy was set.
    /// A block is kept once: mentioning it again must not use up one of the [`MAX_EARLY`]
    /// places, or a later block is dropped and not cut when the format's size is set.
    pub(super) fn note_early(&self, at: Blocks, ranges: &[Range<u64>]) {
        let mut early = lock(&self.early);
        for r in ranges {
            for b in at.holding(&(r.start..r.end.min(self.len))) {
                if early.contains(&b) {
                    continue;
                }
                if early.len() >= MAX_EARLY {
                    return;
                }
                early.push(b);
            }
        }
    }

    /// Starts `prefetches` ([`Self::note`]), which end with the file.
    pub(super) fn start(&self, prefetches: Prefetches) {
        for work in prefetches {
            self.store.spawner.spawn(self.alive.bound(work));
        }
    }

    /// Starts `prefetches` for a read that waits: they end with the file, or when the read is dropped
    /// before the life returned is done.
    pub(super) fn start_for_read(&self, prefetches: Prefetches) -> Option<Alive> {
        if prefetches.is_empty() {
            return None;
        }
        let read = Alive::default();
        self.start(
            prefetches
                .into_iter()
                .map(|work| read.bound(work))
                .collect(),
        );
        Some(read)
    }

    /// Every block of `r`, cut as `at`, is in the block cache.
    pub(super) fn cached(&self, at: Blocks, r: &Range<u64>) -> bool {
        !r.is_empty()
            && self.store.blocks.enabled()
            && at
                .holding(r)
                .all(|b| self.store.blocks.peek(at.id, b).is_some())
    }
}

impl Blob for RemoteBlob {
    fn len(&self) -> u64 {
        self.len
    }

    /// The object version: without one, every open gets a new id, and versions cannot be
    /// told apart.
    fn version(&self) -> Option<Version> {
        self.target.version.clone()
    }

    /// The back-end's name of the object (a binding's URL), when it gives one.
    fn place(&self) -> Option<String> {
        self.target.backend.backend().place(&self.target.key)
    }

    /// From the disk tier, beside the object's own bytes: none without one, or for an object
    /// whose version has no strong entity tag.
    fn kept_table(&self, name: &str) -> Option<Bytes> {
        self.target.disk.as_ref()?.table(name)
    }

    fn keep_table(&self, name: &str, table: &dyn Fn() -> Bytes) {
        if let Some(d) = &self.target.disk {
            d.keep_table(name, table);
        }
    }

    /// The bytes of `range` when every block holding them is cached, or every readahead chunk:
    /// a slice of the block when they are in one, no copy. Readahead notes what it answers once
    /// it has started on the file, and may start fetching ahead of it; nothing here waits. While
    /// the file's open is traced, what it finds here is part of its trace: another open may have
    /// brought it, and the next one may find nothing in memory.
    fn try_get(&self, range: Range<u64>) -> Option<Bytes> {
        let at = self.blocks();
        let blocks = &self.store.blocks;
        if let Some(b) = blocks.range(at.id, at.block, self.len, &range) {
            self.store.limiter.meter().asked(wide(b.len()));
            self.trace.note_held(&range);
            if self.ra.started()
                && let Some(a) = self.ahead_of(at)
            {
                let found = Found::InMemory {
                    chunks: a.chunks == at,
                    started: true,
                };
                self.start(self.note(a, &range, found, Access::Tiles));
            }
            return Some(b);
        }
        // the chunks of a file that reads exact ranges, kept apart from its blocks
        if !self.ra.started() {
            return None;
        }
        let a = self.ahead_of(at).filter(|a| a.chunks != at)?;
        let b = blocks.range(a.chunks.id, a.chunks.block, self.len, &range)?;
        self.store.limiter.meter().asked(wide(b.len()));
        let found = Found::InMemory {
            chunks: true,
            started: true,
        };
        self.start(self.note(a, &range, found, Access::Tiles));
        Some(b)
    }

    /// [`Blob::try_get`] of one read's batch (`read_many`). A batch answered whole from memory
    /// before readahead started on the file is noted too, as every read
    /// of tiles is: a scan's first tiles, in the block its level's tables came in, then read
    /// ahead at once (a BIF scan sent three more serial requests without it). A metadata
    /// batch (`why`), and what the file read as metadata, is only remembered
    /// ([`Self::note`]): metadata reads take no part in readahead. A batch
    /// that misses is noted where it is fetched, which sends its blocks and those ahead in one
    /// request.
    fn try_get_batch(&self, ranges: &[Range<u64>], why: Access) -> Vec<Option<Bytes>> {
        let started = self.ra.started();
        let got: Vec<Option<Bytes>> = ranges.iter().map(|r| self.try_get(r.clone())).collect();
        if started || !got.iter().all(Option::is_some) {
            return got;
        }
        let Some(a) = self.ahead_of(self.blocks()) else {
            return got;
        };
        let found = Found::InMemory {
            chunks: a.chunks == self.blocks(),
            started: false,
        };
        for r in ranges {
            self.start(self.note(a, r, found, why));
        }
        got
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], why: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        // a long metadata range is read exactly: a replay must not bring it in as blocks
        let longest = if why == Access::Metadata {
            METADATA_BLOCK_BYTES
        } else {
            u64::MAX
        };
        self.trace.note(ranges, longest);
        Box::pin(self.fetch_ranges(ranges, why))
    }

    fn get_spare<'a>(
        &'a self,
        ranges: &'a [Range<u64>],
        why: Access,
    ) -> BoxFut<'a, Result<Vec<Bytes>>> {
        Box::pin(self.fetch_spare(ranges, why))
    }

    fn to_fetch(&self, ranges: &[Range<u64>]) -> ToFetch {
        self.missing(ranges)
    }

    fn store_waits(&self) -> u64 {
        self.waits.load(Ordering::Relaxed)
    }

    fn fetch_ahead(&self, ranges: Vec<Range<u64>>) -> Option<Box<dyn MaybeSend>> {
        let read = self.start_for_read(self.prefetch(&ranges))?;
        Some(Box::new(read))
    }

    fn advise(&self, advice: Advice) {
        match advice {
            Advice::Profile(id) => self.set_policy(self.store.policy.get(id)),
            // what an open says it will need is part of its trace, as what it reads
            Advice::WillNeed(ranges) => {
                self.trace.note(&ranges, u64::MAX);
                self.start(self.prefetch(&ranges));
            }
            Advice::Sequential => self.ra.set_sequential(),
            // Steps this large, with the disk tier, bring much that the windows prepared bring too.
            // Without it, or in smaller ones, they come before the first of these windows do
            Advice::Led { on, alone } => {
                let is_large = |a: Ahead| a.least >= LARGE_STEP;
                let of_both = self.target.disk.is_some()
                    && self.ahead_of(self.blocks()).is_some_and(is_large);
                self.ra.set_led(on && (alone || of_both));
            }
        }
    }
}
