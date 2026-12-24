//! The owner of one read's caches, pool, buffers, limits and spawner.
//!
//! Two values share nothing. The facade's engine adds drivers and files on top of this.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    thread::available_parallelism,
};

use super::{
    buf::BufPool,
    cache::{CacheStats, ChunkCache},
    chunk::{ChunkKey, SlideId},
    error::Result,
    exec::{DecodePool, PoolStats},
    geom::Rect,
    io::BoxFut,
    limits::Limits,
    plan::{MetaCache, SharedTables},
    source::{CacheClass, Decoders},
    task::Spawn,
    telemetry::{EngineReads, Sharded},
    tuning::Tuning,
};

/// What a read needs, apart from the slide. Cheap to clone: clones share the caches and the pool.
#[derive(Clone)]
pub struct Core {
    inner: std::sync::Arc<Inner>,
}

struct Inner {
    reads: Sharded<EngineReads>,
    limits: Limits,
    chunks: ChunkCache,
    derived: ChunkCache,
    meta: MetaCache,
    pool: DecodePool,
    bufs: BufPool,
    decoders: std::sync::Arc<dyn Decoders>,
    spawner: std::sync::Arc<dyn Spawn>,
    tuning: Tuning,
    variants: std::sync::Mutex<Variants>,
    /// Chunks a read decoded a part of ([`Core::first_part`]).
    parts: std::sync::Mutex<Parts>,
    /// The windows of the last reads that could decode a part, by slide, image, level and
    /// reduction: each in its own pixels ([`Core::near_recent`]).
    windows: std::sync::Mutex<Windows>,
}

/// The windows [`Core::near_recent`] compares: of one slide, image, level and reduction.
pub(crate) type WindowKey = (SlideId, u16, u16, u8);

/// The chunks [`Core::first_part`] remembers, in two generations: when `now` holds half of
/// [`PART_KEYS`], `old` is dropped and `now` becomes `old`. A chunk is forgotten after at
/// least half of [`PART_KEYS`] others, and never all at once.
#[derive(Default)]
struct Parts {
    now: HashSet<ChunkKey>,
    old: HashSet<ChunkKey>,
}

/// The windows [`Core::near_recent`] remembers, by level, and the levels from the least to
/// the most recently read: past [`RECENT_LEVELS`], the least recent one is forgotten.
#[derive(Default)]
struct Windows {
    by_level: HashMap<WindowKey, VecDeque<Seen>>,
    order: VecDeque<WindowKey>,
}

/// A window read, whether it lay near one read before it, and what [`Core::near_recent`]
/// answered.
struct Seen {
    window: Rect,
    near: bool,
    answer: bool,
}

/// Chunks [`Core::first_part`] remembers at most ([`Parts`]).
pub(crate) const PART_KEYS: usize = 4096;

/// Windows [`Core::near_recent`] remembers a level, and levels it remembers.
const RECENT_WINDOWS: usize = 16;
pub(crate) const RECENT_LEVELS: usize = 64;

/// Numbers of the option sets that change derived pixels ([`Core::variant_of`]), from the set
/// asked for the longest ago to the last one asked for.
struct Variants {
    known: Vec<(Box<[u8]>, u32)>,
    next: u32,
}

/// Option sets a core remembers: past them, the set asked for the longest ago is forgotten, and
/// gets another number when it is asked for again (its earlier pieces are not shared, still
/// correct).
const VARIANT_SETS: usize = 64;

/// The pieces [`Core::new`] builds from.
pub struct CoreParts {
    pub limits: Limits,
    /// Byte budget of the decoded-chunk cache.
    pub chunk_cache: u64,
    /// Byte budget of the metadata cache.
    pub metadata_cache: u64,
    /// Byte budget of composed levels, separate so they do not evict stored tiles.
    pub derived_cache: u64,
    /// Pool threads. 0 is one per core.
    pub threads: usize,
    pub decoders: std::sync::Arc<dyn Decoders>,
    pub spawner: std::sync::Arc<dyn Spawn>,
    pub tuning: Tuning,
}

/// What [`Core::stats`] reports: the three caches and the decode pool.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CoreStats {
    pub chunks: CacheStats,
    pub derived: CacheStats,
    pub metadata: CacheStats,
    pub pool: PoolStats,
}

impl Core {
    /// Builds the caches, the pool and the buffer pool.
    ///
    /// # Errors
    ///
    /// `limits` is 0 or past its ceiling, or the OS cannot start the pool's threads.
    pub fn new(parts: CoreParts) -> Result<Core> {
        Core::new_shared(parts, None)
    }

