//! What a read does, and where the bytes of the chunks it must produce are.
//!
//! [`plan`] names the chunks and where they paint. It does no I/O. [`resolve`] names the bytes
//! of the stored steps this read owns, and may ask for table bytes it does not have yet.
//! [`Tables`] is that read's view of the lazily loaded tables.

use std::{
    any::{Any, TypeId},
    collections::{BTreeMap, HashMap},
    fmt,
    future::Future,
    hash::{Hash, Hasher},
    ops::Range,
    pin::Pin as Pinned,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll, Waker},
};

use bytes::Bytes;
use smallvec::SmallVec;

use super::{
    chunk::{ChunkKey, ChunkKind, SlideId, pack_region},
    cursor::{saturating_usize, wide},
    error::{CorruptKind, Error, InvalidRequest, Limit, Result, corrupt, exceeded},
    geom::{Extent, Grid, Point, Rect, Size},
    io::{Blob, Version, within},
    limits::Limits,
    source::{
        BlobId, ChunkIndex, DerivedKey, ImageDesc, Layout, LevelSource, Loc, SlideDesc, Synthesize,
    },
    sync::lock,
};

/// A copy of part of a decoded chunk into the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Paint {
    /// The step whose chunk is painted: an index in the plan's steps.
    pub step: u32,
    /// Where the pixels go, in the pixels of the level. Never empty.
    pub dst: Rect,
    /// The chunk pixel painted at the top-left corner of `dst`.
    pub src: Point,
}

/// Which chunks a rectangle touches, and where they paint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub steps: Vec<Step>,
    /// In paint order: later is on top.
    pub paints: Vec<Paint>,
    /// True when two paints overlap, so their order has to be respected.
    pub ordered: bool,
}

/// One chunk or piece the read produces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub key: ChunkKey,
    pub what: StepKind,
}

/// A stored chunk of the level, or a piece of its synthesizer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepKind {
    /// A chunk of the level's index.
    Stored { chunk: u64 },
    /// A piece of the level's [`Synthesize`].
    Derived { piece: Rect },
}

/// [`plan`] or [`resolve`] could not finish. `Need` names table bytes; the executor fetches
/// them and calls again. `Wait`: another read builds a table this one needs
/// ([`Tables::parsed`]); the executor waits for it (`Tables::wait`) and calls again. A driver
/// passes `Wait` on as it is. `Fail` is final.
#[derive(Debug)]
pub enum PlanError {
    Need(Need),
    Wait(TableWait),
    Fail(Error),
}

/// A table another read is building: what `Tables::wait` awaits.
pub struct TableWait {
    key: MetaKey,
    waiter: TableWaiter,
}

impl fmt::Debug for TableWait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TableWait")
    }
}

/// Table bytes one round needs. Neighbours are already coalesced by the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Need {
    pub wants: SmallVec<[(BlobId, Range<u64>); 2]>,
}

/// A parsed table's identity inside one slide.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TableId {
    pub image: u16,
    pub level: u16,
    pub tag: u32,
}

/// Where the bytes of one stored step are, or that the chunk is not stored.
#[derive(Clone, Debug)]
pub enum Resolved {
    /// `heavy`: the chunk's pixels are at least
    /// [`Decoders::heavy_pixels`](super::source::Decoders::heavy_pixels).
    Stored { loc: Loc, heavy: bool },
    /// `locate_many` said `None`: apply
    /// [`LevelSource::missing`](super::source::LevelSource::missing).
    Missing,
}

/// Parsed tables shared with other engines: a browser page runs one engine per worker,
/// and a table that is costly to build (a DICOM frame index walked over the whole pixel data)
/// is built by one of them and given to the others through the page. A key names one table of
/// one version of one file at one place (its URL). What [`SharedTables::get`] returns comes from
/// another engine: untrusted bytes, checked as a parse is.
pub trait SharedTables: Send + Sync {
    /// The bytes of `key` another engine gave, if any. Never waits.
    fn get(&self, key: &str) -> Option<Bytes>;
    /// The bytes of `key`, built by this engine.
    fn give(&self, key: &str, bytes: Bytes);
}

/// The lazily loaded tables of one core, with their own byte budget.
pub struct MetaCache {
    budget: u64,
    /// Where tables of [`Tables::parsed_shared`] are asked for first and given once built.
    shared: Option<Arc<dyn SharedTables>>,
    inner: Mutex<MetaInner>,
    /// Parsed tables being built, by key: one read builds a table, the reads that need it
    /// meanwhile wait for it. An entry lives while its claim does: at most one per read.
    flights: Mutex<HashMap<MetaKey, Arc<TableSlot>>>,
}

/// One parsed table being built: how it ended, and who waits to know.
#[derive(Default)]
struct TableSlot {
    state: Mutex<TableSlotState>,
}

#[derive(Default)]
struct TableSlotState {
    done: Option<TableOutcome>,
    wakers: Vec<Waker>,
    /// Waiters that exist, polled or not: an error is shared only when somebody waits.
    interest: usize,
}

/// How the build of a parsed table ended.
#[derive(Clone)]
enum TableOutcome {
    /// The table and its weight.
    Ready(Arc<dyn Any + Send + Sync>, u64),
    Failed(Arc<Error>),
    /// The claim was dropped without a result: its read gave up (an error elsewhere, a fetch
    /// that failed, a panic, a read dropped, its need loop ended).
    Abandoned,
    /// Its read gave the claim up to wait for a table another read builds: the
    /// build did not end, it was put off. The waiters call again as after a `Wait`.
    Yielded,
}

/// The right, and the duty, to build one parsed table. It always resolves: published with the
/// table, or with the build's error, or abandoned when dropped.
struct TableClaim<'a> {
    cache: &'a MetaCache,
    key: MetaKey,
    slot: Arc<TableSlot>,
    open: bool,
}

/// The wait for a parsed table another read builds.
struct TableWaiter {
    slot: Arc<TableSlot>,
    /// Its waker's place in the slot, once it waited.
    at: Option<usize>,
}

struct MetaInner {
    bytes: u64,
    /// Least recently used first: the tick of each entry's last use. A touch moves one entry
    /// in `O(log n)`, not by a scan of every entry under the core's one lock.
    order: BTreeMap<u64, MetaKey>,
    next_tick: u64,
    map: HashMap<MetaKey, MetaEntry>,
    /// Parsed table bytes attributed to each slide. Raw table bytes are not counted here: a
    /// read pins them and counts them once there; their copy in this cache is the
    /// same bytes, bounded by the cache's own budget. A slide without such bytes has no entry.
    slides: HashMap<SlideId, u64>,
    /// Parsed tables evicted so far (and clears): a read that holds tables the cache kept
    /// counts them again only when this moved ([`Tables::used`]).
    evictions: u64,
    /// Lookups that found their entry, and lookups that did not. Counted under the lock the
    /// lookup already holds, so they cost no shared write of their own.
    hits: u64,
    misses: u64,
}

struct MetaEntry {
    weight: u64,
    slide: SlideId,
    tick: u64,
    value: MetaVal,
}

enum MetaVal {
    Bytes(Bytes),
    Parsed(Arc<dyn Any + Send + Sync>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MetaKey {
    Bytes {
        slide: SlideId,
        blob: u32,
        start: u64,
        end: u64,
    },
    Parsed {
        slide: SlideId,
        image: u16,
        level: u16,
        tag: u32,
        ty: TypeId,
    },
}

impl Hash for MetaKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match *self {
            MetaKey::Bytes {
                slide,
                blob,
                start,
                end,
            } => (slide, blob, start, end).hash(state),
            MetaKey::Parsed {
                slide,
                image,
                level,
                tag,
                ty,
            } => (slide, image, level, tag, ty).hash(state),
        }
    }
}

impl MetaCache {
    /// A cache of `budget` bytes. With 0 it keeps nothing.
    #[must_use]
    pub fn new(budget: u64) -> MetaCache {
        MetaCache {
            budget,
            shared: None,
            inner: Mutex::new(MetaInner {
                bytes: 0,
                order: BTreeMap::new(),
                next_tick: 0,
                map: HashMap::new(),
                slides: HashMap::new(),
                evictions: 0,
                hits: 0,
                misses: 0,
            }),
            flights: Mutex::new(HashMap::new()),
        }
    }

    /// This cache, its shared tables asked of and given to `shared`.
    #[must_use]
    pub fn with_shared(mut self, shared: Option<Arc<dyn SharedTables>>) -> MetaCache {
        self.shared = shared;
        self
    }

    /// The claim on building the table `key`, or a waiter on the read that holds it, or the
    /// table when it was kept between the caller's look and this one.
    fn claim_table(&self, key: MetaKey) -> Claimed<'_> {
        let mut air = lock(&self.flights);
        if let Some(slot) = air.get(&key) {
            lock(&slot.state).interest += 1;
            return Claimed::Theirs(TableWaiter {
                slot: slot.clone(),
                at: None,
            });
        }
        // kept between the look and the lock: a claim leaves the table after its table is kept
        if let Some(v) = self.get_any(key) {
            return Claimed::Kept(v);
        }
        let slot = Arc::new(TableSlot::default());
        air.insert(key, slot.clone());
        Claimed::Mine(TableClaim {
            cache: self,
            key,
            slot,
            open: true,
        })
    }

    /// Tables being built now.
    #[cfg(test)]
    pub(crate) fn building(&self) -> usize {
        lock(&self.flights).len()
    }

    fn get_any(&self, key: MetaKey) -> Option<Arc<dyn Any + Send + Sync>> {
        let mut inner = lock(&self.inner);
        let value = match inner.map.get(&key) {
            Some(MetaEntry {
                value: MetaVal::Parsed(v),
                ..
            }) => v.clone(),
            _ => {
                inner.misses = inner.misses.saturating_add(1);
                return None;
            }
        };
        touch(&mut inner, key);
        inner.hits = inner.hits.saturating_add(1);
        Some(value)
    }

    /// Drops every entry.
    pub(crate) fn clear(&self) {
        let mut inner = lock(&self.inner);
        inner.bytes = 0;
        inner.order.clear();
        inner.map.clear();
        inner.slides.clear();
        inner.evictions = inner.evictions.wrapping_add(1);
    }

    /// Bytes held, and the budget.
    #[must_use]
    pub fn usage(&self) -> (u64, u64) {
        (lock(&self.inner).bytes, self.budget)
    }

    /// What the cache holds and has served. `uncached_regions` stays 0: a table is not a region.
    #[must_use]
    pub fn stats(&self) -> super::cache::CacheStats {
        let inner = lock(&self.inner);
        super::cache::CacheStats {
            bytes: inner.bytes,
            budget: self.budget,
            entries: u64::try_from(inner.map.len()).unwrap_or(u64::MAX),
            hits: inner.hits,
            misses: inner.misses,
            uncached_regions: 0,
        }
    }

    /// Parsed and cached table bytes attributed to `slide`.
    #[must_use]
    pub fn slide_bytes(&self, slide: SlideId) -> u64 {
        lock(&self.inner).slides.get(&slide).copied().unwrap_or(0)
    }

    /// The parsed table bytes of `slide` in this cache, after counting in `kept.absent` the
    /// tables of `kept` this cache no longer holds (it evicted them, or holds another copy).
    fn slide_bytes_and(&self, slide: SlideId, kept: &mut Kept) -> u64 {
        let inner = lock(&self.inner);
        if kept.seen != Some(inner.evictions) {
            for k in kept.tables.iter_mut().filter(|k| k.cached) {
                if !holds(&inner, k.key, &k.value) {
                    k.cached = false;
                    kept.absent = kept.absent.saturating_add(k.weight);
                }
            }
            kept.seen = Some(inner.evictions);
        }
        inner.slides.get(&slide).copied().unwrap_or(0)
    }

    /// Whether this cache holds `value` itself under `key`.
    fn holds_now(&self, key: MetaKey, value: &Arc<dyn Any + Send + Sync>) -> bool {
        holds(&lock(&self.inner), key, value)
    }

    fn get_bytes(&self, slide: SlideId, blob: BlobId, range: &Range<u64>) -> Option<Bytes> {
        let key = MetaKey::Bytes {
            slide,
            blob: blob.0,
            start: range.start,
            end: range.end,
        };
        let mut inner = lock(&self.inner);
        let value = match inner.map.get(&key) {
            Some(MetaEntry {
                value: MetaVal::Bytes(b),
                ..
            }) => b.clone(),
            _ => {
                inner.misses = inner.misses.saturating_add(1);
                return None;
            }
        };
        touch(&mut inner, key);
        inner.hits = inner.hits.saturating_add(1);
        Some(value)
    }

    fn get_parsed<T: Send + Sync + 'static>(&self, slide: SlideId, id: TableId) -> Option<Arc<T>> {
        self.get_any(parsed_key::<T>(slide, id))?
            .downcast::<T>()
            .ok()
    }

    /// Keeps `value`; whether it is kept (an entry larger than the whole budget is not).
    fn insert(&self, key: MetaKey, slide: SlideId, weight: u64, value: MetaVal) -> bool {
        // an entry larger than the whole budget (every entry, for a budget of 0) is not kept:
        // it would evict everything and still pass the budget
        if weight > self.budget {
            return false;
        }
        let mut inner = lock(&self.inner);
        if inner.map.contains_key(&key) {
            touch(&mut inner, key);
            return true;
        }
        while inner.bytes.saturating_add(weight) > self.budget && !inner.order.is_empty() {
            let Some((_, old)) = inner.order.pop_first() else {
                break;
            };
            if let Some(entry) = inner.map.remove(&old) {
                inner.bytes = inner.bytes.saturating_sub(entry.weight);
                if matches!(entry.value, MetaVal::Parsed(_)) {
                    inner.evictions = inner.evictions.wrapping_add(1);
                    if let Some(n) = inner.slides.get_mut(&entry.slide) {
                        *n = n.saturating_sub(entry.weight);
                        if *n == 0 {
                            inner.slides.remove(&entry.slide);
                        }
                    }
                }
            }
        }
        inner.bytes = inner.bytes.saturating_add(weight);
        if matches!(value, MetaVal::Parsed(_)) {
            *inner.slides.entry(slide).or_insert(0) += weight;
        }
        let tick = inner.next_tick;
        inner.next_tick += 1;
        inner.order.insert(tick, key);
        inner.map.insert(
            key,
            MetaEntry {
                weight,
                slide,
                tick,
                value,
            },
        );
        true
    }
}

/// Whether `inner` holds `value` itself (not another copy) under `key`.
fn holds(inner: &MetaInner, key: MetaKey, value: &Arc<dyn Any + Send + Sync>) -> bool {
    matches!(
        inner.map.get(&key),
        Some(MetaEntry { value: MetaVal::Parsed(v), .. }) if Arc::ptr_eq(v, value)
    )
}

/// Moves `key` to the most recently used end. `key` is in the map.
fn touch(inner: &mut MetaInner, key: MetaKey) {
    let tick = inner.next_tick;
    let Some(entry) = inner.map.get_mut(&key) else {
        return;
    };
    let old = std::mem::replace(&mut entry.tick, tick);
    inner.next_tick += 1;
    inner.order.remove(&old);
    inner.order.insert(tick, key);
}

/// The key of parsed table `id` of type `T` of `slide`.
fn parsed_key<T: 'static>(slide: SlideId, id: TableId) -> MetaKey {
    MetaKey::Parsed {
        slide,
        image: id.image,
        level: id.level,
        tag: id.tag,
        ty: TypeId::of::<T>(),
    }
}

/// What a claim on a parsed table gives.
enum Claimed<'a> {
    /// Nobody builds the table: the caller does, and publishes it.
    Mine(TableClaim<'a>),
    /// Another read builds it.
    Theirs(TableWaiter),
    /// It was kept meanwhile.
    Kept(Arc<dyn Any + Send + Sync>),
}

impl TableClaim<'_> {
    /// Ends the claim with the table built: its waiters get it.
    fn publish(mut self, value: Arc<dyn Any + Send + Sync>, weight: u64) {
        self.resolve(|_| TableOutcome::Ready(value, weight));
    }

    /// Ends the claim unbuilt because its read waits for another table: its waiters call again
    /// and one of them claims it, in a round not charged.
    fn give_way(mut self) {
        self.resolve(|_| TableOutcome::Yielded);
    }

    /// Ends the claim with the build's error `e`: the waiters get it shared, and so does the
    /// caller then ([`Error::Shared`], same kind and message); with no waiter the caller gets
    /// `e` as it is.
    fn fail(mut self, e: Error) -> Error {
        let mut own = Some(e);
        let mut shared = None;
        self.resolve(|waited| {
            if !waited {
                return TableOutcome::Abandoned;
            }
            let arc = Arc::new(own.take().unwrap_or(Error::Cancelled));
            shared = Some(arc.clone());
            TableOutcome::Failed(arc)
        });
        match (own, shared) {
            (Some(e), _) => e,
            (None, Some(arc)) => Error::Shared(arc),
            (None, None) => Error::Cancelled,
        }
    }

    /// Takes the claim out of the flights, then tells its waiters. In that order a read that
    /// looks meanwhile finds the table kept, or claims it anew, and no waiter joins once the
    /// outcome is chosen. `outcome` is told whether anybody waits.
    fn resolve(&mut self, outcome: impl FnOnce(bool) -> TableOutcome) {
        self.open = false;
        {
            let mut air = lock(&self.cache.flights);
            if air
                .get(&self.key)
                .is_some_and(|s| Arc::ptr_eq(s, &self.slot))
            {
                air.remove(&self.key);
            }
        }
        let wakers = {
            let mut s = lock(&self.slot.state);
            let done = outcome(s.interest > 0);
            s.done = Some(done);
            std::mem::take(&mut s.wakers)
        };
        for w in wakers {
            w.wake();
        }
    }
}

impl Drop for TableClaim<'_> {
    fn drop(&mut self) {
        if self.open {
            self.resolve(|_| TableOutcome::Abandoned);
        }
    }
}

impl Drop for TableWaiter {
    fn drop(&mut self) {
        let mut state = lock(&self.slot.state);
        state.interest = state.interest.saturating_sub(1);
    }
}

impl Future for TableWaiter {
    type Output = TableOutcome;

