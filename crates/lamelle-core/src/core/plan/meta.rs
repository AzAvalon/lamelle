//! The metadata cache of a core: the bytes and the parsed tables of its slides, and the claims of the
//! tables being built.

use super::tables::{Kept, TableId};
use crate::core::{chunk::SlideId, error::Error, source::BlobId, sync::lock};
use bytes::Bytes;
use std::{
    any::{Any, TypeId},
    collections::{BTreeMap, HashMap},
    future::Future,
    hash::{Hash, Hasher},
    ops::Range,
    pin::Pin as Pinned,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};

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
    pub(super) shared: Option<Arc<dyn SharedTables>>,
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
pub(super) enum TableOutcome {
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
pub(super) struct TableClaim<'a> {
    cache: &'a MetaCache,
    pub(super) key: MetaKey,
    slot: Arc<TableSlot>,
    open: bool,
}

/// The wait for a parsed table another read builds.
pub(super) struct TableWaiter {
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

pub(super) enum MetaVal {
    Bytes(Bytes),
    Parsed(Arc<dyn Any + Send + Sync>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MetaKey {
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
    pub(super) fn claim_table(&self, key: MetaKey) -> Claimed<'_> {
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
    pub fn stats(&self) -> crate::core::cache::CacheStats {
        let inner = lock(&self.inner);
        crate::core::cache::CacheStats {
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
    pub(super) fn slide_bytes_and(&self, slide: SlideId, kept: &mut Kept) -> u64 {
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
    pub(super) fn holds_now(&self, key: MetaKey, value: &Arc<dyn Any + Send + Sync>) -> bool {
        holds(&lock(&self.inner), key, value)
    }

    pub(super) fn get_bytes(
        &self,
        slide: SlideId,
        blob: BlobId,
        range: &Range<u64>,
    ) -> Option<Bytes> {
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

    pub(super) fn get_parsed<T: Send + Sync + 'static>(
        &self,
        slide: SlideId,
        id: TableId,
    ) -> Option<Arc<T>> {
        self.get_any(parsed_key::<T>(slide, id))?
            .downcast::<T>()
            .ok()
    }

    /// Keeps `value`; whether it is kept (an entry larger than the whole budget is not).
    pub(super) fn insert(&self, key: MetaKey, slide: SlideId, weight: u64, value: MetaVal) -> bool {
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
pub(super) fn parsed_key<T: 'static>(slide: SlideId, id: TableId) -> MetaKey {
    MetaKey::Parsed {
        slide,
        image: id.image,
        level: id.level,
        tag: id.tag,
        ty: TypeId::of::<T>(),
    }
}

/// What a claim on a parsed table gives.
pub(super) enum Claimed<'a> {
    /// Nobody builds the table: the caller does, and publishes it.
    Mine(TableClaim<'a>),
    /// Another read builds it.
    Theirs(TableWaiter),
    /// It was kept meanwhile.
    Kept(Arc<dyn Any + Send + Sync>),
}

impl TableClaim<'_> {
    /// Ends the claim with the table built: its waiters get it.
    pub(super) fn publish(mut self, value: Arc<dyn Any + Send + Sync>, weight: u64) {
        self.resolve(|_| TableOutcome::Ready(value, weight));
    }

    /// Ends the claim unbuilt because its read waits for another table: its waiters call again
    /// and one of them claims it, in a round not charged.
    pub(super) fn give_way(mut self) {
        self.resolve(|_| TableOutcome::Yielded);
    }

    /// Ends the claim with the build's error `e`: the waiters get it shared, and so does the
    /// caller then ([`Error::Shared`], same kind and message); with no waiter the caller gets
    /// `e` as it is.
    pub(super) fn fail(mut self, e: Error) -> Error {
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
    pub(super) fn resolve(&mut self, outcome: impl FnOnce(bool) -> TableOutcome) {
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