    /// [`Core::new`], its metadata cache connected to `shared`: tables of
    /// [`Tables::parsed_shared`](super::plan::Tables::parsed_shared) are asked of other engines
    /// and given to them.
    ///
    /// # Errors
    ///
    /// As [`Core::new`].
    pub fn new_shared(
        parts: CoreParts,
        shared: Option<std::sync::Arc<dyn SharedTables>>,
    ) -> Result<Core> {
        parts.limits.check()?;
        let threads = if parts.threads == 0 {
            available_parallelism().map(|n| n.get()).unwrap_or(1)
        } else {
            parts.threads
        };
        let bufs = BufPool::new(BufPool::limit_for(parts.chunk_cache));
        let pool = DecodePool::new(threads, parts.decoders.clone(), bufs.clone(), parts.limits)?;
        Ok(Core {
            inner: std::sync::Arc::new(Inner {
                reads: Sharded::default(),
                limits: parts.limits,
                chunks: ChunkCache::new(parts.chunk_cache),
                derived: ChunkCache::new(parts.derived_cache),
                meta: MetaCache::new(parts.metadata_cache).with_shared(shared),
                pool,
                bufs,
                decoders: parts.decoders,
                spawner: parts.spawner,
                tuning: parts.tuning,
                variants: std::sync::Mutex::new(Variants {
                    known: Vec::new(),
                    next: 1,
                }),
                parts: std::sync::Mutex::new(Parts::default()),
                windows: std::sync::Mutex::new(Windows::default()),
            }),
        })
    }

    /// The number of the option set `key` (its bytes say every option that changes the pixels
    /// of a derived level): the same for equal keys while the core remembers the set, never
    /// another set's, at least 1 and below `max`.
    ///
    /// # Errors
    ///
    /// Every number below `max` was handed out: the core made that many sets.
    pub(crate) fn variant_of(&self, key: &[u8], max: u32) -> Result<u32> {
        let mut v = super::sync::lock(&self.inner.variants);
        if let Some(at) = v.known.iter().position(|(k, _)| **k == *key) {
            let set = v.known.remove(at);
            let id = set.1;
            v.known.push(set);
            return Ok(id);
        }
        let id = v.next;
        if id >= max {
            return Err(super::error::InvalidRequest::Settings(
                "too many option sets of derived levels on one engine".into(),
            )
            .into());
        }
        v.next = id.saturating_add(1);
        if v.known.len() == VARIANT_SETS {
            v.known.remove(0);
        }
        v.known.push((key.into(), id));
        Ok(id)
    }

    #[must_use]
    pub fn limits(&self) -> &Limits {
        &self.inner.limits
    }

    #[must_use]
    pub fn cache(&self, class: CacheClass) -> &ChunkCache {
        match class {
            CacheClass::Chunks => &self.inner.chunks,
            CacheClass::Derived => &self.inner.derived,
        }
    }

    #[must_use]
    pub fn pool(&self) -> &DecodePool {
        &self.inner.pool
    }

    #[must_use]
    pub fn bufs(&self) -> &BufPool {
        &self.inner.bufs
    }

    #[must_use]
    pub fn decoders(&self) -> &dyn Decoders {
        self.inner.decoders.as_ref()
    }

    /// Empties the chunk caches and the metadata cache. The free pixel buffers stay, within their
    /// limit, for the reads that follow: freed here, they would be allocated again beside the memory
    /// the allocator has not given back yet. Claims in flight go on.
    pub(crate) fn clear(&self) {
        self.inner.chunks.clear();
        self.inner.derived.clear();
        self.inner.meta.clear();
        *super::sync::lock(&self.inner.parts) = Parts::default();
        *super::sync::lock(&self.inner.windows) = Windows::default();
    }