    fn poll(mut self: Pinned<&mut Self>, cx: &mut Context<'_>) -> Poll<TableOutcome> {
        let slot = self.slot.clone();
        let mut s = lock(&slot.state);
        if let Some(done) = &s.done {
            return Poll::Ready(done.clone());
        }
        match self.at {
            Some(i) => {
                if let Some(w) = s.wakers.get_mut(i)
                    && !w.will_wake(cx.waker())
                {
                    w.clone_from(cx.waker());
                }
            }
            None => {
                self.at = Some(s.wakers.len());
                s.wakers.push(cx.waker().clone());
            }
        }
        Poll::Pending
    }
}

/// A read's view of lazily loaded tables.
pub struct Tables<'a> {
    blobs: &'a [Arc<dyn Blob>],
    cache: &'a MetaCache,
    slide: SlideId,
    limits: &'a Limits,
    /// A mutex, not a `RefCell`: a producer is moved to another thread while it still holds
    /// this read's tables, and a shared reference has to be `Send`.
    pins: Mutex<Vec<Pin>>,
    pinned: AtomicU64,
    rounds: AtomicU64,
    /// The times this read was told to call again, not charged, because the read building the
    /// table it waited for gave its claim up or was dropped ([`Tables::wait`]).
    yields: AtomicU64,
    /// The pieces of scans ([`Tables::scan_bytes`]).
    scan: Mutex<ScanPieces>,
    /// The claims of the tables this read builds: kept from one need round to the next, given
    /// up before the read waits ([`Tables::wait`]) and when its need loop ends.
    claims: Mutex<Vec<TableClaim<'a>>>,
    /// The tables this read built, those other reads built while it waited, whether or not
    /// the metadata cache kept them, and its own ([`Tables::keep_own`]): this read does not
    /// build them again, and a table built in steps resumes from them ([`Tables::peek`]).
    /// Those the cache does not hold count against the read's table bytes, as its pins do.
    kept: Mutex<Kept>,
}

/// The tables a read holds, and the bytes of those the metadata cache does not hold.
#[derive(Default)]
struct Kept {
    tables: Vec<KeptTable>,
    /// The weight of the tables of `tables` the metadata cache did not hold when last looked
    /// at: never kept, its own, or evicted since.
    absent: u64,
    /// The cache's evictions when `absent` was last made right: it is looked at again when
    /// they moved.
    seen: Option<u64>,
}

struct KeptTable {
    key: MetaKey,
    value: Arc<dyn Any + Send + Sync>,
    weight: u64,
    /// In the metadata cache when last looked at.
    cached: bool,
}

impl Kept {
    fn push(&mut self, key: MetaKey, value: Arc<dyn Any + Send + Sync>, weight: u64, cached: bool) {
        if !cached {
            self.absent = self.absent.saturating_add(weight);
        }
        self.tables.push(KeptTable {
            key,
            value,
            weight,
            cached,
        });
    }
}

/// See [`Tables::need_loop`].
pub(crate) struct NeedLoop<'t, 'a>(&'t Tables<'a>);

impl Drop for NeedLoop<'_, '_> {
    fn drop(&mut self) {
        self.0.give_up_claims();
    }
}

struct Pin {
    blob: BlobId,
    range: Range<u64>,
    bytes: Bytes,
}

/// Whether a round of scan pieces, as fetched, only moves their blobs' scans forward: each
/// piece, taken in the order of the starts of its blob's pieces, starts past the last start of
/// its blob and moves the furthest fetched end of the blob forward by at least the bytes it
/// fetches again (judged against the pieces before it, of this round too). A
/// free round so fetches at most twice the bytes it moves, and the free rounds of a scan at
/// most twice its blob (the bound in bytes). A piece may start before the furthest end:
/// a walk whose last piece ended inside an item header asks again from that header, a VMS scan
/// from the last row it kept. `scans` are the wants' missed ranges, `None` for a range that is
/// not a scan piece (such a round is charged), and `reach` how far the read's scans went.
fn moves_forward(
    wants: &[(BlobId, Range<u64>)],
    scans: &[Option<Range<u64>>],
    mut reach: Vec<(BlobId, Reach)>,
) -> bool {
    if wants.is_empty() || scans.iter().any(Option::is_none) {
        return false;
    }
    let mut order: Vec<&(BlobId, Range<u64>)> = wants.iter().collect();
    order.sort_by_key(|(b, r)| (b.0, r.start, r.end));
    for (b, r) in order {
        let at = match reach.iter().position(|(rb, _)| rb == b) {
            Some(at) => at,
            None => {
                reach.push((*b, Reach::default()));
                reach.len() - 1
            }
        };
        let Some((_, e)) = reach.get_mut(at) else {
            return false;
        };
        let moved = r.end.saturating_sub(e.end);
        let again = e.end.min(r.end).saturating_sub(r.start);
        if !(r.end > r.start
            && moved > 0
            && moved >= again
            && e.start.is_none_or(|last| r.start > last))
        {
            return false;
        }
        e.end = r.end;
        e.start = Some(r.start);
    }
    true
}

/// How far one blob's scan pieces went: the furthest end and the furthest start of a piece.
#[derive(Clone, Copy, Default)]
struct Reach {
    end: u64,
    start: Option<u64>,
}

/// The scan pieces of one read: asked since the last round, held from the last round, and how
/// far each blob's scan has been fetched.
#[derive(Default)]
struct ScanPieces {
    /// Each piece asked: its blob, its range, and the range missed in it.
    asked: Vec<(BlobId, Range<u64>, Range<u64>)>,
    held: Vec<Pin>,
    held_bytes: u64,
    /// Per blob, the end of the furthest scan piece fetched by this read, and the furthest
    /// start of one.
    reach: Vec<(BlobId, Reach)>,
}

impl<'a> Tables<'a> {
    /// Tables for one read of `slide`.
    #[must_use]
    pub fn new(
        blobs: &'a [Arc<dyn Blob>],
        cache: &'a MetaCache,
        slide: SlideId,
        limits: &'a Limits,
    ) -> Tables<'a> {
        Tables {
            blobs,
            cache,
            slide,
            limits,
            pins: Mutex::new(Vec::new()),
            pinned: AtomicU64::new(0),
            rounds: AtomicU64::new(0),
            yields: AtomicU64::new(0),
            scan: Mutex::new(ScanPieces::default()),
            claims: Mutex::new(Vec::new()),
            kept: Mutex::new(Kept::default()),
        }
    }

    /// Rounds charged so far: every `Need` this read has fetched.
    #[must_use]
    pub fn rounds(&self) -> u64 {
        self.rounds.load(Ordering::Relaxed)
    }

    /// Charges one need round. Past [`Limits::plan_rounds`], the read is corrupt.
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] of kind [`CorruptKind::PlanLoop`].
    pub fn charge_round(&self) -> std::result::Result<(), PlanError> {
        let n = self
            .rounds
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        if n > self.limits.plan_rounds {
            return Err(PlanError::Fail(corrupt(
                CorruptKind::PlanLoop,
                "a read asked for another round of tables",
            )));
        }
        Ok(())
    }

    /// Keeps `bytes` for the life of this read, so eviction cannot make the read ask again.
    ///
    /// # Errors
    ///
    /// The slide's pinned and parsed tables would pass [`Limits::tile_table_bytes`].
    pub fn pin(
        &self,
        blob: BlobId,
        range: Range<u64>,
        bytes: Bytes,
    ) -> std::result::Result<(), PlanError> {
        let add = wide(bytes.len());
        self.within(add)?;
        self.pinned.fetch_add(add, Ordering::Relaxed);
        lock(&self.pins).push(Pin { blob, range, bytes });
        Ok(())
    }

    /// Remembers `bytes` in the metadata cache as well as the read.
    pub fn remember(&self, blob: BlobId, range: Range<u64>, bytes: Bytes) {
        let weight = wide(bytes.len());
        self.cache.insert(
            MetaKey::Bytes {
                slide: self.slide,
                blob: blob.0,
                start: range.start,
                end: range.end,
            },
            self.slide,
            weight,
            MetaVal::Bytes(bytes),
        );
    }

    /// Table bytes. Tries the bytes pinned by this read,
    /// [`Blob::try_get`](super::io::Blob::try_get), then the metadata cache.
    ///
    /// # Errors
    ///
    /// [`PlanError::Need`] when none of those has the range. [`PlanError::Fail`] when `blob`
    /// is not one of the slide's blobs.
    pub fn bytes(&self, blob: BlobId, range: Range<u64>) -> std::result::Result<Bytes, PlanError> {
        if let Some(got) = find(&lock(&self.pins), blob, &range) {
            return Ok(got);
        }
        let b = self.blob(blob)?;
        if let Some(got) = b.try_get(range.clone()) {
            return Ok(got);
        }
        // bytes no fetch can give: an error now, not a need that fails when it is fetched
        within(b.as_ref(), &range).map_err(PlanError::Fail)?;
        if let Some(got) = self.cache.get_bytes(self.slide, blob, &range) {
            return Ok(got);
        }
        let mut wants = SmallVec::new();
        wants.push((blob, range));
        Err(PlanError::Need(Need { wants }))
    }

    /// [`Tables::parsed`], the table also shared with other engines (a browser page's
    /// workers, [`SharedTables`]) when the engine has a connection and `blob` has a place and a
    /// version (its URL and its entity tag): asked for before `build` runs, given once it built.
    /// The key names the table and its encoding (`name`), the place, the entity tag, the length
    /// and the table id. `decode` reads another engine's bytes, untrusted: it checks the table
    /// limits before it allocates, and gives `None` when the bytes do not fit this file; the
    /// table is then built here.
    ///
    /// # Errors
    ///
    /// As [`Tables::parsed`].
    #[allow(clippy::too_many_arguments, reason = "the parts of one shared table")]
    pub fn parsed_shared<T: Send + Sync + 'static>(
        &self,
        id: TableId,
        blob: BlobId,
        name: &str,
        decode: impl FnOnce(&Tables<'_>, &[u8]) -> Option<(T, usize)>,
        encode: impl FnOnce(&T) -> Vec<u8>,
        build: impl FnOnce(&Tables<'_>) -> std::result::Result<(T, usize), PlanError>,
    ) -> std::result::Result<Arc<T>, PlanError> {
        let shared = self.cache.shared.as_ref().and_then(|s| {
            let b = self.blob(blob).ok()?;
            let place = b.place()?;
            let Version::Object { etag, len } = b.version()? else {
                return None;
            };
            let key = format!(
                "{name}\n{place}\n{etag}\n{len}\n{}/{}/{}",
                id.image, id.level, id.tag
            );
            Some((s, key))
        });
        self.parsed(id, |t| {
            if let Some((s, key)) = &shared
                && let Some(bytes) = s.get(key)
                && let Some(v) = decode(t, &bytes)
            {
                return Ok(v);
            }
            let (value, weight) = build(t)?;
            if let Some((s, key)) = &shared {
                s.give(key, Bytes::from(encode(&value)));
            }
            Ok((value, weight))
        })
    }

    /// A table parsed once per slide and kept in the metadata cache with `weight` bytes.
    ///
    /// One read builds it: a read that needs a table another read is building gets
    /// [`PlanError::Wait`] and, once the executor waited ([`Tables::wait`]), the table that
    /// read built. A build that needs table bytes ([`PlanError::Need`]) keeps its claim for
    /// the next round of this read.
    ///
    /// # Errors
    ///
    /// `build` failed, or keeping the table would pass [`Limits::tile_table_bytes`].
    pub fn parsed<T: Send + Sync + 'static>(
        &self,
        id: TableId,
        build: impl FnOnce(&Tables<'_>) -> std::result::Result<(T, usize), PlanError>,
    ) -> std::result::Result<Arc<T>, PlanError> {
        if let Some(got) = self.cache.get_parsed::<T>(self.slide, id) {
            return Ok(got);
        }
        let key = parsed_key::<T>(self.slide, id);
        if let Some(got) = self.kept::<T>(key) {
            return Ok(got);
        }
        let own = {
            let mut claims = lock(&self.claims);
            claims
                .iter()
                .position(|c| c.key == key)
                .map(|i| claims.swap_remove(i))
        };
        let claim = match own {
            Some(c) => c,
            None => match self.cache.claim_table(key) {
                Claimed::Mine(c) => c,
                Claimed::Theirs(waiter) => return Err(PlanError::Wait(TableWait { key, waiter })),
                Claimed::Kept(v) => {
                    return v.downcast::<T>().map_err(|_| {
                        PlanError::Fail(corrupt(
                            CorruptKind::Inconsistent,
                            "a parsed table of another type",
                        ))
                    });
                }
            },
        };
        let built = build(self).and_then(|(value, weight)| {
            let weight = wide(weight);
            self.within(weight)?;
            Ok((value, weight))
        });
        match built {
            Ok((value, weight)) => {
                let arc = Arc::new(value);
                // kept by the read too: a cache too small for it (or that evicts it before the
                // next round) must not make the read build it again. While the cache does not
                // hold it (never kept, or evicted since), it counts against the read's tables,
                // as its pins do.
                let cached =
                    self.cache
                        .insert(key, self.slide, weight, MetaVal::Parsed(arc.clone()));
                lock(&self.kept).push(key, arc.clone(), weight, cached);
                claim.publish(arc.clone(), weight);
                Ok(arc)
            }
            Err(PlanError::Fail(e)) => Err(PlanError::Fail(claim.fail(e))),
            // the next round of this read goes on with the build
            Err(other) => {
                lock(&self.claims).push(claim);
                Err(other)
            }
        }
    }

    /// Waits for the table another read builds (`w`, from [`Tables::parsed`]), after giving up
    /// every table claim this read holds: a read never waits while it holds one, so two reads
    /// cannot wait for each other. The table is then this read's, whether or not the metadata
    /// cache kept it. A build abandoned (its read was dropped, or failed for a reason of its
    /// own), or given up because its read waits in turn (this call, in another read), is
    /// claimed again by the next call, not charged: how the other read ended says nothing of
    /// this one's tables. A read that
    /// waits for a claim it gives up itself (a table whose build needs itself) is charged, so
    /// it ends at [`Limits::plan_rounds`].
    ///
    /// Parsed tables depend on each other in one fixed order: a table's build asks
    /// only for tables after it in that order, never for itself through another one, and the
    /// keys come from the format's code, not from the file. So two reads cannot each build a
    /// table the other's build needs, and the yields between reads end: one read gets ahead,
    /// builds, and the others get its table. A cycle across reads would break that: under
    /// symmetric timing each read would give way to the other forever. As a backstop, past
    /// `16 × plan_rounds` uncharged calls of one read, each one more is charged, so even such
    /// a cycle ends as [`CorruptKind::PlanLoop`]. Real reads stay far below that.
    ///
    /// # Errors
    ///
    /// The build failed ([`Error::Shared`]), or a wait for a claim of its own, or the uncharged
    /// calls past their backstop, passed [`Limits::plan_rounds`].
    pub(crate) async fn wait(&self, w: TableWait) -> Result<()> {
        let TableWait { key, waiter } = w;
        let claims = std::mem::take(&mut *lock(&self.claims));
        let own = claims.iter().any(|c| c.key == key);
        for claim in claims {
            claim.give_way();
        }
        let charged = match waiter.await {
            TableOutcome::Ready(v, weight) => {
                let cached = self.cache.holds_now(key, &v);
                lock(&self.kept).push(key, v, weight, cached);
                return Ok(());
            }
            TableOutcome::Failed(e) => return Err(Error::Shared(e)),
            TableOutcome::Yielded | TableOutcome::Abandoned if !own => {
                let yields = self
                    .yields
                    .fetch_add(1, Ordering::Relaxed)
                    .saturating_add(1);
                yields > self.limits.plan_rounds.saturating_mul(16)
            }
            TableOutcome::Yielded | TableOutcome::Abandoned => true,
        };
        if !charged {
            return Ok(());
        }
        self.charge_round().map_err(|e| match e {
            PlanError::Fail(e) => e,
            PlanError::Need(_) | PlanError::Wait(_) => {
                corrupt(CorruptKind::PlanLoop, "a charged round asked for tables")
            }
        })
    }

    /// Ends the claims of the tables this read was building with `e`, the storage's failure to
    /// read their bytes (an outage, or a file replaced since the open), and gives back the error
    /// of this read (`e`, shared when another read got it too). The reads waiting for those
    /// tables fail with it at once: claiming the build again in turn, each would ask the failing
    /// storage, with all its retries, one read after the other. An error of the file (a range
    /// past its end) is not shared here: the claims stay for their need loop to give up, and each
    /// read finds what its own tables ask.
    pub(crate) fn fail_claims(&self, e: Error) -> Error {
        if !e.storage_failed() {
            return e;
        }
        let claims = std::mem::take(&mut *lock(&self.claims));
        let e = Arc::new(e);
        for mut claim in claims {
            claim.resolve(|_| TableOutcome::Failed(Arc::clone(&e)));
        }
        Arc::try_unwrap(e).unwrap_or_else(Error::Shared)
    }

    /// A guard for one need loop: when it drops, on every way out of the loop (a result, an
    /// error, a panic, the read's future dropped), the claims still held are given up
    /// ([`Tables::give_up_claims`]).
    pub(crate) fn need_loop(&self) -> NeedLoop<'_, 'a> {
        NeedLoop(self)
    }

    /// Abandons the claims of the tables this read was building: their waiters claim them
    /// again. A need loop does so when it ends, whatever the outcome, so that no claim is held
    /// while the read goes on to decode or to wait for chunks.
    pub(crate) fn give_up_claims(&self) {
        let claims = std::mem::take(&mut *lock(&self.claims));
        drop(claims);
    }

    /// A table [`Tables::parsed`] built before, when the metadata cache still holds it or this
    /// read built it or waited for it; nothing is built. A table built in steps (VMS rows, each
    /// found from the one before; the DICOM walk over the fragments) resumes from what is kept,
    /// however small the metadata cache.
    pub fn peek<T: Send + Sync + 'static>(&self, id: TableId) -> Option<Arc<T>> {
        self.cache
            .get_parsed::<T>(self.slide, id)
            .or_else(|| self.kept::<T>(parsed_key::<T>(self.slide, id)))
    }

    /// Table `key` when this read built it, waited for it or keeps it as its own.
    fn kept<T: Send + Sync + 'static>(&self, key: MetaKey) -> Option<Arc<T>> {
        lock(&self.kept)
            .tables
            .iter()
            .find(|k| k.key == key)
            .and_then(|k| k.value.clone().downcast::<T>().ok())
    }

    /// Keeps `value` as table `id` of this read only, with `weight` bytes counted against its
    /// table bytes until the read ends: never in the metadata cache, so no other read finds it
    /// ([`Tables::peek`] does). For what one read finds on its way and another read may find
    /// otherwise (the stretches of a walk, cut where each read's scan pieces ended). A table of
    /// this read under `id` before is replaced.
    ///
    /// # Errors
    ///
    /// Keeping it would pass [`Limits::tile_table_bytes`].
    pub(crate) fn keep_own<T: Send + Sync + 'static>(
        &self,
        id: TableId,
        value: T,
        weight: usize,
    ) -> std::result::Result<Arc<T>, PlanError> {
        let key = parsed_key::<T>(self.slide, id);
        let weight = wide(weight);
        {
            let mut kept = lock(&self.kept);
            if let Some(i) = kept.tables.iter().position(|k| k.key == key) {
                let old = kept.tables.swap_remove(i);
                if !old.cached {
                    kept.absent = kept.absent.saturating_sub(old.weight);
                }
            }
        }
        self.within(weight)?;
        let arc = Arc::new(value);
        lock(&self.kept).push(key, arc.clone(), weight, false);
        Ok(arc)
    }

    /// Bytes of a scan: read once, in order, and not needed again once scanned (an image's
    /// entropy-coded data searched for restart markers). As [`Tables::bytes`], but a range that
    /// is not at hand is asked for as a scan piece: the executor holds its bytes until the next
    /// round only, not for the whole read, and does not keep them in the metadata cache. The
    /// scan keeps what it found ([`Tables::parsed`]) before it asks for its next piece.
    ///
    /// A round is judged on its pieces as fetched: after the executor has shortened or dropped
    /// them to the room left, and taken in start order per blob. It is not charged against
    /// [`Limits::plan_rounds`] when every range is a scan piece that starts past the last start
    /// of its blob's pieces fetched so far (by this read, and earlier in the round), and ends
    /// past the furthest of their ends by at least the bytes it fetches again (those before
    /// that end): such a scan only moves forward, and its free rounds fetch at most twice its
    /// blob's bytes. Any other round, and an empty one, is charged.
    ///
    /// Held bytes count against [`Limits::tile_table_bytes`] until the next round or the end
    /// of the read. [`Tables::bytes`] does not see them: a range wanted through both is asked
    /// again by `bytes`, in a charged round.
    ///
    /// # Errors
    ///
    /// As [`Tables::bytes`].
    pub fn scan_bytes(
        &self,
        blob: BlobId,
        range: Range<u64>,
    ) -> std::result::Result<Bytes, PlanError> {
        match self.scan_at_hand(blob, range.clone())? {
            Some(got) => Ok(got),
            None => Err(self.scan_need(blob, range.clone(), range)),
        }
    }

    /// The bytes [`Tables::scan_bytes`] finds without asking: `None` when they are not at
    /// hand, and nothing is asked for. A scan that reads ahead in windows takes them when they
    /// are there and asks only for what it needs.
    ///
    /// # Errors
    ///
    /// [`PlanError::Fail`] when `blob` is not one of the slide's blobs or `range` is outside
    /// it.
    pub(crate) fn scan_at_hand(
        &self,
        blob: BlobId,
        range: Range<u64>,
    ) -> std::result::Result<Option<Bytes>, PlanError> {
        if let Some(got) = find(&lock(&self.pins), blob, &range) {
            return Ok(Some(got));
        }
        if let Some(got) = find(&lock(&self.scan).held, blob, &range) {
            return Ok(Some(got));
        }
        let b = self.blob(blob)?;
        if let Some(got) = b.try_get(range.clone()) {
            return Ok(Some(got));
        }
        within(b.as_ref(), &range).map_err(PlanError::Fail)?;
        Ok(self.cache.get_bytes(self.slide, blob, &range))
    }

    /// The need of scan piece `piece` of `blob` after a scan missed `missed` in
    /// [`Tables::scan_bytes`]: the piece may be longer than the range missed and start before
    /// it, where the scan has to resume (a piece that does not cover `missed` is widened to).
    /// The executor may shorten the piece to fit the round's scan pieces into
    /// [`Limits::tile_table_bytes`], never to end before `missed` does. A range outside the
    /// blob fails.
    #[must_use]
    pub fn scan_need(&self, blob: BlobId, missed: Range<u64>, piece: Range<u64>) -> PlanError {
        let piece = piece.start.min(missed.start)..piece.end.max(missed.end);
        if let Err(e) = self.blob(blob).and_then(|b| {
            within(b.as_ref(), &missed)
                .and_then(|()| within(b.as_ref(), &piece))
                .map_err(PlanError::Fail)
        }) {
            return e;
        }
        lock(&self.scan).asked.push((blob, piece.clone(), missed));
        let mut wants = SmallVec::new();
        wants.push((blob, piece));
        PlanError::Need(Need { wants })
    }

    /// Need rounds this read may still be charged before [`Limits::plan_rounds`] fails it.
    #[must_use]
    pub(crate) fn rounds_left(&self) -> u64 {
        self.limits.plan_rounds.saturating_sub(self.rounds())
    }

    /// The read's [`Limits::tile_table_bytes`].
    #[must_use]
    pub(crate) fn table_bytes_limit(&self) -> u64 {
        self.limits.tile_table_bytes.as_bytes()
    }

    /// Bytes this read may still add to the slide's tables before [`Limits::tile_table_bytes`].
    #[must_use]
    pub(crate) fn room(&self) -> u64 {
        self.limits
            .tile_table_bytes
            .as_bytes()
            .saturating_sub(self.used())
    }

    /// The slide's table bytes as this read counts them: the parsed tables in the metadata
    /// cache, the tables this read holds that the cache does not (never kept, its own, or
    /// evicted since: they stay in memory while the read holds them), and its pinned and held
    /// bytes. A table both in the cache and held by the read counts once.
    fn used(&self) -> u64 {
        let mut kept = lock(&self.kept);
        let cached = self.cache.slide_bytes_and(self.slide, &mut kept);
        cached
            .saturating_add(kept.absent)
            .saturating_add(self.pinned.load(Ordering::Relaxed))
    }

    /// Starts a need round over `wants`, each named once: drops the scan pieces held from the
    /// last round, lets `fit` shorten or drop the scan pieces to the room left under
    /// [`Limits::tile_table_bytes`] (it gets the wants, their missed ranges and the room), and
    /// charges the round ([`Tables::charge_round`]) unless every want left is a scan piece that
    /// moves its blob's scan forward as it will be fetched ([`moves_forward`]). Per want left,
    /// the range missed in it when it is a scan piece (to be [`Tables::hold`]ed rather than
    /// pinned), else `None`.
    ///
    /// # Errors
    ///
    /// As [`Tables::charge_round`].
    pub(crate) fn begin_round(
        &self,
        wants: &mut Vec<(BlobId, Range<u64>)>,
        fit: impl FnOnce(&mut Vec<(BlobId, Range<u64>)>, &mut Vec<Option<Range<u64>>>, u64),
    ) -> std::result::Result<Vec<Option<Range<u64>>>, PlanError> {
        let mut s = lock(&self.scan);
        let held = std::mem::take(&mut s.held);
        let held_bytes = std::mem::take(&mut s.held_bytes);
        self.pinned.fetch_sub(held_bytes, Ordering::Relaxed);
        let asked = std::mem::take(&mut s.asked);
        // a piece asked twice keeps the span of what both missed
        let mut scans: Vec<Option<Range<u64>>> = wants
            .iter()
            .map(|(b, r)| {
                asked
                    .iter()
                    .filter(|(ab, ar, _)| ab == b && ar == r)
                    .map(|(_, _, m)| m.clone())
                    .reduce(|a, m| a.start.min(m.start)..a.end.max(m.end))
            })
            .collect();
        let reach = s.reach.clone();
        drop(s);
        drop(held);
        // the round is judged on the pieces as they are fetched, not as they were asked
        fit(wants, &mut scans, self.room());
        if !moves_forward(wants, &scans, reach) {
            self.charge_round()?;
        }
        Ok(scans)
    }

    /// Holds the bytes of a scan piece until the next round ([`Tables::scan_bytes`]).
    ///
    /// # Errors
    ///
    /// The slide's pinned, held and parsed tables would pass [`Limits::tile_table_bytes`].
    pub(crate) fn hold(
        &self,
        blob: BlobId,
        range: Range<u64>,
        bytes: Bytes,
    ) -> std::result::Result<(), PlanError> {
        let add = wide(bytes.len());
        self.within(add)?;
        self.pinned.fetch_add(add, Ordering::Relaxed);
        let mut s = lock(&self.scan);
        s.held_bytes = s.held_bytes.saturating_add(add);
        match s.reach.iter_mut().find(|(b, _)| *b == blob) {
            Some((_, e)) => {
                e.end = e.end.max(range.end);
                e.start = Some(e.start.map_or(range.start, |at| at.max(range.start)));
            }
            None => s.reach.push((
                blob,
                Reach {
                    end: range.end,
                    start: Some(range.start),
                },
            )),
        }
        s.held.push(Pin { blob, range, bytes });
        Ok(())
    }

    fn blob(&self, id: BlobId) -> std::result::Result<&Arc<dyn Blob>, PlanError> {
        self.blobs
            .get(saturating_usize(u64::from(id.0)))
            .ok_or_else(|| {
                PlanError::Fail(corrupt(
                    CorruptKind::OutOfRange,
                    format!("blob {} is not one of this slide's blobs", id.0),
                ))
            })
    }

    /// Fails when `extra` more bytes of this slide's tables would pass
    /// [`Limits::tile_table_bytes`]. The need loop asks before it fetches.
    pub(crate) fn within(&self, extra: u64) -> std::result::Result<(), PlanError> {
        let total = self.used().saturating_add(extra);
        self.limits
            .within(Limit::TileTableBytes, total)
            .map_err(PlanError::Fail)
    }
}

