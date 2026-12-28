//! A read's view of the lazily loaded tables of its slide.

use super::meta::{
    Claimed, MetaCache, MetaKey, MetaVal, TableClaim, TableOutcome, TableWaiter, parsed_key,
};
use crate::core::{
    chunk::SlideId,
    cursor::{saturating_usize, wide},
    error::{CorruptKind, Error, Limit, Result, corrupt},
    io::{Blob, Version, within},
    limits::Limits,
    source::BlobId,
    sync::lock,
};
use bytes::Bytes;
use smallvec::SmallVec;
use std::{
    any::Any,
    fmt,
    hash::Hash,
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

/// [`plan`](super::plan) or `locate` could not finish. `Need` names table bytes; the executor
/// fetches them and calls again. `Wait`: another read builds a table this one needs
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
    /// The rounds charged before the band being made ([`Tables::begin_band`]).
    before_band: AtomicU64,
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
pub(super) struct Kept {
    pub(super) tables: Vec<KeptTable>,
    /// The weight of the tables of `tables` the metadata cache did not hold when last looked
    /// at: never kept, its own, or evicted since.
    pub(super) absent: u64,
    /// The cache's evictions when `absent` was last made right: it is looked at again when
    /// they moved.
    pub(super) seen: Option<u64>,
}

pub(super) struct KeptTable {
    pub(super) key: MetaKey,
    pub(super) value: Arc<dyn Any + Send + Sync>,
    pub(super) weight: u64,
    /// In the metadata cache when last looked at.
    pub(super) cached: bool,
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
            before_band: AtomicU64::new(0),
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

    /// Starts a band of the read: it may be charged [`Limits::plan_rounds`] rounds of its own.
    /// Each band locates its own chunks, so a large read takes rounds by its number of bands. That
    /// number comes from the window, not from what the tables say: tables without an end still end
    /// the band that reads them. The bytes of the tables are counted for the whole read.
    pub(crate) fn begin_band(&self) {
        self.before_band.store(self.rounds(), Ordering::Relaxed);
    }

    /// Charges one need round. Past [`Limits::plan_rounds`] in one band, the read is corrupt.
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] of kind [`CorruptKind::PlanLoop`].
    pub fn charge_round(&self) -> std::result::Result<(), PlanError> {
        let n = self
            .rounds
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        let of_band = n.saturating_sub(self.before_band.load(Ordering::Relaxed));
        if of_band > self.limits.plan_rounds {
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
    /// Without such a connection the table is asked of `blob` and kept with it
    /// ([`Blob::kept_table`](super::io::Blob::kept_table)), for its next opens: a disk's bytes, as
    /// untrusted as another engine's.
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
        encode: impl Fn(&T) -> Vec<u8>,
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
            let blob = t.blob(blob)?;
            let kept = format!("{name} {}/{}/{}", id.image, id.level, id.tag);
            let bytes = match &shared {
                Some((s, key)) => s.get(key),
                None => blob.kept_table(&kept),
            };
            if let Some(bytes) = bytes
                && let Some(v) = decode(t, &bytes)
            {
                return Ok(v);
            }
            let (value, weight) = build(t)?;
            let table = || Bytes::from(encode(&value));
            match &shared {
                Some((s, key)) => s.give(key, table()),
                None => blob.keep_table(&kept, &table),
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

    /// [`Limits::plan_rounds`] less the rounds of all the bands of this read so far. Not the limit,
    /// which each band has for itself: a scan reads the rest of its file in about as many pieces.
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

#[cfg(test)]
mod tests {
    use super::{super::meta::SharedTables, *};
    use crate::core::{
        error::{ErrorKind, StorageClass, StorageError},
        io::{Access, BoxFut},
        size::ByteSize,
        test_rng::Rng,
    };
    use std::{
        collections::HashMap,
        task::{Context, Poll, Waker},
    };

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

    /// Without another engine to share with, nor a disk to keep it on, a table is not encoded.
    #[test]
    fn a_table_nothing_keeps_is_not_encoded() {
        let meta = MetaCache::new(1 << 20);
        let blobs: Vec<Arc<dyn Blob>> =
            vec![Arc::new(crate::core::io::MemBlob::new(vec![0u8; 100]))];
        let limits = Limits::default();
        let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
        let got = t.parsed_shared::<u64>(
            TABLE,
            BlobId(0),
            "test-u64",
            |_, _| panic!("decoded, though nothing gave it"),
            |_| panic!("encoded, though nothing keeps it"),
            |_| Ok((7, 8)),
        );
        assert_eq!(*got.ok().unwrap(), 7);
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