    /// True when `window`, a read of `level` (slide, image, level, reduction), lies within one
    /// of its own sizes of a window of the last [`RECENT_WINDOWS`] reads of that level: a
    /// viewer panning or a scan, which will ask for the chunks around it next, and so reads
    /// them whole. A read far from all of them is a random access, unless more than half of
    /// those reads were near the ones before them: then it is a viewer that jumped, whose next
    /// reads will be around it, and it counts as near too. So does a read with fewer than
    /// `after` reads of the level before it, which do not tell yet what they are. The window is
    /// remembered either way, once: the same window again right after (the next band of one
    /// read) gets the answer its first band got.
    /// It remembers [`RECENT_LEVELS`] levels: a new one past them forgets the least recently
    /// read one only.
    pub(crate) fn near_recent(&self, level: WindowKey, window: Rect, after: usize) -> bool {
        let grown = Rect::new(
            window.x.saturating_sub(i64::from(window.w)),
            window.y.saturating_sub(i64::from(window.h)),
            window.w.saturating_mul(3),
            window.h.saturating_mul(3),
        );
        let mut all = super::sync::lock(&self.inner.windows);
        let all = &mut *all;
        if let Some(at) = all.order.iter().position(|l| *l == level) {
            all.order.remove(at);
        } else if all.order.len() >= RECENT_LEVELS
            && let Some(least) = all.order.pop_front()
        {
            all.by_level.remove(&least);
        }
        all.order.push_back(level);
        let seen = all.by_level.entry(level).or_default();
        if let Some(last) = seen.back().filter(|last| last.window == window) {
            return last.answer;
        }
        let near = seen.iter().any(|s| grown.intersect(&s.window).is_some());
        let near_before = seen.iter().filter(|s| s.near).count();
        let answer = near || seen.len() < after || 2 * near_before > seen.len();
        if seen.len() >= RECENT_WINDOWS {
            seen.pop_front();
        }
        seen.push_back(Seen {
            window,
            near,
            answer,
        });
        answer
    }

    /// True the first time a read asks to decode a part of chunk `key` (and the core
    /// remembers the chunk), false once a read did: [`RegionDecode::Large`] decodes a part
    /// of a chunk once, and the chunk whole, cached, when a read needs it again. It remembers
    /// up to [`PART_KEYS`] chunks: a chunk is forgotten after at least half as many others,
    /// and is then decoded in part once more.
    ///
    /// [`RegionDecode::Large`]: super::tuning::RegionDecode::Large
    pub(crate) fn first_part(&self, key: ChunkKey) -> bool {
        let mut parts = super::sync::lock(&self.inner.parts);
        if parts.now.contains(&key) || parts.old.contains(&key) {
            return false;
        }
        if parts.now.len() >= PART_KEYS / 2 {
            parts.old = std::mem::take(&mut parts.now);
        }
        parts.now.insert(key)
    }

    /// The metadata cache of [`Tables`](super::plan::Tables).
    #[must_use]
    pub(crate) fn meta(&self) -> &MetaCache {
        &self.inner.meta
    }

    #[must_use]
    pub(crate) fn tuning(&self) -> &Tuning {
        &self.inner.tuning
    }

    #[must_use]
    pub(crate) fn spawner(&self) -> &dyn Spawn {
        self.inner.spawner.as_ref()
    }

    /// Starts `fut` on the spawner's non-blocking lane.
    ///
    /// The listed signature has no slide, so it cannot see [`SlideState::blocking_io`](super::exec::SlideState).
    /// The executor picks the lane with [`Core::spawn_on`].
    pub fn spawn(&self, fut: BoxFut<'static, ()>) {
        self.inner.spawner.spawn(fut);
    }

    /// `blocking`: the future may block its thread (a local slide). Otherwise it only awaits.
    pub(crate) fn spawn_on(&self, blocking: bool, fut: BoxFut<'static, ()>) {
        if blocking {
            // the thread may be preparing something: it stops at its next tile, and begins this
            let arriving = self.pool().arrives();
            self.inner.spawner.spawn_blocking(Box::pin(async move {
                drop(arriving);
                fut.await;
            }));
        } else {
            self.inner.spawner.spawn(fut);
        }
    }

    /// As [`Core::spawn_on`], for work nobody has asked for yet.
    pub(crate) fn spawn_ahead(&self, blocking: bool, fut: BoxFut<'static, ()>) {
        if blocking {
            self.inner.spawner.spawn_blocking(fut);
        } else {
            self.inner.spawner.spawn(fut);
        }
    }

    /// A handle that tells whether this core is still alive, for the tests of who releases
    /// it last.
    #[cfg(test)]
    pub(crate) fn watch(&self) -> CoreWatch {
        CoreWatch(std::sync::Arc::downgrade(&self.inner))
    }

    #[must_use]
    pub fn stats(&self) -> CoreStats {
        CoreStats {
            chunks: self.inner.chunks.stats(),
            derived: self.inner.derived.stats(),
            metadata: self.inner.meta.stats(),
            pool: self.inner.pool.stats(),
        }
    }

    pub(crate) fn reads(&self) -> &Sharded<EngineReads> {
        &self.inner.reads
    }
}

/// Whether a core is still alive ([`Core::watch`]).
#[cfg(test)]
pub(crate) struct CoreWatch(std::sync::Weak<Inner>);

#[cfg(test)]
impl CoreWatch {
    pub(crate) fn alive(&self) -> bool {
        self.0.strong_count() > 0
    }
}