/// Bytes `range` of `blob` from one of `pins`.
fn find(pins: &[Pin], blob: BlobId, range: &Range<u64>) -> Option<Bytes> {
    for pin in pins {
        if pin.blob != blob || pin.range.start > range.start || pin.range.end < range.end {
            continue;
        }
        let start = saturating_usize(range.start - pin.range.start);
        let end = saturating_usize(range.end - pin.range.start);
        if end <= pin.bytes.len() && start <= end {
            return Some(pin.bytes.slice(start..end));
        }
    }
    None
}

/// Which chunks `rect` touches and where they paint.
///
/// No table and no I/O: a blob is never asked. `rect` is in the pixels of the level divided by
/// 2^`reduce`. Fails with [`InvalidRequest`] when `reduce` is not one this level can decode.
///
/// # Errors
///
/// `image` or `level` is not on the slide, the level cannot be reduced by `reduce`, or the
/// rectangle touches more chunks than [`Limits::planned_tiles`].
pub fn plan(
    slide: &SlideDesc,
    id: SlideId,
    image: u16,
    level: u16,
    rect: Rect,
    reduce: u8,
    dec: &dyn super::source::Decoders,
    limits: &Limits,
) -> Result<Plan> {
    let (_, src) = image_level(slide, image, level)?;
    if reduce > 0 && !can_reduce(slide, image, level, reduce, dec) {
        return Err(InvalidRequest::Reduce { shift: reduce }.into());
    }
    match &src.layout {
        Layout::Grid { grid, .. } => {
            let grid = if reduce == 0 {
                *grid
            } else {
                reduced_grid(*grid, reduce).ok_or(InvalidRequest::Reduce { shift: reduce })?
            };
            plan_grid(id, image, level, rect, reduce, &grid, limits)
        }
        Layout::Placed {
            items,
            spatial,
            index,
        } => {
            if reduce == 0 {
                plan_placed(id, image, level, rect, reduce, items, spatial, limits)
            } else {
                plan_placed_reduced(
                    id,
                    image,
                    level,
                    rect,
                    reduce,
                    items,
                    spatial,
                    index.as_ref(),
                    limits,
                )
            }
        }
        Layout::Derived(synth) => plan_derived(id, image, level, rect, synth.as_ref(), limits),
    }
}

/// Where the bytes of the stored steps in `mine` are. One `locate_many` per call.
///
/// # Errors
///
/// The index needs table bytes, or a location is outside its blob or over a limit.
pub fn resolve(
    slide: &SlideDesc,
    image: u16,
    level: u16,
    plan: &Plan,
    mine: &[u32],
    t: &Tables<'_>,
    dec: &dyn super::source::Decoders,
    limits: &Limits,
) -> std::result::Result<Vec<Resolved>, PlanError> {
    let (_, src) = image_level(slide, image, level).map_err(PlanError::Fail)?;
    let index: &dyn ChunkIndex = match &src.layout {
        Layout::Grid { index, .. } | Layout::Placed { index, .. } => index.as_ref(),
        Layout::Derived(_) => {
            return Err(PlanError::Fail(corrupt(
                CorruptKind::Inconsistent,
                "a derived level has no stored chunks to locate",
            )));
        }
    };
    let mut chunks = Vec::with_capacity(mine.len());
    for &step_i in mine {
        let step = plan
            .steps
            .get(saturating_usize(u64::from(step_i)))
            .ok_or_else(|| {
                PlanError::Fail(corrupt(
                    CorruptKind::Inconsistent,
                    format!("step {step_i} is not in the plan"),
                ))
            })?;
        match step.what {
            StepKind::Stored { chunk } => chunks.push(chunk),
            StepKind::Derived { .. } => {
                return Err(PlanError::Fail(corrupt(
                    CorruptKind::Inconsistent,
                    "resolve was given a derived step",
                )));
            }
        }
    }
    let mut located = Vec::with_capacity(chunks.len());
    index.locate_many(&chunks, t, &mut located)?;
    if located.len() != chunks.len() {
        return Err(PlanError::Fail(corrupt(
            CorruptKind::Inconsistent,
            format!(
                "locate_many returned {} locations for {} chunks",
                located.len(),
                chunks.len()
            ),
        )));
    }
    let mut out = Vec::with_capacity(located.len());
    for loc in located {
        match loc {
            None => out.push(Resolved::Missing),
            Some(loc) => {
                check_loc(slide, src, &loc, limits)?;
                let pixels = u64::from(loc.size.w).saturating_mul(u64::from(loc.size.h));
                let heavy = src
                    .codecs
                    .get(usize::from(loc.codec))
                    .is_some_and(|codec| pixels >= dec.heavy_pixels(codec));
                out.push(Resolved::Stored { loc, heavy });
            }
        }
    }
    Ok(out)
}

/// True when every stored chunk of the level decodes at 1/2^`shift` and the grid divides evenly.
/// `shift` 0 is the level itself.
#[must_use]
pub fn can_reduce(
    slide: &SlideDesc,
    image: u16,
    level: u16,
    shift: u8,
    dec: &dyn super::source::Decoders,
) -> bool {
    if shift == 0 {
        return true;
    }
    let Ok((_, src)) = image_level(slide, image, level) else {
        return false;
    };
    let placed = match &src.layout {
        Layout::Grid { grid, .. } => reduced_grid(*grid, shift).is_some(),
        // a placed level reduces when its index places its items at that scale
        // (`ChunkIndex::reduced_item`; Leica's reduced plans). The hook answers
        // for the whole level, so its first item stands for all; `plan` still refuses a read
        // touching an item it does not place
        Layout::Placed { items, index, .. } => items
            .first()
            .is_none_or(|item| index.reduced_item(item, shift).is_some()),
        Layout::Derived(_) => false,
    };
    if !placed || src.codecs.is_empty() {
        return false;
    }
    src.codecs.iter().all(|codec| dec.can_reduce(codec, shift))
}

fn image_level(slide: &SlideDesc, image: u16, level: u16) -> Result<(&ImageDesc, &LevelSource)> {
    let image_i = usize::from(image);
    let Some(img) = slide.images.get(image_i) else {
        return Err(InvalidRequest::Image {
            image: image_i,
            images: slide.images.len(),
        }
        .into());
    };
    let level_i = usize::from(level);
    let Some(src) = img.levels.get(level_i) else {
        return Err(InvalidRequest::Level {
            level: level_i,
            levels: img.levels.len(),
        }
        .into());
    };
    Ok((img, src))
}

/// The grid at 1/2^`shift`, with today's rounding: the level size rounds up, the tile divides
/// exactly. `None` when `shift` is not 1, 2 or 3, or the tile does not divide evenly.
pub(crate) fn reduced_grid(grid: Grid, shift: u8) -> Option<Grid> {
    if !(1..=3).contains(&shift) {
        return None;
    }
    let d = 1u32 << shift;
    if grid.tile.w == 0
        || grid.tile.h == 0
        || !grid.tile.w.is_multiple_of(d)
        || !grid.tile.h.is_multiple_of(d)
    {
        return None;
    }
    Some(Grid {
        extent: Extent {
            w: grid.extent.w.div_ceil(u64::from(d)),
            h: grid.extent.h.div_ceil(u64::from(d)),
        },
        tile: Size {
            w: grid.tile.w / d,
            h: grid.tile.h / d,
        },
        origin: Point {
            x: grid.origin.x.div_euclid(i64::from(d)),
            y: grid.origin.y.div_euclid(i64::from(d)),
        },
        clipped_edge: grid.clipped_edge,
    })
}

fn plan_grid(
    id: SlideId,
    image: u16,
    level: u16,
    rect: Rect,
    reduce: u8,
    grid: &Grid,
    limits: &Limits,
) -> Result<Plan> {
    let n = grid.count(rect);
    limits.within(Limit::PlannedTiles, n)?;
    let mut steps = Vec::with_capacity(saturating_usize(n));
    let mut paints = Vec::with_capacity(saturating_usize(n));
    for (index, paint) in grid.cover(rect) {
        let step = u32::try_from(steps.len()).unwrap_or(u32::MAX);
        steps.push(Step {
            key: chunk_key(id, image, level, ChunkKind::Pixels { reduce }, index),
            what: StepKind::Stored { chunk: index },
        });
        paints.push(Paint { step, ..paint });
    }
    Ok(Plan {
        steps,
        paints,
        ordered: false,
    })
}

/// Index entries a read of a placed level may look at, per tile it may plan
/// ([`Limits::planned_tiles`]), and [`LOOKED_LEAST`] at least: 4 M at the default, 32 MB of indices
/// held at most. A window meets an item once in each bucket of the item it covers: a read planning
/// few tiles may meet many more entries (6 a hit for a small window of the local CZIs, 30 for a
/// whole level), so a lowered `planned_tiles` lowers the cap only down to the floor. The local
/// slides of every placed format meet 65,355 entries at most, reading a whole level (bif0 level 0);
/// a window of 1,024 pixels 6,139 (a BIF level holding every level-0 tile in one bucket). Past the
/// cap the read fails with `LimitExceeded` on `planned_tiles`, its value the entries met and its
/// maximum the cap, in entries (a small read beside 2.9 M items piled in one bucket looked at all
/// of them, 13.8 ms; under `planned_tiles` 4 the cap refused small reads that fit).
const LOOKED_PER_TILE: u64 = 4;

/// The least cap on the index entries of a read, whatever `planned_tiles`: 2^20 entries, 8 MB.
const LOOKED_LEAST: u64 = 1 << 20;

/// The items of `spatial` meeting `rect`, within what a read may look at.
fn placed_hits(
    spatial: &super::source::SpatialIndex,
    rect: Rect,
    limits: &Limits,
) -> Result<Vec<usize>> {
    let most = limits
        .planned_tiles
        .saturating_mul(LOOKED_PER_TILE)
        .max(LOOKED_LEAST);
    let hits = spatial
        .query(rect, most)
        .map_err(|met| exceeded(Limit::PlannedTiles, met, most))?;
    Ok(hits.collect())
}

fn plan_placed(
    id: SlideId,
    image: u16,
    level: u16,
    rect: Rect,
    reduce: u8,
    items: &[super::source::Placed],
    spatial: &super::source::SpatialIndex,
    limits: &Limits,
) -> Result<Plan> {
    let hits = placed_hits(spatial, rect, limits)?;
    limits.within(Limit::PlannedTiles, wide(hits.len()))?;
    let mut steps = Vec::new();
    let mut paints = Vec::with_capacity(hits.len());
    let mut step_of: HashMap<u64, u32> = HashMap::new();
    for i in hits {
        let Some(item) = items.get(i) else {
            continue;
        };
        // a read names a few chunks (MIRAX: ~5 for ~68 items): a look along them costs less
        // than hashing every item's chunk; the map takes over past `FEW_STEPS`
        let step = if steps.len() <= FEW_STEPS {
            step_among(&steps, item.chunk)
        } else {
            step_of.get(&item.chunk).copied()
        };
        let step = if let Some(step) = step {
            step
        } else {
            let step = u32::try_from(steps.len()).unwrap_or(u32::MAX);
            steps.push(Step {
                key: chunk_key(id, image, level, ChunkKind::Pixels { reduce }, item.chunk),
                what: StepKind::Stored { chunk: item.chunk },
            });
            if steps.len() == FEW_STEPS + 1 {
                // the map starts with every step so far
                for (j, s) in (0u32..).zip(&steps) {
                    if let StepKind::Stored { chunk } = s.what {
                        step_of.insert(chunk, j);
                    }
                }
            } else if steps.len() > FEW_STEPS {
                step_of.insert(item.chunk, step);
            }
            step
        };
        paints.push(Paint {
            step,
            dst: item.dst,
            src: item.src,
        });
    }
    let ordered = any_overlap(paints.iter().map(|p| p.dst));
    Ok(Plan {
        steps,
        paints,
        ordered,
    })
}

/// Steps [`plan_placed`] looks along before it hashes.
const FEW_STEPS: usize = 16;

/// The index of the step of stored chunk `chunk`, looked for along `steps`.
fn step_among(steps: &[Step], chunk: u64) -> Option<u32> {
    let i = steps
        .iter()
        .position(|s| matches!(s.what, StepKind::Stored { chunk: c } if c == chunk))?;
    u32::try_from(i).ok()
}

/// [`plan_placed`] for a read at 1/2^`reduce`: each item where its index places it at that
/// scale ([`ChunkIndex::reduced_item`]), its source offset divided as its pixels are. Items are
/// found around the window at full resolution, with a margin of one reduced pixel for the
/// index's rounding, and kept when their reduced place meets the window, in paint order.
#[allow(clippy::too_many_arguments)]
fn plan_placed_reduced(
    id: SlideId,
    image: u16,
    level: u16,
    rect: Rect,
    reduce: u8,
    items: &[super::source::Placed],
    spatial: &super::source::SpatialIndex,
    index: &dyn ChunkIndex,
    limits: &Limits,
) -> Result<Plan> {
    // `can_reduce` keeps shifts within 3; past it nothing decodes, so nothing is planned
    if reduce > 3 {
        return Err(InvalidRequest::Reduce { shift: reduce }.into());
    }
    let d = 1i64 << reduce;
    let du = 1u32 << reduce;
    let full = Rect {
        x: rect.x.saturating_mul(d).saturating_sub(d),
        y: rect.y.saturating_mul(d).saturating_sub(d),
        w: rect.w.saturating_add(2).saturating_mul(du),
        h: rect.h.saturating_add(2).saturating_mul(du),
    };
    let hits = placed_hits(spatial, full, limits)?;
    limits.within(Limit::PlannedTiles, wide(hits.len()))?;
    let mut steps = Vec::new();
    let mut paints = Vec::with_capacity(hits.len());
    let mut step_of: HashMap<u64, u32> = HashMap::new();
    for i in hits {
        let Some(item) = items.get(i) else {
            continue;
        };
        let Some(dst) = index.reduced_item(item, reduce) else {
            return Err(InvalidRequest::Reduce { shift: reduce }.into());
        };
        if dst.intersect(&rect).is_none() {
            continue;
        }
        let step = if let Some(step) = step_of.get(&item.chunk).copied() {
            step
        } else {
            let step = u32::try_from(steps.len()).unwrap_or(u32::MAX);
            steps.push(Step {
                key: chunk_key(id, image, level, ChunkKind::Pixels { reduce }, item.chunk),
                what: StepKind::Stored { chunk: item.chunk },
            });
            step_of.insert(item.chunk, step);
            step
        };
        paints.push(Paint {
            step,
            dst,
            src: Point {
                x: item.src.x.div_euclid(d),
                y: item.src.y.div_euclid(d),
            },
        });
    }
    let ordered = any_overlap(paints.iter().map(|p| p.dst));
    Ok(Plan {
        steps,
        paints,
        ordered,
    })
}

/// True when two of `rects` intersect. A sweep along x: each rectangle is compared with those
/// still open at its left edge, not with every earlier one, so 10,000 tiles side by side cost
/// about a column each instead of all pairs.
fn any_overlap(rects: impl Iterator<Item = Rect>) -> bool {
    let mut by_x: Vec<Rect> = rects.filter(|r| !r.is_empty()).collect();
    // Neighbours in the given order usually are neighbours on the level (MIRAX camera images in
    // a row overlap): checked first, most overlapping reads stop here without the sort.
    if by_x.windows(2).any(|p| p[0].intersect(&p[1]).is_some()) {
        return true;
    }
    by_x.sort_unstable_by_key(|r| r.x);
    // The rectangles still open at the left edge of the next one all cover that column. Two of
    // them whose rows met would overlap, and the sweep would have stopped: so their row ranges
    // are disjoint, and the open set is a map from first row to (row end, column end). The
    // next rectangle meets one of them exactly when the open range starting last before its
    // row end reaches into its rows. O(n log n) whatever the layout (a column, full rows).
    let mut open: BTreeMap<i64, (i64, i64)> = BTreeMap::new();
    let mut closing: std::collections::BinaryHeap<std::cmp::Reverse<(i64, i64)>> =
        std::collections::BinaryHeap::new();
    for r in by_x {
        while let Some(&std::cmp::Reverse((x_end, y))) = closing.peek() {
            if x_end > r.x {
                break;
            }
            closing.pop();
            if open.get(&y).is_some_and(|&(_, e)| e == x_end) {
                open.remove(&y);
            }
        }
        if let Some((_, &(y_end, _))) = open.range(..r.y_end()).next_back()
            && y_end > r.y
        {
            return true;
        }
        open.insert(r.y, (r.y_end(), r.x_end()));
        closing.push(std::cmp::Reverse((r.x_end(), r.y)));
    }
    false
}

/// Plans a derived level, including one added after open.
pub fn plan_derived(
    id: SlideId,
    image: u16,
    level: u16,
    rect: Rect,
    synth: &dyn Synthesize,
    limits: &Limits,
) -> Result<Plan> {
    let mut pieces = Vec::new();
    synth.pieces(rect, &mut pieces);
    limits.within(Limit::PlannedTiles, wide(pieces.len()))?;
    let mut steps = Vec::with_capacity(pieces.len());
    let mut paints = Vec::with_capacity(pieces.len());
    let ordered = any_overlap(pieces.iter().copied());
    let variant = synth.variant();
    for piece in pieces {
        let key = match synth.key(piece) {
            DerivedKey::Chunk(index) => {
                chunk_key(id, image, level, ChunkKind::Derived { variant }, index)
            }
            DerivedKey::Region => chunk_key(
                id,
                image,
                level,
                ChunkKind::Region { variant },
                pack_region(piece).unwrap_or(u64::MAX),
            ),
            DerivedKey::Uncached => {
                chunk_key(id, image, level, ChunkKind::Region { variant }, u64::MAX)
            }
        };
        let step = u32::try_from(steps.len()).unwrap_or(u32::MAX);
        steps.push(Step {
            key,
            what: StepKind::Derived { piece },
        });
        paints.push(Paint {
            step,
            dst: piece,
            src: Point::default(),
        });
    }
    Ok(Plan {
        steps,
        paints,
        ordered,
    })
}

fn chunk_key(slide: SlideId, image: u16, level: u16, kind: ChunkKind, index: u64) -> ChunkKey {
    ChunkKey {
        slide,
        image,
        level,
        kind,
        index,
    }
}

/// [`check_loc`] for a stored input of a synthesizer: `level` of `image` is the input's level.
pub(crate) fn check_input_loc(
    slide: &SlideDesc,
    image: u16,
    level: u16,
    loc: &Loc,
    limits: &Limits,
) -> Result<()> {
    let (_, src) = image_level(slide, image, level)?;
    check_loc(slide, src, loc, limits).map_err(|e| match e {
        PlanError::Fail(e) => e,
        PlanError::Need(_) | PlanError::Wait(_) => corrupt(
            CorruptKind::Inconsistent,
            "checking a location needed tables",
        ),
    })
}

pub(crate) fn check_loc(
    slide: &SlideDesc,
    src: &LevelSource,
    loc: &Loc,
    limits: &Limits,
) -> std::result::Result<(), PlanError> {
    if usize::from(loc.codec) >= src.codecs.len() {
        return Err(PlanError::Fail(corrupt(
            CorruptKind::Inconsistent,
            format!(
                "codec {} of a chunk, the level has {} codecs",
                loc.codec,
                src.codecs.len()
            ),
        )));
    }
    let blob = slide
        .blobs
        .get(saturating_usize(u64::from(loc.blob.0)))
        .ok_or_else(|| {
            PlanError::Fail(corrupt(
                CorruptKind::OutOfRange,
                format!("blob {} is not one of this slide's blobs", loc.blob.0),
            ))
        })?;
    let len = blob.len();
    let mut total = 0u64;
    for range in &loc.ranges {
        if range.start > range.end || range.end > len {
            return Err(PlanError::Fail(corrupt(
                CorruptKind::OutOfRange,
                format!(
                    "range {}..{} outside blob {} of {len} bytes",
                    range.start, range.end, loc.blob.0
                ),
            )));
        }
        let n = range.end - range.start;
        limits
            .within(Limit::TileBytes, n)
            .map_err(PlanError::Fail)?;
        total = total.saturating_add(n);
    }
    limits
        .within(Limit::TileBytes, total)
        .map_err(PlanError::Fail)?;
    let pixels = u64::from(loc.size.w).saturating_mul(u64::from(loc.size.h));
    limits
        .within(Limit::DecodePixels, pixels)
        .map_err(PlanError::Fail)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use bytes::Bytes;
    use smallvec::smallvec;

    use super::*;
    use crate::core::{
        error::{Error, ErrorKind, StorageClass, StorageError},
        geom::Extent,
        io::{Access, Blob, BoxFut},
        pixel::SampleLayout,
        size::ByteSize,
        source::{Codec, ImageDesc, Metadata, Missing, Plane, SlideIdentity},
        test_rng::Rng,
    };

    /// A blob whose every read panics: `plan` must not touch it (invariant I2).
    struct Boom;

    impl Blob for Boom {
        fn len(&self) -> u64 {
            64
        }

        fn version(&self) -> Option<Version> {
            None
        }

        fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
            panic!("try_get");
        }

        fn get<'a>(&'a self, _: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
            panic!("get");
        }
    }

    struct NoReduce;

    impl crate::core::source::Decoders for NoReduce {
        fn probe(&self, _: &Codec, _: &[Bytes]) -> Result<crate::core::source::FrameInfo> {
            panic!("probe");
        }
        fn decode(
            &self,
            _: &Codec,
            _: &[Bytes],
            _: &crate::core::source::DecodeReq,
            _: &crate::core::source::DecodeCx<'_>,
        ) -> Result<crate::core::chunk::Chunk> {
            panic!("decode");
        }
        fn can_reduce(&self, _: &Codec, shift: u8) -> bool {
            (1..=3).contains(&shift)
        }
        fn heavy_pixels(&self, _: &Codec) -> u64 {
            u64::MAX
        }
        fn name(&self, _: &Codec) -> crate::core::error::CodecName {
            crate::core::error::CodecName::Raw
        }
    }

    struct FixedIndex;

    impl ChunkIndex for FixedIndex {
        fn locate_many(
            &self,
            chunks: &[u64],
            _: &Tables<'_>,
            out: &mut Vec<Option<Loc>>,
        ) -> std::result::Result<(), PlanError> {
            for &chunk in chunks {
                out.push(Some(Loc {
                    blob: BlobId(0),
                    ranges: smallvec![0..1],
                    codec: 0,
                    size: Size { w: 1, h: 1 },
                }));
                let _ = chunk;
            }
            Ok(())
        }
    }

    fn slide() -> SlideDesc {
        let grid = Grid {
            extent: Extent { w: 256, h: 256 },
            tile: Size { w: 64, h: 64 },
            origin: Point::default(),
            clipped_edge: true,
        };
        SlideDesc {
            identity: SlideIdentity {
                driver: "test",
                location: "mem".into(),
                versions: vec![None],
                limits: None,
            },
            meta: Metadata {
                container: crate::core::source::Container::Tiff,
                vendor: None,
                flavor: "test",
                mpp: None,
                objective_power: None,
                bounds: None,
                background: [0, 0, 0],
            },
            properties: BTreeMap::new(),
            images: vec![ImageDesc {
                plane: Plane::default(),
                layout: SampleLayout::RGB8,
                background: [9, 8, 7],
                levels: vec![LevelSource {
                    extent: grid.extent,
                    downsample: 1.0,
                    tile_hint: grid.tile,
                    layout: Layout::Grid {
                        grid,
                        index: Arc::new(FixedIndex),
                    },
                    codecs: smallvec![Codec::Raw(crate::core::source::RawLayout::Bgr {
                        wide: false
                    })],
                    missing: Missing::Background,
                    access: Access::Tiles,
                    regions: None,
                }],
            }],
            associated: Vec::new(),
            icc: None,
            blobs: vec![Arc::new(Boom)],
            profile: crate::core::io::ProfileId(0),
        }
    }

    /// `plan` never fetches: the blob panics if it is asked (invariant I2).
    #[test]
    fn plan_does_no_io() {
        let slide = slide();
        let dec = NoReduce;
        let mut rng = Rng::new(3);
        for _ in 0..30 {
            let rect = Rect {
                x: rng.range_i64(-20, 200),
                y: rng.range_i64(-20, 200),
                w: rng.below(80) as u32,
                h: rng.below(80) as u32,
            };
            let plan = plan(&slide, SlideId(1), 0, 0, rect, 0, &dec, &Limits::default()).unwrap();
            assert_eq!(plan.steps.len(), plan.paints.len());
            assert!(!plan.ordered);
        }
    }

    /// A level that does not divide by the shift is refused before any chunk is named.
    #[test]
    fn a_level_that_does_not_divide_is_not_reduced() {
        let mut slide = slide();
        let Layout::Grid { grid, .. } = &mut slide.images[0].levels[0].layout else {
            panic!("grid");
        };
        grid.tile = Size { w: 31, h: 64 };
        let dec = NoReduce;
        assert!(!can_reduce(&slide, 0, 0, 1, &dec));
        let err = plan(
            &slide,
            SlideId(1),
            0,
            0,
            Rect::new(0, 0, 10, 10),
            1,
            &dec,
            &Limits::default(),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            Error::InvalidRequest(InvalidRequest::Reduce { shift: 1 })
        ));
    }

    /// Reduced geometry uses the reference rounding: level size rounds up, the tile divides.
    #[test]
    fn reduced_grid_matches_the_reference_rounding() {
        let grid = Grid {
            extent: Extent { w: 100, h: 80 },
            tile: Size { w: 64, h: 64 },
            origin: Point::default(),
            clipped_edge: true,
        };
        let reduced = reduced_grid(grid, 1).unwrap();
        assert_eq!(reduced.extent, Extent { w: 50, h: 40 });
        assert_eq!(reduced.tile, Size { w: 32, h: 32 });
        assert_eq!((reduced.cols(), reduced.rows()), (2, 2));
        let paints: Vec<_> = reduced.cover(Rect::new(30, 0, 10, 10)).collect();
        assert_eq!(paints.len(), 2);
        assert_eq!(paints[0].0, 0);
        assert_eq!(
            paints[0].1.dst,
            Rect {
                x: 30,
                y: 0,
                w: 2,
                h: 10
            }
        );
        assert_eq!(paints[0].1.src, Point { x: 30, y: 0 });
        assert_eq!(paints[1].0, 1);
        assert_eq!(
            paints[1].1.dst,
            Rect {
                x: 32,
                y: 0,
                w: 8,
                h: 10
            }
        );
        assert_eq!(paints[1].1.src, Point { x: 0, y: 0 });
    }

    /// The metadata cache counts each lookup once, as a hit or a miss, and two caches
    /// count apart ("two engines share nothing").
    #[test]
    fn meta_cache_counts_each_lookup_once() {
        let cache = MetaCache::new(1 << 10);
        let other = MetaCache::new(1 << 10);
        let slide = SlideId(1);
        let key = MetaKey::Bytes {
            slide,
            blob: 0,
            start: 0,
            end: 10,
        };
        assert!(cache.get_bytes(slide, BlobId(0), &(0..10)).is_none());
        assert!(cache.get_bytes(slide, BlobId(0), &(0..10)).is_none());
        cache.insert(key, slide, 10, MetaVal::Bytes(Bytes::from(vec![1u8; 10])));
        for _ in 0..3 {
            assert!(cache.get_bytes(slide, BlobId(0), &(0..10)).is_some());
        }
        let s = cache.stats();
        assert_eq!((s.hits, s.misses), (3, 2));
        assert!(other.get_bytes(slide, BlobId(0), &(0..10)).is_none());
        let o = other.stats();
        assert_eq!((o.hits, o.misses), (0, 1));
        assert_eq!((cache.stats().hits, cache.stats().misses), (3, 2));
    }

    /// The metadata cache drops the entry used longest ago, a touch moving an entry to the
    /// young end.
    #[test]
    fn meta_cache_drops_the_least_recently_used() {
        let cache = MetaCache::new(30);
        let slide = SlideId(1);
        let key = |start: u64| MetaKey::Bytes {
            slide,
            blob: 0,
            start,
            end: start + 10,
        };
        for start in [0, 10, 20] {
            cache.insert(
                key(start),
                slide,
                10,
                MetaVal::Bytes(Bytes::from(vec![1u8; 10])),
            );
        }
        assert!(cache.get_bytes(slide, BlobId(0), &(0..10)).is_some());
        cache.insert(
            key(30),
            slide,
            10,
            MetaVal::Bytes(Bytes::from(vec![1u8; 10])),
        );
        assert!(
            cache.get_bytes(slide, BlobId(0), &(10..20)).is_none(),
            "the oldest"
        );
        for start in [0, 20, 30] {
            assert!(
                cache
                    .get_bytes(slide, BlobId(0), &(start..start + 10))
                    .is_some()
            );
        }
        assert_eq!(cache.usage(), (30, 30));
        // raw table bytes are counted where a read pins them, not here
        assert_eq!(cache.slide_bytes(slide), 0);
    }

    /// The sweep finds an overlap exactly when some pair of rectangles meets.
    #[test]
    fn overlap_sweep_matches_every_pair() {
        let mut rng = Rng::new(5);
        for _ in 0..300 {
            let n = rng.below(12) as usize;
            let rects: Vec<Rect> = (0..n)
                .map(|_| Rect {
                    x: rng.range_i64(-40, 40),
                    y: rng.range_i64(-40, 40),
                    w: rng.below(20) as u32,
                    h: rng.below(20) as u32,
                })
                .collect();
            let pairs = rects.iter().enumerate().any(|(i, a)| {
                rects[i + 1..]
                    .iter()
                    .any(|b| a.intersect(b).is_some() && !a.is_empty() && !b.is_empty())
            });
            assert_eq!(any_overlap(rects.iter().copied()), pairs, "{rects:?}");
        }
    }

    /// Locates every chunk at the same `Loc`, the case under test.
    struct OneLoc(Loc);

    impl ChunkIndex for OneLoc {
        fn locate_many(
            &self,
            chunks: &[u64],
            _: &Tables<'_>,
            out: &mut Vec<Option<Loc>>,
        ) -> std::result::Result<(), PlanError> {
            out.extend(chunks.iter().map(|_| Some(self.0.clone())));
            Ok(())
        }
    }

    fn limit_of(err: &Error) -> Option<Limit> {
        match err {
            Error::LimitExceeded { limit, .. } => Some(*limit),
            _ => None,
        }
    }

    /// A plan names at most `planned_tiles` chunks: one more is refused before a step is made.
    #[test]
    fn plan_checks_planned_tiles() {
        let slide = slide();
        let limits = Limits {
            planned_tiles: 4,
            ..Limits::default()
        };
        let at = |rect| plan(&slide, SlideId(1), 0, 0, rect, 0, &NoReduce, &limits);
        assert_eq!(at(Rect::new(0, 0, 128, 128)).unwrap().steps.len(), 4);
        // 3 x 2 chunks
        let err = at(Rect::new(0, 0, 129, 128)).unwrap_err();
        assert_eq!(limit_of(&err), Some(Limit::PlannedTiles), "{err}");
    }

    /// `resolve` checks a location against its blob and the limits before the executor fetches
    /// it: a range past the blob, a range or a chunk over `tile_bytes`, a size over
    /// `decode_pixels`. The blob panics if it is read. Each limit is met by one case and passed
    /// by another.
    #[rstest::rstest]
    #[case::up_to_the_end_of_the_blob(&[(48, 64)], 4, None)]
    #[case::past_the_blob(&[(60, 65)], 4, Some(Err(CorruptKind::OutOfRange)))]
    #[case::reversed(&[(10, 5)], 4, Some(Err(CorruptKind::OutOfRange)))]
    #[case::one_range_at_tile_bytes(&[(0, 16)], 4, None)]
    #[case::one_range_over_tile_bytes(&[(0, 17)], 4, Some(Ok(Limit::TileBytes)))]
    #[case::ranges_over_tile_bytes_together(&[(0, 9), (20, 29)], 4, Some(Ok(Limit::TileBytes)))]
    #[case::at_decode_pixels(&[(0, 1)], 4, None)]
    #[case::over_decode_pixels(&[(0, 1)], 5, Some(Ok(Limit::DecodePixels)))]
    fn resolve_checks_every_location(
        #[case] ranges: &[(u64, u64)],
        #[case] side: u32,
        #[case] fails: Option<std::result::Result<Limit, CorruptKind>>,
    ) {
        let mut slide = slide();
        slide.images[0].levels[0].layout = Layout::Grid {
            grid: Grid {
                extent: Extent { w: 256, h: 256 },
                tile: Size { w: 64, h: 64 },
                origin: Point::default(),
                clipped_edge: true,
            },
            index: Arc::new(OneLoc(Loc {
                blob: BlobId(0),
                ranges: ranges.iter().map(|&(start, end)| start..end).collect(),
                codec: 0,
                size: Size { w: side, h: side },
            })),
        };
        let limits = Limits {
            tile_bytes: ByteSize::bytes(16),
            decode_pixels: 16,
            ..Limits::default()
        };
        let planned = plan(
            &slide,
            SlideId(1),
            0,
            0,
            Rect::new(0, 0, 64, 64),
            0,
            &NoReduce,
            &limits,
        )
        .unwrap();
        let meta = MetaCache::new(1 << 20);
        let tables = Tables::new(&slide.blobs, &meta, SlideId(1), &limits);
        let got = resolve(&slide, 0, 0, &planned, &[0], &tables, &NoReduce, &limits);
        match (got, fails) {
            (Ok(r), None) => assert!(matches!(r[..], [Resolved::Stored { .. }])),
            (Err(PlanError::Fail(err)), Some(Ok(limit))) => {
                assert_eq!(limit_of(&err), Some(limit), "{err}");
            }
            (Err(PlanError::Fail(Error::Corrupt(c))), Some(Err(kind))) => assert_eq!(c.what, kind),
            (Err(PlanError::Fail(err)), want) => panic!("{err}, expected {want:?}"),
            (Err(PlanError::Need(n)), _) => panic!("asked for tables: {n:?}"),
            (Err(PlanError::Wait(w)), _) => panic!("waited: {w:?}"),
            (Ok(_), Some(want)) => panic!("accepted, expected {want:?}"),
        }
    }

    /// A placed plan is `ordered` exactly when two of the paints it selected overlap; items
    /// that overlap outside the window do not count.
    #[test]
    fn placed_plans_are_ordered_when_paints_overlap() {
        let items: Arc<[super::super::source::Placed]> = Arc::from(
            [
                (Rect::new(0, 0, 8, 8), 0),
                (Rect::new(8, 0, 8, 8), 1),
                (Rect::new(4, 4, 8, 8), 2),
                (Rect::new(40, 0, 8, 8), 3),
                (Rect::new(44, 0, 8, 8), 4),
            ]
            .map(|(dst, chunk)| super::super::source::Placed {
                dst,
                src: Point::default(),
                chunk,
            }),
        );
        let mut slide = slide();
        slide.images[0].levels[0].layout = Layout::Placed {
            spatial: super::super::source::SpatialIndex::new(Arc::clone(&items)),
            items,
            index: Arc::new(FixedIndex),
        };
        let ordered = |rect| {
            let p = plan(
                &slide,
                SlideId(1),
                0,
                0,
                rect,
                0,
                &NoReduce,
                &Limits::default(),
            )
            .unwrap();
            (p.paints.len(), p.ordered)
        };
        assert_eq!(ordered(Rect::new(0, 0, 16, 4)), (2, false), "side by side");
        assert_eq!(
            ordered(Rect::new(0, 0, 16, 16)),
            (3, true),
            "item 2 over 0 and 1"
        );
        assert_eq!(ordered(Rect::new(40, 0, 4, 8)), (1, false), "one item");
        assert_eq!(ordered(Rect::new(40, 0, 16, 8)), (2, true), "items 3 and 4");
    }

    /// Every chunk is one step, however its items interleave with other chunks', below and past
    /// the steps looked up along the list (`FEW_STEPS`) before the map takes over.
    #[rstest::rstest]
    #[case::few(FEW_STEPS - 1)]
    #[case::at_the_switch(FEW_STEPS + 1)]
    #[case::many(5 * FEW_STEPS)]
    fn placed_items_of_one_chunk_share_its_step(#[case] chunks: usize) {
        // three items a chunk, in rounds: chunk 0, 1, ..., n-1, then 0, 1, ... again
        let n = u64::try_from(chunks).unwrap();
        let items: Arc<[super::super::source::Placed]> = (0..3 * n)
            .map(|i| super::super::source::Placed {
                dst: Rect::new(i64::try_from(i).unwrap() * 4, 0, 4, 4),
                src: Point::default(),
                chunk: (i % n) * 7 + 3,
            })
            .collect();
        let mut slide = slide();
        slide.images[0].levels[0].layout = Layout::Placed {
            spatial: super::super::source::SpatialIndex::new(Arc::clone(&items)),
            items: Arc::clone(&items),
            index: Arc::new(FixedIndex),
        };
        let w = u32::try_from(12 * n).unwrap();
        let p = plan(
            &slide,
            SlideId(1),
            0,
            0,
            Rect::new(0, 0, w, 4),
            0,
            &NoReduce,
            &Limits::default(),
        )
        .unwrap();
        assert_eq!(p.steps.len(), chunks);
        assert_eq!(p.paints.len(), 3 * chunks);
        for paint in &p.paints {
            let step = &p.steps[usize::try_from(paint.step).unwrap()];
            let want = items
                .iter()
                .find(|it| it.dst == paint.dst)
                .map(|it| it.chunk)
                .unwrap();
            assert!(
                matches!(step.what, StepKind::Stored { chunk } if chunk == want),
                "paint at {:?} has step {:?}, chunk {want}",
                paint.dst,
                step.what
            );
        }
        let mut seen: Vec<u64> = p
            .steps
            .iter()
            .filter_map(|s| match s.what {
                StepKind::Stored { chunk } => Some(chunk),
                StepKind::Derived { .. } => None,
            })
            .collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), chunks, "no chunk has two steps");
    }

    /// An index placing items at a reduced scale as Leica does: each item's
    /// origin rounded to the nearest reduced pixel, its size rounded up.
    struct Rounding;

    impl ChunkIndex for Rounding {
        fn locate_many(
            &self,
            chunks: &[u64],
            t: &Tables<'_>,
            out: &mut Vec<Option<Loc>>,
        ) -> std::result::Result<(), PlanError> {
            FixedIndex.locate_many(chunks, t, out)
        }

        fn reduced_item(&self, item: &super::super::source::Placed, shift: u8) -> Option<Rect> {
            let d = 1i64 << shift;
            let at = |v: i64| v.saturating_add(d / 2).div_euclid(d);
            let du = 1u32 << shift;
            Some(Rect::new(
                at(item.dst.x),
                at(item.dst.y),
                item.dst.w.div_ceil(du),
                item.dst.h.div_ceil(du),
            ))
        }
    }

    /// A placed level takes a reduced read only when its index places items at that scale
    /// (`ChunkIndex::reduced_item`, Leica's reduced plans); the plan then paints each
    /// item where the index says, keys its chunks reduced, and leaves out the items the window
    /// misses at that scale. An index without the hook refuses: placed
    /// levels take no reduced read.
    #[test]
    fn placed_levels_reduce_through_their_index() {
        let items: Arc<[super::super::source::Placed]> = Arc::from(
            [
                (Rect::new(0, 0, 64, 64), 0),
                (Rect::new(67, 3, 64, 50), 1),
                (Rect::new(200, 200, 30, 30), 2),
            ]
            .map(|(dst, chunk)| super::super::source::Placed {
                dst,
                src: Point::default(),
                chunk,
            }),
        );
        let mut slide = slide();
        let placed = |index: Arc<dyn ChunkIndex>| Layout::Placed {
            spatial: super::super::source::SpatialIndex::new(Arc::clone(&items)),
            items: Arc::clone(&items),
            index,
        };
        slide.images[0].levels[0].layout = placed(Arc::new(FixedIndex));
        assert!(!can_reduce(&slide, 0, 0, 1, &NoReduce));
        let refused = plan(
            &slide,
            SlideId(1),
            0,
            0,
            Rect::new(0, 0, 8, 8),
            1,
            &NoReduce,
            &Limits::default(),
        );
        assert!(matches!(
            refused,
            Err(Error::InvalidRequest(InvalidRequest::Reduce { shift: 1 }))
        ));
        slide.images[0].levels[0].layout = placed(Arc::new(Rounding));
        assert!(can_reduce(&slide, 0, 0, 2, &NoReduce));
        let p = plan(
            &slide,
            SlideId(1),
            0,
            0,
            Rect::new(0, 0, 40, 40),
            2,
            &NoReduce,
            &Limits::default(),
        )
        .unwrap();
        let paints: Vec<(i64, i64, u32, u32, u64)> = p
            .paints
            .iter()
            .map(|q| {
                let chunk = match p.steps[q.step as usize].what {
                    StepKind::Stored { chunk } => chunk,
                    StepKind::Derived { .. } => u64::MAX,
                };
                (q.dst.x, q.dst.y, q.dst.w, q.dst.h, chunk)
            })
            .collect();
        // 67 / 4 = 16.75 rounds to 17, 3 / 4 to 1; item 2 at 50 is outside the window
        assert_eq!(paints, [(0, 0, 16, 16, 0), (17, 1, 16, 13, 1)]);
        assert!(
            p.steps
                .iter()
                .all(|s| s.key.kind == ChunkKind::Pixels { reduce: 2 })
        );
    }

    /// Reduced placed plans divide an item's source offset by the scale, find an item whose
    /// rounded place reaches into the window though its full-resolution place does not, refuse
    /// a read touching an item the index does not place, and refuse a shift past 3.
    #[test]
    fn placed_reduced_plans_keep_sources_and_margins() {
        let placed =
            |dst: Rect, src: Point, chunk: u64| super::super::source::Placed { dst, src, chunk };
        let items: Arc<[super::super::source::Placed]> = Arc::from([
            // source offset 8, 4: 2, 1 at 1/4
            placed(Rect::new(40, 40, 16, 16), Point { x: 8, y: 4 }, 0),
            // 38..39 at full resolution, before the window's 40; (38 + 2) / 4 = 10 at 1/4
            placed(Rect::new(38, 44, 1, 4), Point::default(), 1),
            // far away: no reduced place
            placed(Rect::new(200, 200, 8, 8), Point::default(), 2),
        ]);
        struct Partial;
        impl ChunkIndex for Partial {
            fn locate_many(
                &self,
                chunks: &[u64],
                t: &Tables<'_>,
                out: &mut Vec<Option<Loc>>,
            ) -> std::result::Result<(), PlanError> {
                FixedIndex.locate_many(chunks, t, out)
            }
            fn reduced_item(&self, item: &super::super::source::Placed, shift: u8) -> Option<Rect> {
                (item.chunk != 2).then(|| Rounding.reduced_item(item, shift))?
            }
        }
        let mut slide = slide();
        slide.images[0].levels[0].layout = Layout::Placed {
            spatial: super::super::source::SpatialIndex::new(Arc::clone(&items)),
            items: Arc::clone(&items),
            index: Arc::new(Partial),
        };
        let at = |rect: Rect, shift: u8| {
            plan(
                &slide,
                SlideId(1),
                0,
                0,
                rect,
                shift,
                &NoReduce,
                &Limits::default(),
            )
        };
        let p = at(Rect::new(10, 10, 8, 8), 2).unwrap();
        let paints: Vec<(i64, i64, u32, u32, i64, i64)> = p
            .paints
            .iter()
            .map(|q| (q.dst.x, q.dst.y, q.dst.w, q.dst.h, q.src.x, q.src.y))
            .collect();
        assert_eq!(
            paints,
            [(10, 10, 4, 4, 2, 1), (10, 11, 1, 1, 0, 0)],
            "the source divided, the item past the edge found"
        );
        // a read touching the item the index does not place is refused
        assert!(matches!(
            at(Rect::new(48, 48, 8, 8), 2),
            Err(Error::InvalidRequest(InvalidRequest::Reduce { shift: 2 }))
        ));
        // nothing decodes past 1/8: `plan` refuses through `can_reduce`, and the placed plan
        // refuses on its own when asked directly
        assert!(matches!(
            at(Rect::new(0, 0, 4, 4), 4),
            Err(Error::InvalidRequest(InvalidRequest::Reduce { shift: 4 }))
        ));
        let spatial = super::super::source::SpatialIndex::new(Arc::clone(&items));
        assert!(matches!(
            plan_placed_reduced(
                SlideId(1),
                0,
                0,
                Rect::new(0, 0, 4, 4),
                4,
                &items,
                &spatial,
                &Partial,
                &Limits::default(),
            ),
            Err(Error::InvalidRequest(InvalidRequest::Reduce { shift: 4 }))
        ));
    }

    /// A slide whose parsed tables were all evicted leaves nothing behind: a long-lived cache
    /// does not grow with the slides it has seen.
    #[test]
    fn a_slide_without_tables_has_no_count() {
        let cache = MetaCache::new(10);
        for n in 0..100 {
            let slide = SlideId(n);
            let key = MetaKey::Parsed {
                slide,
                image: 0,
                level: 0,
                tag: 1,
                ty: TypeId::of::<u32>(),
            };
            cache.insert(key, slide, 10, MetaVal::Parsed(Arc::new(n)));
        }
        assert_eq!(cache.slide_bytes(SlideId(99)), 10);
        assert_eq!(lock(&cache.inner).slides.len(), 1);
    }

    /// Evicting raw table bytes leaves the slide's count of parsed tables as it was: only a
    /// parsed table is counted there.
    #[test]
    fn evicted_raw_bytes_leave_the_parsed_count() {
        let cache = MetaCache::new(20);
        let slide = SlideId(1);
        let parsed = MetaKey::Parsed {
            slide,
            image: 0,
            level: 0,
            tag: 1,
            ty: TypeId::of::<u32>(),
        };
        let raw = |start: u64| MetaKey::Bytes {
            slide,
            blob: 0,
            start,
            end: start + 10,
        };
        cache.insert(parsed, slide, 10, MetaVal::Parsed(Arc::new(7u32)));
        cache.insert(
            raw(0),
            slide,
            10,
            MetaVal::Bytes(Bytes::from(vec![1u8; 10])),
        );
        assert!(
            cache
                .get_parsed::<u32>(
                    slide,
                    TableId {
                        image: 0,
                        level: 0,
                        tag: 1
                    }
                )
                .is_some()
        );
        // the raw bytes are now the oldest: the next insert evicts them
        cache.insert(
            raw(10),
            slide,
            10,
            MetaVal::Bytes(Bytes::from(vec![1u8; 10])),
        );
        assert!(cache.get_bytes(slide, BlobId(0), &(0..10)).is_none());
        assert_eq!(cache.slide_bytes(slide), 10);
    }

    /// A blob of `len` zero bytes with nothing at hand, as on a store.
    struct Far(u64);

    impl Blob for Far {
        fn len(&self) -> u64 {
            self.0
        }

        fn version(&self) -> Option<Version> {
            None
        }

        fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
            None
        }

        fn get<'a>(&'a self, _: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }
    }

    /// A need round over `wants`, each piece fetched as asked.
    fn round(
        t: &Tables<'_>,
        wants: &[(BlobId, Range<u64>)],
    ) -> std::result::Result<Vec<Option<Range<u64>>>, PlanError> {
        t.begin_round(&mut wants.to_vec(), |_, _, _| {})
    }

    fn wants(e: PlanError) -> Vec<(BlobId, Range<u64>)> {
        match e {
            PlanError::Need(n) => n.wants.to_vec(),
            PlanError::Wait(w) => panic!("{w:?}"),
            PlanError::Fail(e) => panic!("{e}"),
        }
    }

    /// A scan piece asked through `scan_need` is held for one
    /// round only, never remembered in the metadata cache, and counted against
    /// `tile_table_bytes` while held; a round of pieces that move their blob's scan forward is
    /// not charged against `plan_rounds`, one that goes back, or names other bytes, is.
    #[test]
    fn scan_pieces_are_held_one_round_and_free_moving_forward() {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(1 << 20))];
        let meta = MetaCache::new(1 << 30);
        let limits = Limits {
            plan_rounds: 1,
            tile_table_bytes: ByteSize::bytes(1000),
            ..Limits::default()
        };
        let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
        let b = BlobId(0);
        assert_eq!(wants(t.scan_bytes(b, 0..100).unwrap_err()), [(b, 0..100)]);
        // the missed range rides with the piece to the round
        let piece = wants(t.scan_need(b, 0..100, 0..400));
        assert_eq!(round(&t, &piece).ok(), Some(vec![Some(0..100)]));
        t.hold(b, 0..400, Bytes::from(vec![7; 400])).ok().unwrap();
        assert_eq!(t.rounds(), 0, "forward: free");
        assert_eq!(&t.scan_bytes(b, 100..300).ok().unwrap()[..], &[7; 200][..]);
        assert!(
            matches!(t.bytes(b, 100..300), Err(PlanError::Need(_))),
            "not pinned"
        );
        assert_eq!(meta.usage().0, 0, "not remembered");
        assert!(
            t.within(601).is_err() && t.within(600).is_ok(),
            "held bytes count"
        );
        // the next piece, forward: free, the last one dropped
        let piece = wants(t.scan_need(b, 400..500, 400..800));
        assert_eq!(round(&t, &piece).ok(), Some(vec![Some(400..500)]));
        assert!(
            matches!(t.scan_bytes(b, 100..300), Err(PlanError::Need(_))),
            "dropped"
        );
        t.hold(b, 400..800, Bytes::from(vec![8; 400])).ok().unwrap();
        assert_eq!(t.rounds(), 0);
        // behind what this read fetched: charged, the next one past plan_rounds
        let piece = wants(t.scan_need(b, 300..500, 300..500));
        assert_eq!(round(&t, &piece).ok(), Some(vec![Some(300..500)]));
        assert_eq!(t.rounds(), 1);
        let piece = wants(t.scan_need(b, 900..1000, 900..1000));
        assert!(round(&t, &piece).is_ok(), "forward again: free");
        let piece = wants(t.scan_need(b, 100..200, 100..200));
        assert!(matches!(
            round(&t, &piece),
            Err(PlanError::Fail(Error::Corrupt(c))) if c.what == CorruptKind::PlanLoop
        ));
        // a range not asked as a scan piece, alone or with one: charged, pinned
        let t = Tables::new(&blobs, &meta, SlideId(2), &limits);
        let piece = wants(t.scan_need(b, 0..10, 0..10));
        assert_eq!(
            round(&t, &[piece[0].clone(), (b, 20..30)]).ok(),
            Some(vec![Some(0..10), None])
        );
        assert_eq!(t.rounds(), 1);
        // a piece that does not cover what was missed is widened to; one asked twice keeps the
        // span of both misses
        let t = Tables::new(&blobs, &meta, SlideId(4), &limits);
        assert_eq!(wants(t.scan_need(b, 100..120, 50..110)), [(b, 50..120)]);
        let _ = t.scan_need(b, 60..70, 50..120);
        assert_eq!(round(&t, &[(b, 50..120)]).ok(), Some(vec![Some(60..120)]));
        // An empty round is charged (a driver that needs nothing would
        // loop forever otherwise)
        let t = Tables::new(&blobs, &meta, SlideId(5), &limits);
        assert!(round(&t, &[]).is_ok());
        assert_eq!(t.rounds(), 1);
        assert!(round(&t, &[]).is_err(), "past plan_rounds");
        // an empty piece moves nothing forward: charged
        let t = Tables::new(&blobs, &meta, SlideId(3), &limits);
        let piece = wants(t.scan_need(b, 10..10, 10..10));
        assert!(round(&t, &piece).is_ok());
        assert_eq!(t.rounds(), 1);
        // a piece outside the blob fails at once
        assert!(matches!(
            t.scan_need(
                b,
                (1 << 20) - 1..(1 << 20) + 1,
                (1 << 20) - 1..(1 << 20) + 1
            ),
            PlanError::Fail(_)
        ));
        assert!(matches!(
            t.scan_need(b, (1 << 20) + 1..(1 << 20) + 2, 0..10),
            PlanError::Fail(_)
        ));
    }

    // --- one build of a parsed table at a time (single flight) ---

    const TABLE: TableId = TableId {
        image: 0,
        level: 0,
        tag: 1,
    };

    /// Spins until `flag` is set; past five seconds the test fails rather than hangs.
    fn until(flag: &std::sync::atomic::AtomicBool) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !flag.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < end, "never set");
            std::thread::yield_now();
        }
    }

    /// The waiter `r` holds: a read asked a table another read builds.
    fn waits<T: fmt::Debug>(r: std::result::Result<T, PlanError>) -> TableWait {
        match r {
            Err(PlanError::Wait(w)) => w,
            other => panic!("expected a wait, got {other:?}"),
        }
    }

    /// One read builds a table at a time: the reads that ask meanwhile wait and get the table
    /// it built (the same `Arc`), whether or not the metadata cache keeps it (a budget of 0
    /// keeps nothing); `build` runs once.
    #[test]
    fn a_table_is_built_once_while_others_wait() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(1 << 20))];
        let meta = MetaCache::new(0);
        let limits = Limits::default();
        let builds = AtomicUsize::new(0);
        let waiting = AtomicUsize::new(0);
        let all_wait = AtomicBool::new(false);
        let got: Vec<Arc<u64>> = std::thread::scope(|s| {
            let builder = s.spawn(|| {
                let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
                t.parsed::<u64>(TABLE, |_| {
                    builds.fetch_add(1, Ordering::SeqCst);
                    until(&all_wait);
                    Ok((42, 8))
                })
                .ok()
                .unwrap()
            });
            // the builder holds the claim before the others ask
            while meta.building() == 0 {
                std::thread::yield_now();
            }
            let others: Vec<_> = (0..7)
                .map(|_| {
                    s.spawn(|| {
                        let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
                        let w = waits(t.parsed::<u64>(TABLE, |_| {
                            builds.fetch_add(1, Ordering::SeqCst);
                            Ok((7, 8))
                        }));
                        if waiting.fetch_add(1, Ordering::SeqCst) == 6 {
                            all_wait.store(true, Ordering::SeqCst);
                        }
                        crate::core::task::block_on(t.wait(w)).unwrap();
                        let v = t
                            .parsed::<u64>(TABLE, |_| panic!("built again"))
                            .ok()
                            .unwrap();
                        assert_eq!(t.rounds(), 0, "a wait for a table built is not a round");
                        v
                    })
                })
                .collect();
            let mut got = vec![builder.join().unwrap()];
            got.extend(others.into_iter().map(|h| h.join().unwrap()));
            got
        });
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        assert!(got.iter().all(|v| Arc::ptr_eq(v, &got[0]) && **v == 42));
        assert_eq!(meta.building(), 0, "no claim left");
    }

    /// A waiter polled again with another waker (a `select!`, a future
    /// moved to another task) is woken on that waker when the build ends, not on the first.
    #[test]
    fn a_waiter_polled_again_is_woken_on_its_new_waker() {
        use std::{sync::atomic::AtomicUsize, task::Wake};
        struct Count(AtomicUsize);
        impl Wake for Count {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(1 << 20))];
        let meta = MetaCache::new(1 << 20);
        let limits = Limits::default();
        let b = BlobId(0);
        // the builder keeps its claim between two rounds
        let builder = Tables::new(&blobs, &meta, SlideId(1), &limits);
        let half = builder.parsed::<u64>(TABLE, |t| t.bytes(b, 0..10).map(|_| (1, 8)));
        assert!(matches!(half, Err(PlanError::Need(_))));
        let other = Tables::new(&blobs, &meta, SlideId(1), &limits);
        let w = waits(other.parsed::<u64>(TABLE, |_| panic!("the builder builds it")));
        let (first, second) = (
            Arc::new(Count(AtomicUsize::new(0))),
            Arc::new(Count(AtomicUsize::new(0))),
        );
        let (wa, wb) = (Waker::from(first.clone()), Waker::from(second.clone()));
        let mut fut = Box::pin(other.wait(w));
        assert!(
            fut.as_mut()
                .poll(&mut Context::from_waker(&wa))
                .is_pending()
        );
        assert!(
            fut.as_mut()
                .poll(&mut Context::from_waker(&wb))
                .is_pending()
        );
        let built = builder.parsed::<u64>(TABLE, |_| Ok((3, 8))).ok().unwrap();
        assert_eq!(*built, 3);
        assert_eq!(second.0.load(Ordering::SeqCst), 1, "the new waker is woken");
        assert_eq!(first.0.load(Ordering::SeqCst), 0, "the old one is not");
        assert!(matches!(
            fut.as_mut().poll(&mut Context::from_waker(&wb)),
            Poll::Ready(Ok(()))
        ));
        drop(fut);
        let got = other
            .parsed::<u64>(TABLE, |_| panic!("built again"))
            .ok()
            .unwrap();
        assert!(Arc::ptr_eq(&got, &built));
        assert_eq!(meta.building(), 0);
    }

    /// A table a read built stays the read's when the metadata cache
    /// does not keep it (a budget of 0): [`Tables::peek`] and [`Tables::parsed`] find it, it is
    /// not built again, and its weight counts against the read's table bytes.
    #[test]
    fn a_table_built_stays_with_its_read_when_the_cache_keeps_nothing() {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(1 << 20))];
        let meta = MetaCache::new(0);
        let limits = Limits {
            tile_table_bytes: ByteSize::bytes(100),
            ..Limits::default()
        };
        let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
        assert!(t.peek::<u64>(TABLE).is_none());
        let built = t.parsed::<u64>(TABLE, |_| Ok((9, 60))).ok().unwrap();
        assert_eq!(meta.usage().0, 0, "the cache keeps nothing");
        assert!(Arc::ptr_eq(&t.peek::<u64>(TABLE).unwrap(), &built));
        let again = t
            .parsed::<u64>(TABLE, |_| panic!("built again"))
            .ok()
            .unwrap();
        assert!(Arc::ptr_eq(&again, &built));
        // 60 of the 100 bytes are held by the read
        let next = TableId { tag: 2, ..TABLE };
        assert!(matches!(
            t.parsed::<u64>(next, |_| Ok((1, 50))),
            Err(PlanError::Fail(Error::LimitExceeded { .. }))
        ));
        // another read does not see it
        let other = Tables::new(&blobs, &meta, SlideId(1), &limits);
        assert!(other.peek::<u64>(TABLE).is_none());
    }

    /// The tables a read built stay counted against
    /// `tile_table_bytes` while the read holds them, after the metadata cache evicted them: 30
    /// tables of 90 bytes under 1000, eleven built then the limit, whatever the cache (none,
    /// one table, all of them).
    #[test]
    fn a_read_counts_the_tables_it_holds_whatever_the_cache_keeps() {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(1 << 20))];
        let limits = Limits {
            tile_table_bytes: ByteSize::bytes(1000),
            ..Limits::default()
        };
        for budget in [0u64, 100, 1 << 20] {
            let meta = MetaCache::new(budget);
            let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
            let mut built = 0u32;
            let err = loop {
                let id = TableId {
                    tag: 100 + built,
                    ..TABLE
                };
                match t.parsed::<u32>(id, |_| Ok((built, 90))) {
                    Ok(_) => built += 1,
                    Err(PlanError::Fail(e)) => break e,
                    Err(_) => panic!("budget {budget}: not a failure"),
                }
                assert!(built < 30, "budget {budget}: all 30 built");
            };
            assert_eq!(built, 11, "budget {budget}");
            assert!(
                matches!(
                    err,
                    Error::LimitExceeded {
                        limit: Limit::TileTableBytes,
                        ..
                    }
                ),
                "budget {budget}: {err}"
            );
            assert_eq!(t.room(), 10, "budget {budget}");
        }
    }

    /// A table the metadata cache holds and the read holds too counts
    /// once: 600 and 300 bytes fit 1000, 200 more do not. Evicted by another slide's table, it
    /// still counts once, now as the read's.
    #[test]
    fn a_table_cached_and_held_counts_once() {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(1 << 20))];
        let limits = Limits {
            tile_table_bytes: ByteSize::bytes(1000),
            ..Limits::default()
        };
        let meta = MetaCache::new(1000);
        let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
        t.parsed::<u64>(TABLE, |_| Ok((1, 600))).ok().unwrap();
        assert_eq!(meta.slide_bytes(SlideId(1)), 600);
        t.parsed::<u64>(TableId { tag: 2, ..TABLE }, |_| Ok((2, 300)))
            .ok()
            .unwrap();
        assert_eq!(t.room(), 100);
        assert!(matches!(
            t.parsed::<u64>(TableId { tag: 3, ..TABLE }, |_| Ok((3, 200))),
            Err(PlanError::Fail(Error::LimitExceeded { .. }))
        ));
        // another slide's table pushes both out of the cache: the read still holds 900 bytes
        let other = Tables::new(&blobs, &meta, SlideId(2), &limits);
        other.parsed::<u64>(TABLE, |_| Ok((4, 1000))).ok().unwrap();
        assert_eq!(meta.slide_bytes(SlideId(1)), 0);
        assert_eq!(t.room(), 100);
        // a table of this read only counts while the read holds it
        let own = t
            .keep_own::<u64>(TableId { tag: 5, ..TABLE }, 5, 100)
            .ok()
            .unwrap();
        assert_eq!(*own, 5);
        assert_eq!(t.room(), 0);
        assert!(Arc::ptr_eq(
            &t.peek::<u64>(TableId { tag: 5, ..TABLE }).unwrap(),
            &own
        ));
        assert!(other.peek::<u64>(TableId { tag: 5, ..TABLE }).is_none());
        assert!(
            meta.get_parsed::<u64>(SlideId(1), TableId { tag: 5, ..TABLE })
                .is_none()
        );
        // kept again under its id: replaced, counted once
        t.keep_own::<u64>(TableId { tag: 5, ..TABLE }, 6, 100)
            .ok()
            .unwrap();
        assert_eq!(t.room(), 0);
        assert!(matches!(
            t.keep_own::<u64>(TableId { tag: 6, ..TABLE }, 7, 1),
            Err(PlanError::Fail(Error::LimitExceeded { .. }))
        ));
    }

    /// A table another read built and this read waited
    /// for counts once against this read's table bytes, at its weight, whether or not the
    /// metadata cache keeps it: 300 bytes of 1000, 700 left, with a cache of nothing and a
    /// cache of everything; the waiter counted before it waited, so no later eviction check
    /// makes up for a table marked wrongly.
    #[test]
    fn a_waited_table_counts_once_whatever_the_cache_keeps() {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(1 << 20))];
        let limits = Limits {
            tile_table_bytes: ByteSize::bytes(1000),
            ..Limits::default()
        };
        let b = BlobId(0);
        for budget in [0u64, 1 << 20] {
            let meta = MetaCache::new(budget);
            let builder = Tables::new(&blobs, &meta, SlideId(1), &limits);
            let half = builder.parsed::<u64>(TABLE, |t| t.bytes(b, 0..10).map(|_| (1, 300)));
            assert!(matches!(half, Err(PlanError::Need(_))));
            let waiter = Tables::new(&blobs, &meta, SlideId(1), &limits);
            let w = waits(waiter.parsed::<u64>(TABLE, |_| panic!("the builder builds it")));
            // the waiter counted its tables before it waits, as a read checks its limits
            assert_eq!(waiter.room(), 1000, "budget {budget}");
            builder.parsed::<u64>(TABLE, |_| Ok((3, 300))).ok().unwrap();
            crate::core::task::block_on(waiter.wait(w)).unwrap();
            assert_eq!(*waiter.peek::<u64>(TABLE).unwrap(), 3, "budget {budget}");
            assert_eq!(waiter.room(), 700, "budget {budget}");
        }
    }

    /// A table the metadata cache held, cleared from it since, counts
    /// as the read's while the read holds it: 600 bytes of 1000, 400 left before and after the
    /// clear.
    #[test]
    fn a_held_table_counts_after_the_cache_is_cleared() {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(1 << 20))];
        let limits = Limits {
            tile_table_bytes: ByteSize::bytes(1000),
            ..Limits::default()
        };
        let meta = MetaCache::new(1 << 20);
        let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
        t.parsed::<u64>(TABLE, |_| Ok((1, 600))).ok().unwrap();
        assert_eq!(t.room(), 400);
        meta.clear();
        assert_eq!(meta.slide_bytes(SlideId(1)), 0);
        assert_eq!(t.room(), 400);
    }

    /// A scan piece that fetches again as many bytes as
    /// it moves is free, one that fetches again more (less than twice) is charged; and how far
    /// a blob's scan reached is the furthest end fetched, not the last: after `0..100` and a
    /// charged `10..50`, `51..120` fetches 49 bytes again for 20 moved, charged.
    #[test]
    fn a_free_scan_piece_fetches_again_at_most_what_it_moves() {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(1 << 20))];
        let meta = MetaCache::new(1 << 30);
        let limits = Limits {
            plan_rounds: 8,
            tile_table_bytes: ByteSize::bytes(1000),
            ..Limits::default()
        };
        let b = BlobId(0);
        let step = |t: &Tables<'_>, r: Range<u64>| {
            let piece = wants(t.scan_need(b, r.clone(), r.clone()));
            round(t, &piece).ok().unwrap();
            let len = usize::try_from(r.end - r.start).unwrap();
            t.hold(b, r, Bytes::from(vec![1; len])).ok().unwrap();
            t.rounds()
        };
        let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
        assert_eq!(step(&t, 0..100), 0);
        assert_eq!(step(&t, 50..150), 0, "50 again for 50 moved: free");
        assert_eq!(step(&t, 80..200), 1, "70 again for 50 moved: charged");
        let t = Tables::new(&blobs, &meta, SlideId(2), &limits);
        assert_eq!(step(&t, 0..100), 0);
        assert_eq!(step(&t, 10..50), 1, "behind: charged");
        assert_eq!(step(&t, 51..120), 2, "49 again for 20 moved: charged");
    }

    /// A build that fails shares its error with the reads waiting for it (same kind and
    /// message, built once); with nobody waiting its read gets the error as it is.
    #[test]
    fn a_failed_build_shares_its_error() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(1 << 20))];
        let meta = MetaCache::new(1 << 20);
        let limits = Limits::default();
        let builds = AtomicUsize::new(0);
        let asked = AtomicBool::new(false);
        let damaged = || corrupt(CorruptKind::Other, "a damaged table");
        let (mine, theirs) = std::thread::scope(|s| {
            let builder = s.spawn(|| {
                let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
                t.parsed::<u64>(TABLE, |_| {
                    builds.fetch_add(1, Ordering::SeqCst);
                    until(&asked);
                    Err(PlanError::Fail(damaged()))
                })
                .err()
                .unwrap()
            });
            while meta.building() == 0 {
                std::thread::yield_now();
            }
            let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
            let w = waits(t.parsed::<u64>(TABLE, |_| panic!("built twice")));
            asked.store(true, Ordering::SeqCst);
            let theirs = crate::core::task::block_on(t.wait(w)).unwrap_err();
            (builder.join().unwrap(), theirs)
        });
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        let PlanError::Fail(mine) = mine else {
            panic!("{mine:?}")
        };
        for e in [&mine, &theirs] {
            assert!(matches!(e, Error::Shared(_)), "{e:?}");
            assert_eq!(e.kind(), damaged().kind());
            assert_eq!(e.to_string(), damaged().to_string());
        }
        // alone: the error as it is, and the next read builds again (errors are not kept)
        let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
        let alone = t.parsed::<u64>(TABLE, |_| Err(PlanError::Fail(damaged())));
        assert!(matches!(alone, Err(PlanError::Fail(Error::Corrupt(_)))));
        assert!(t.parsed::<u64>(TABLE, |_| Ok((1, 8))).is_ok());
        assert_eq!(meta.building(), 0);
    }

    /// The storage failing to read a table's bytes fails the reads waiting for that table with
    /// the same error, at once; an error of the file leaves the claims to their need loop.
    #[test]
    fn a_storage_failure_ends_the_waits_for_its_tables() {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(1 << 20))];
        let meta = MetaCache::new(1 << 20);
        let limits = Limits::default();
        let outage = || Error::Io(std::io::Error::from(std::io::ErrorKind::TimedOut));
        let build =
            |t: &Tables<'_>| t.parsed::<u64>(TABLE, |t| t.bytes(BlobId(0), 0..10).map(|_| (1, 8)));
        let builder = Tables::new(&blobs, &meta, SlideId(1), &limits);
        assert!(matches!(build(&builder), Err(PlanError::Need(_))));
        let other = Tables::new(&blobs, &meta, SlideId(1), &limits);
        let w = waits(other.parsed::<u64>(TABLE, |_| panic!("being built")));

        let damaged = builder.fail_claims(corrupt(CorruptKind::OutOfRange, "past the end"));
        assert!(matches!(damaged, Error::Corrupt(_)), "{damaged:?}");
        assert_eq!(meta.building(), 1, "the need loop gives the claim up");

        let mine = builder.fail_claims(outage());
        let theirs = crate::core::task::block_on(other.wait(w)).unwrap_err();
        for e in [&mine, &theirs] {
            assert!(matches!(e, Error::Shared(_)), "{e:?}");
            assert_eq!(e.kind(), ErrorKind::Retryable);
        }
        assert_eq!(other.rounds(), 0);
        assert_eq!(meta.building(), 0);
        // nobody waits: the error as it is
        assert!(matches!(build(&builder), Err(PlanError::Need(_))));
        assert!(matches!(builder.fail_claims(outage()), Error::Io(_)));
        assert_eq!(meta.building(), 0);
    }

    /// A file replaced since the open fails the reads waiting for a table as an outage does: none
    /// of them would find the bytes it needs.
    #[test]
    fn a_replaced_file_fails_the_reads_waiting_for_a_table() {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(1 << 20))];
        let meta = MetaCache::new(1 << 20);
        let limits = Limits::default();
        let builder = Tables::new(&blobs, &meta, SlideId(1), &limits);
        let asked = builder.parsed::<u64>(TABLE, |t| t.bytes(BlobId(0), 0..10).map(|_| (1, 8)));
        assert!(matches!(asked, Err(PlanError::Need(_))));
        let other = Tables::new(&blobs, &meta, SlideId(1), &limits);
        let w = waits(other.parsed::<u64>(TABLE, |_| panic!("being built")));

        let changed = StorageError::of(StorageClass::Changed, "s3://b/k");
        let mine = builder.fail_claims(changed.into());
        assert_eq!(meta.building(), 0, "the claim ended with the error");
        let theirs = crate::core::task::block_on(other.wait(w)).unwrap_err();
        for e in [&mine, &theirs] {
            assert_eq!(e.kind(), ErrorKind::Changed, "{e:?}");
        }
    }

    /// Every way a claim can be left resolves its waiters, who then claim the table again and
    /// build it: a build that panics, a read dropped between two rounds with its claim kept, a
    /// need loop whose future is dropped, and a read that waits itself. None is charged to the
    /// waiter.
    #[test]
    fn a_claim_left_any_way_lets_its_waiters_build() {
        use std::sync::atomic::AtomicBool;
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(1 << 20))];
        let meta = MetaCache::new(1 << 20);
        let limits = Limits::default();
        let b = BlobId(0);
        // waits for `w` on another thread while `leave` gives the claim up, then builds
        let after = |w: TableWait, t: &Tables<'_>, leave: &dyn Fn()| {
            std::thread::scope(|s| {
                let h = s.spawn(|| crate::core::task::block_on(t.wait(w)));
                leave();
                h.join().unwrap().unwrap();
            });
            assert_eq!(
                t.rounds(),
                0,
                "an abandoned build is not a round of its waiters"
            );
            let v = t.parsed::<u64>(TABLE, |_| Ok((5, 8))).ok().unwrap();
            assert_eq!(*v, 5);
        };
        // a build that panics
        {
            let entered = AtomicBool::new(false);
            let go = AtomicBool::new(false);
            let w_t = Tables::new(&blobs, &meta, SlideId(1), &limits);
            std::thread::scope(|s| {
                let h = s.spawn(|| {
                    let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
                    let _ = t.parsed::<u64>(TABLE, |_| -> std::result::Result<(u64, usize), _> {
                        entered.store(true, Ordering::SeqCst);
                        until(&go);
                        panic!("a parser bug")
                    });
                });
                until(&entered);
                let w = waits(w_t.parsed::<u64>(TABLE, |_| panic!("not yet")));
                after(w, &w_t, &|| {
                    go.store(true, Ordering::SeqCst);
                });
                assert!(h.join().is_err(), "the build panicked");
            });
        }
        // a read dropped between two rounds, its claim kept for the next one
        {
            let meta = MetaCache::new(1 << 20);
            let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
            let need = t.parsed::<u64>(TABLE, |t| t.bytes(b, 0..10).map(|_| (1, 8)));
            assert!(matches!(need, Err(PlanError::Need(_))));
            assert_eq!(meta.building(), 1, "kept between rounds");
            let other = Tables::new(&blobs, &meta, SlideId(1), &limits);
            let w = waits(other.parsed::<u64>(TABLE, |_| panic!("not yet")));
            let t = Mutex::new(Some(t));
            after(w, &other, &|| drop(lock(&t).take()));
        }
        // a need loop whose future is dropped half way
        {
            let meta = MetaCache::new(1 << 20);
            let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
            let mut fut = Box::pin(async {
                let _claims = t.need_loop();
                let _ = t.parsed::<u64>(TABLE, |t| t.bytes(b, 0..10).map(|_| (1, 8)));
                std::future::pending::<()>().await;
            });
            let waker = Waker::noop();
            assert!(
                fut.as_mut()
                    .poll(&mut Context::from_waker(waker))
                    .is_pending()
            );
            let other = Tables::new(&blobs, &meta, SlideId(1), &limits);
            let w = waits(other.parsed::<u64>(TABLE, |_| panic!("not yet")));
            let fut = Mutex::new(Some(fut));
            after(w, &other, &|| drop(lock(&fut).take()));
        }
        // two reads, each building one table and needing the other's: each gives its claim up
        // before it waits, so both end
        {
            let meta = MetaCache::new(1 << 20);
            let other_table = TableId { tag: 2, ..TABLE };
            let (x, y) = (
                Tables::new(&blobs, &meta, SlideId(1), &limits),
                Tables::new(&blobs, &meta, SlideId(1), &limits),
            );
            let half =
                |t: &Tables<'_>, id| t.parsed::<u64>(id, |t| t.bytes(b, 0..10).map(|_| (1, 8)));
            assert!(matches!(half(&x, TABLE), Err(PlanError::Need(_))));
            assert!(matches!(half(&y, other_table), Err(PlanError::Need(_))));
            let wx = waits(x.parsed::<u64>(other_table, |_| panic!("y builds it")));
            let wy = waits(y.parsed::<u64>(TABLE, |_| panic!("x builds it")));
            std::thread::scope(|s| {
                let hx = s.spawn(|| crate::core::task::block_on(x.wait(wx)));
                let hy = s.spawn(|| crate::core::task::block_on(y.wait(wy)));
                hx.join().unwrap().unwrap();
                hy.join().unwrap().unwrap();
            });
            assert_eq!(meta.building(), 0, "both gave up");
        }
        assert_eq!(meta.building(), 0);
    }

    /// A read that builds a table and waits for another one gives its
    /// claim up (7.3); the reads that waited for its table call again in a round not charged,
    /// however often that happens. The Aperio level tables did so under concurrent cold reads
    /// (`missing` of a level needs the finer one's): nine times for one read failed it as
    /// `PlanLoop` under the default `plan_rounds` (8).
    #[test]
    fn a_claim_given_up_to_wait_costs_its_waiters_no_round() {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(1 << 20))];
        let meta = MetaCache::new(1 << 20);
        let limits = Limits::default();
        let b = BlobId(0);
        let finer = TableId { tag: 2, ..TABLE };
        let waiter = Tables::new(&blobs, &meta, SlideId(1), &limits);
        for _ in 0..=limits.plan_rounds {
            // a read builds the finer table, its bytes fetched in its next round
            let deep = Tables::new(&blobs, &meta, SlideId(1), &limits);
            let need = deep.parsed::<u64>(finer, |t| t.bytes(b, 0..10).map(|_| (1, 8)));
            assert!(matches!(need, Err(PlanError::Need(_))));
            // another builds the table that needs it, and is told to wait
            let builder = Tables::new(&blobs, &meta, SlideId(1), &limits);
            let w_finer = waits(builder.parsed::<u64>(TABLE, |t| {
                t.parsed::<u64>(finer, |_| panic!("deep builds it"))
                    .map(|v| (*v, 8))
            }));
            // the waiter asks for that table while it is built
            let w = waits(waiter.parsed::<u64>(TABLE, |_| panic!("being built")));
            // the builder gives its claim up as it starts to wait
            let mut waits_finer = Box::pin(builder.wait(w_finer));
            assert!(
                waits_finer
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            crate::core::task::block_on(waiter.wait(w)).unwrap();
            assert_eq!(
                waiter.rounds(),
                0,
                "a claim given up to wait is not a round"
            );
            drop(waits_finer);
            drop(deep);
            assert_eq!(meta.building(), 0);
        }
        // the table was never built: the waiter builds it
        let v = waiter.parsed::<u64>(TABLE, |_| Ok((5, 8))).ok().unwrap();
        assert_eq!(*v, 5);
        assert_eq!(waiter.rounds(), 0);
    }

    /// A table whose build needs itself waits for its own claim: each such wait is a charged
    /// round, so the read ends at `plan_rounds`, not in a loop.
    #[test]
    fn a_table_whose_build_needs_itself_ends_at_plan_rounds() {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(1 << 20))];
        let meta = MetaCache::new(1 << 20);
        let limits = Limits::default();
        let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
        let mut waited = 0u64;
        let got = loop {
            let r = t.parsed::<u64>(TABLE, |t| {
                t.parsed::<u64>(TABLE, |_| Ok((1, 8))).map(|v| (*v, 8))
            });
            match r {
                Err(PlanError::Wait(w)) => match crate::core::task::block_on(t.wait(w)) {
                    Ok(()) => waited += 1,
                    Err(e) => break e,
                },
                other => panic!("{other:?}"),
            }
            assert!(waited <= limits.plan_rounds, "past plan_rounds");
        };
        assert!(
            matches!(&got, Error::Corrupt(c) if c.what == CorruptKind::PlanLoop),
            "{got:?}"
        );
        assert_eq!(waited, limits.plan_rounds);
        assert_eq!(meta.building(), 0);
    }

    /// Two reads whose tables need each other (a cycle no format has), met
    /// in lockstep. Read A builds X and asks Y; read B builds Y and asks X. Each is
    /// told to wait for the other's claim and gives its own up, so each is called again, not
    /// charged, and the next calls meet the same way. Nothing breaks the tie: only the
    /// backstop ends it. Past `16 × plan_rounds` uncharged calls each read is charged, and
    /// both end as `PlanLoop`.
    #[test]
    fn a_cycle_of_tables_across_reads_ends_past_the_uncharged_calls() {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(1 << 20))];
        let meta = MetaCache::new(1 << 20);
        let limits = Limits::default();
        let (x, y) = (TABLE, TableId { tag: 2, ..TABLE });
        let a = Tables::new(&blobs, &meta, SlideId(1), &limits);
        let b = Tables::new(&blobs, &meta, SlideId(1), &limits);
        let backstop = 16 * limits.plan_rounds;
        // twice the calls the backstop and the rounds allow: past that, the reads loop
        let cap = 2 * (backstop + limits.plan_rounds + 1);
        let mut calls = 0u64;
        let (ea, eb) = loop {
            calls += 1;
            assert!(
                calls <= cap,
                "{cap} calls, no round charged: the reads loop"
            );
            // A claims X; while A builds it, B claims Y, whose build asks X: B is told to
            // wait for A; then A's build asks Y: A is told to wait for B
            let mut wb = None;
            let wa = waits(a.parsed::<u64>(x, |t| {
                wb = Some(waits(b.parsed::<u64>(y, |t| {
                    t.parsed::<u64>(x, |_| panic!("A builds it"))
                        .map(|v| (*v, 8))
                })));
                t.parsed::<u64>(y, |_| panic!("B builds it"))
                    .map(|v| (*v, 8))
            }));
            // B gives Y up and waits for X; A gives X up and finds Y given up
            let mut b_waits = Box::pin(b.wait(wb.take().unwrap()));
            assert!(
                b_waits
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            let ra = crate::core::task::block_on(a.wait(wa));
            let rb = crate::core::task::block_on(b_waits);
            assert_eq!(meta.building(), 0);
            match (ra, rb) {
                (Ok(()), Ok(())) => {}
                (Err(ea), Err(eb)) => break (ea, eb),
                other => panic!("the reads left lockstep: {other:?}"),
            }
        };
        for e in [&ea, &eb] {
            assert!(
                matches!(e, Error::Corrupt(c) if c.what == CorruptKind::PlanLoop),
                "{e:?}"
            );
        }
        assert_eq!(calls, backstop + limits.plan_rounds + 1);
        assert_eq!(a.rounds(), limits.plan_rounds + 1);
        assert_eq!(b.rounds(), limits.plan_rounds + 1);
    }

    // adversarial sequences of scan pieces, judged as fetched

    fn round_tables<'a>(
        blobs: &'a [Arc<dyn Blob>],
        meta: &'a MetaCache,
        limits: &'a Limits,
        id: u64,
    ) -> Tables<'a> {
        Tables::new(blobs, meta, SlideId(u32::try_from(id).unwrap()), limits)
    }

    /// How a test's fit step cuts a scan piece: its index, its range and its missed range give
    /// the new end, `None` to drop it.
    type Cut<'c> = dyn Fn(usize, &Range<u64>, &Range<u64>) -> Option<u64> + 'c;

    /// One round: asks `pieces` (blob, missed, piece) through `scan_need`, cuts each scan piece
    /// to `cut(i, piece, missed)` in the fit step, holds what is fetched. Returns (free, fetched
    /// as (blob, range)).
    fn fit_and_hold_round(
        t: &Tables<'_>,
        pieces: &[(u32, Range<u64>, Range<u64>)],
        cut: &Cut<'_>,
    ) -> (bool, Vec<(BlobId, Range<u64>)>) {
        let mut ws: Vec<(BlobId, Range<u64>)> = Vec::new();
        for (b, m, p) in pieces {
            for w in wants(t.scan_need(BlobId(*b), m.clone(), p.clone())) {
                if !ws.contains(&w) {
                    ws.push(w);
                }
            }
        }
        let before = t.rounds();
        let scans = t
            .begin_round(&mut ws, |w, sc, _| {
                // None from cut: drop the piece
                let mut keep = Vec::new();
                for (i, ((_, r), s)) in w.iter_mut().zip(sc.iter()).enumerate() {
                    let m = s.clone().unwrap();
                    match cut(i, r, &m) {
                        Some(end) => {
                            r.end = end.max(m.end).max(r.start + 1).min(r.end);
                            keep.push(true);
                        }
                        None => keep.push(false),
                    }
                }
                if keep.contains(&true) {
                    let mut k = keep.iter();
                    w.retain(|_| *k.next().unwrap());
                    let mut k = keep.iter();
                    sc.retain(|_| *k.next().unwrap());
                }
            })
            .ok()
            .unwrap();
        let free = t.rounds() == before;
        for ((b, r), s) in ws.iter().zip(scans) {
            assert!(s.is_some());
            let len = usize::try_from(r.end - r.start).unwrap();
            t.hold(*b, r.clone(), Bytes::from(vec![0; len]))
                .ok()
                .unwrap();
        }
        (free, ws)
    }

    fn unbounded_rounds() -> Limits {
        Limits {
            plan_rounds: u64::MAX,
            tile_table_bytes: ByteSize::bytes(1 << 40),
            ..Limits::default()
        }
    }

    /// Sequence A, one round: pieces given in reverse start order that follow each other are
    /// free; a staircase of pieces ending at one byte is charged; a chain of half-overlaps
    /// fetches 300 for 200 moved, free.
    #[test]
    fn one_round_is_judged_in_start_order() {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(10_000))];
        let meta = MetaCache::new(1 << 30);
        let limits = unbounded_rounds();
        let keep = |_: usize, r: &Range<u64>, _: &Range<u64>| Some(r.end);
        let t = round_tables(&blobs, &meta, &limits, 1);
        let (free, _) = fit_and_hold_round(
            &t,
            &[
                (0, 200..300, 200..300),
                (0, 0..100, 0..100),
                (0, 100..200, 100..200),
            ],
            &keep,
        );
        assert!(free, "reverse order, consecutive: free");
        let t = round_tables(&blobs, &meta, &limits, 2);
        let stair: Vec<_> = (0..10u64).map(|i| (0, i..i + 1, i..100)).collect();
        assert!(
            !fit_and_hold_round(&t, &stair, &keep).0,
            "staircase: charged"
        );
        let t = round_tables(&blobs, &meta, &limits, 3);
        let (free, _) = fit_and_hold_round(
            &t,
            &[
                (0, 100..101, 100..200),
                (0, 0..1, 0..100),
                (0, 50..51, 50..150),
            ],
            &keep,
        );
        assert!(free, "half-overlap chain: free");
        // one byte more again than moved anywhere in the chain: charged
        let t = round_tables(&blobs, &meta, &limits, 4);
        let (free, _) = fit_and_hold_round(
            &t,
            &[
                (0, 0..1, 0..100),
                (0, 49..50, 49..150),
                (0, 100..101, 100..200),
            ],
            &keep,
        );
        assert!(!free, "51 again for 50 moved: charged");
    }

    /// Two pieces of one blob with the same start and different ends in one round: the
    /// second starts at the last start, so the round is charged on a new read, even though
    /// it would fetch 300 bytes for 200 moved.
    #[test]
    fn two_pieces_with_one_start_in_a_round_are_charged() {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(10_000))];
        let meta = MetaCache::new(1 << 30);
        let limits = unbounded_rounds();
        let keep = |_: usize, r: &Range<u64>, _: &Range<u64>| Some(r.end);
        let t = round_tables(&blobs, &meta, &limits, 1);
        let (free, got) = fit_and_hold_round(&t, &[(0, 0..1, 0..100), (0, 0..2, 0..200)], &keep);
        assert_eq!(got.len(), 2, "both pieces are fetched: {got:?}");
        assert!(!free, "same start twice: charged");
        assert_eq!(t.rounds(), 1);
    }

    /// Sequence B, a crawl: pieces asked 5,000 long, each missing two bytes one past the last,
    /// cut to the least (two bytes): each moves one byte and fetches one again, free; the free
    /// rounds fetch exactly twice what they move. Cut to three bytes: charged.
    #[test]
    fn a_crawl_of_free_rounds_is_bounded_in_bytes() {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(10_000))];
        let meta = MetaCache::new(1 << 30);
        let limits = unbounded_rounds();
        let t = round_tables(&blobs, &meta, &limits, 1);
        let least = |_: usize, r: &Range<u64>, m: &Range<u64>| Some(m.end.max(r.start + 1));
        let (mut free_bytes, mut free_rounds) = (0u64, 0u64);
        for k in 0..500u64 {
            let (free, got) = fit_and_hold_round(&t, &[(0, k..k + 2, k..k + 5000)], &least);
            if free {
                free_rounds += 1;
                free_bytes += got.iter().map(|(_, r)| r.end - r.start).sum::<u64>();
            }
        }
        assert_eq!(free_rounds, 500);
        assert_eq!(free_bytes, 1000);
        assert!(free_bytes <= 2 * 501);
        let t = round_tables(&blobs, &meta, &limits, 2);
        let three = |_: usize, r: &Range<u64>, _: &Range<u64>| Some(r.start + 3);
        fit_and_hold_round(&t, &[(0, 0..2, 0..5000)], &three);
        assert!(
            !fit_and_hold_round(&t, &[(0, 1..3, 1..5000)], &three).0,
            "2 again for 1 moved"
        );
    }

    /// Sequence C, mixed: two blobs judged on their own reach; a cut that drops a piece leaves
    /// the round judged on the pieces kept; a charged backward piece never lowers the reach.
    #[test]
    fn blobs_are_judged_alone_and_dropped_pieces_not_at_all() {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Far(10_000)), Arc::new(Far(10_000))];
        let meta = MetaCache::new(1 << 30);
        let limits = unbounded_rounds();
        let keep = |_: usize, r: &Range<u64>, _: &Range<u64>| Some(r.end);
        let t = round_tables(&blobs, &meta, &limits, 1);
        assert!(fit_and_hold_round(&t, &[(0, 0..1, 0..1000)], &keep).0);
        assert!(fit_and_hold_round(&t, &[(1, 0..1, 0..100), (0, 1000..1001, 1000..1100)], &keep).0);
        // piece 0 of blob 1 behind its reach would be charged; dropped, the round is free
        let drop_first = |i: usize, r: &Range<u64>, _: &Range<u64>| (i != 0).then_some(r.end);
        let (free, got) = fit_and_hold_round(
            &t,
            &[(1, 0..1, 0..50), (0, 1100..1101, 1100..1200)],
            &drop_first,
        );
        assert_eq!(got, vec![(BlobId(0), 1100..1200)]);
        assert!(free, "the dropped piece is not judged");
        // charged backward piece on blob 0, then a piece just past 1200 that refetches 1100..
        assert!(!fit_and_hold_round(&t, &[(0, 10..11, 10..20)], &keep).0);
        assert!(
            !fit_and_hold_round(&t, &[(0, 1150..1151, 1150..1240)], &keep).0,
            "50 again, 40 moved"
        );
    }

    /// Property: whatever the pieces and the cut, the free rounds of a read fetch at most twice
    /// each blob, each free round fetches at most twice what it moves per blob and moves every
    /// blob it touches.
    #[test]
    fn free_rounds_fetch_at_most_twice_each_blob() {
        let lens = [5000u64, 3000, 64];
        let blobs: Vec<Arc<dyn Blob>> = lens
            .iter()
            .map(|&l| Arc::new(Far(l)) as Arc<dyn Blob>)
            .collect();
        let meta = MetaCache::new(1 << 30);
        let limits = unbounded_rounds();
        let mut rng = Rng::new(0x005e_edf5);
        let mut free_total = 0u64;
        for trial in 0..400u64 {
            let t = round_tables(&blobs, &meta, &limits, 10 + trial);
            let mut reach = [0u64; 3];
            let mut free_bytes = [0u64; 3];
            for _ in 0..80 {
                let n = 1 + rng.below(5);
                let mut pieces = Vec::new();
                for _ in 0..n {
                    let b = usize::try_from(rng.below(3)).unwrap();
                    let len = lens[b];
                    let s = if rng.below(3) == 0 {
                        rng.below(len - 1)
                    } else {
                        reach[b].saturating_sub(rng.below(300)).min(len - 2)
                    };
                    let e = s + 1 + rng.below((len - s - 1).min(600) + 1).min(len - s - 1);
                    let ms = s + rng.below(e - s);
                    let me = ms + 1 + rng.below(e - ms);
                    pieces.push((u32::try_from(b).unwrap(), ms..me, s..e));
                }
                let cuts: Vec<(u64, u64)> =
                    (0..8).map(|_| (rng.below(6), rng.below(700))).collect();
                let cut = |i: usize, r: &Range<u64>, _: &Range<u64>| {
                    let (how, n) = cuts[i % cuts.len()];
                    match how {
                        0 => None,
                        1 | 2 => Some(r.start + n),
                        _ => Some(r.end),
                    }
                };
                let (free, got) = fit_and_hold_round(&t, &pieces, &cut);
                if free {
                    for b in 0..3 {
                        let mine: Vec<&Range<u64>> = got
                            .iter()
                            .filter(|(gb, _)| gb.0 as usize == b)
                            .map(|(_, r)| r)
                            .collect();
                        if mine.is_empty() {
                            continue;
                        }
                        let fetched: u64 = mine.iter().map(|r| r.end - r.start).sum();
                        let end = mine.iter().map(|r| r.end).max().unwrap();
                        assert!(end > reach[b], "trial {trial}: a free round moves blob {b}");
                        let moved = end - reach[b];
                        assert!(
                            fetched <= 2 * moved,
                            "trial {trial}: blob {b} fetched {fetched} for {moved} moved: {got:?}"
                        );
                        free_bytes[b] += fetched;
                        free_total += 1;
                    }
                }
                for (b, r) in &got {
                    let b = b.0 as usize;
                    reach[b] = reach[b].max(r.end);
                }
            }
            for b in 0..3 {
                assert!(
                    free_bytes[b] <= 2 * lens[b],
                    "trial {trial}: blob {b} free bytes {} of {}",
                    free_bytes[b],
                    lens[b]
                );
            }
        }
        assert!(
            free_total > 1000,
            "not vacuous: {free_total} free blob-rounds"
        );
    }

    // --- parsed tables shared with other engines ---

    /// A page between engines: what they gave, and how many times.
    #[derive(Default)]
    struct Page {
        given: Mutex<HashMap<String, Bytes>>,
        gives: AtomicU64,
    }

    impl SharedTables for Page {
        fn get(&self, key: &str) -> Option<Bytes> {
            lock(&self.given).get(key).cloned()
        }

        fn give(&self, key: &str, bytes: Bytes) {
            self.gives.fetch_add(1, Ordering::Relaxed);
            lock(&self.given).insert(key.to_string(), bytes);
        }
    }

    /// A memory blob at `place` (a binding's URL).
    struct Placed(crate::core::io::MemBlob, Option<&'static str>);

    impl Blob for Placed {
        fn len(&self) -> u64 {
            self.0.len()
        }

        fn version(&self) -> Option<Version> {
            self.0.version()
        }

        fn try_get(&self, range: Range<u64>) -> Option<Bytes> {
            self.0.try_get(range)
        }

        fn get<'a>(
            &'a self,
            ranges: &'a [Range<u64>],
            why: Access,
        ) -> BoxFut<'a, Result<Vec<Bytes>>> {
            self.0.get(ranges, why)
        }

        fn place(&self) -> Option<String> {
            self.1.map(String::from)
        }
    }

    /// A `u64` table shared through `page`, on a cache of its own (another engine), its blob at
    /// `place` with `version`; `build` gives `built`, and fails the test when `may_build` is
    /// false.
    fn shared_at(
        page: &Arc<Page>,
        place: Option<&'static str>,
        version: Option<Version>,
        built: u64,
        may_build: bool,
    ) -> u64 {
        let shared: Arc<dyn SharedTables> = page.clone();
        let meta = MetaCache::new(1 << 20).with_shared(Some(shared));
        let mut blob = crate::core::io::MemBlob::new(vec![0u8; 100]);
        if let Some(v) = version {
            blob = blob.with_version(v);
        }
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Placed(blob, place))];
        let limits = Limits::default();
        let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
        let got = t.parsed_shared::<u64>(
            TABLE,
            BlobId(0),
            "test-u64",
            // untrusted: exactly eight bytes, else built here
            |_, b| Some((u64::from_le_bytes(b.try_into().ok()?), 8)),
            |v| v.to_le_bytes().to_vec(),
            |_| {
                assert!(may_build, "built though another engine gave it");
                Ok((built, 8))
            },
        );
        *got.ok().unwrap()
    }

    /// [`shared_at`] at the place `http://h/a`.
    fn shared_u64(page: &Arc<Page>, version: Option<Version>, built: u64, may_build: bool) -> u64 {
        shared_at(page, Some("http://h/a"), version, built, may_build)
    }

    #[test]
    fn a_shared_table_is_built_once_and_used_by_other_engines() {
        let page = Arc::new(Page::default());
        let v = Some(Version::Object {
            etag: Arc::from("\"e\""),
            len: 100,
        });
        assert_eq!(shared_u64(&page, v.clone(), 7, true), 7);
        assert_eq!(page.gives.load(Ordering::Relaxed), 1);
        // another engine of the page: the table is not built again
        assert_eq!(shared_u64(&page, v.clone(), 9, false), 7);
        assert_eq!(page.gives.load(Ordering::Relaxed), 1);
        // another version of the file: a table of its own
        let other = Some(Version::Object {
            etag: Arc::from("\"f\""),
            len: 100,
        });
        assert_eq!(shared_u64(&page, other, 9, true), 9);
        assert_eq!(page.gives.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn shared_bytes_that_do_not_decode_are_built_here() {
        let page = Arc::new(Page::default());
        let v = Some(Version::Object {
            etag: Arc::from("\"e\""),
            len: 100,
        });
        assert_eq!(shared_u64(&page, v.clone(), 7, true), 7);
        for k in lock(&page.given).values_mut() {
            *k = Bytes::from_static(b"short");
        }
        assert_eq!(shared_u64(&page, v, 9, true), 9);
    }

    /// Same entity tag and length at another URL (an nginx tag is mtime and size): another file,
    /// another table.
    #[test]
    fn a_blob_at_another_place_shares_nothing_with_it() {
        let page = Arc::new(Page::default());
        let v = Some(Version::Object {
            etag: Arc::from("\"5f3a-64\""),
            len: 100,
        });
        assert_eq!(shared_at(&page, Some("http://h/a"), v.clone(), 7, true), 7);
        assert_eq!(shared_at(&page, Some("http://h/b"), v.clone(), 9, true), 9);
        assert_eq!(shared_at(&page, Some("http://h/a"), v.clone(), 1, false), 7);
        // no place: nothing asked or given
        assert_eq!(shared_at(&page, None, v, 5, true), 5);
        assert_eq!(page.gives.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_blob_without_a_version_shares_nothing() {
        let page = Arc::new(Page::default());
        assert_eq!(shared_u64(&page, None, 7, true), 7);
        assert_eq!(shared_u64(&page, None, 9, true), 9);
        assert_eq!(page.gives.load(Ordering::Relaxed), 0);
        assert!(lock(&page.given).is_empty());
    }
}
