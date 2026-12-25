//! Prepares the windows a scan reads next: tells the slide's predictor what each read found, and
//! runs what it announces through the read path, on the engine's lanes.

use std::{
    collections::{HashMap, HashSet},
    future::poll_fn,
    panic::AssertUnwindSafe,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Poll, Waker},
};

use futures_util::FutureExt;

#[allow(
    unused_imports,
    reason = "native or browser says it; the other file is empty"
)]
use super::{
    browser::*, extra::SlideState, level::level_extent, native::*, paint::format_of, read::ReadJob,
    window::prepare_window,
};
use crate::core::{
    ahead::{
        depth::{Found, Loss},
        ledger::Room,
        predictor::{Predictor, Read, Run},
    },
    chunk::ChunkKey,
    error::{Error, Result},
    io::ToFetch,
    owner::Core,
    source::CacheClass,
    sync::lock,
    telemetry::Stamp,
    tuning::RegionDecode,
};

/// The windows prepared and not read yet hold this share of the chunk cache, for all the slides that
/// are being read.
const CACHE_SHARE: u64 = 4;

/// Reads the mean time lost is taken over.
const LATELY: u64 = 64;
/// Reads in a row that find all their chunks in the cache before the next ones like them are not
/// followed: far more than a scan makes over one row of large tiles.
const ALL_CACHED: u64 = 4096;
/// Reads after the readers take most of the cores before what was under way is ended: enough for
/// their average loss to settle ([`LATELY`]).
const JUDGED: u64 = 4 * LATELY;

/// Reads of a slide in a store that need none of its bytes before it is taken to have them all on this
/// machine: one request serves the small tiles of more than a thousand.
const NEEDED: u64 = 2048;

/// Bytes of a local file held ahead of its reads at most, unless more is asked for.
const LOCAL_ROOM: u64 = 32 << 20;

/// Times the slides of an engine ask for a part of its budget before one that did not ask meanwhile
/// loses its own.
const IDLE: u64 = 4096;

/// The same before its tiles do not count any more for the others, which decode ahead in its place:
/// they are the oldest of the cache, and leave it first. Each of the others asks [`ROUNDS`] times
/// meanwhile at least: slides read at once, however many, all count.
const LATE: u64 = 256;
const ROUNDS: u64 = 4;

/// Slides looked at for those two at each ask, about: every read asks, and there may be hundreds of
/// slides.
const LOOKED_AT: u64 = 8;

/// What the slides of an engine hold ahead of their reads.
#[derive(Debug)]
pub struct AheadBudget {
    shares: Mutex<Shares>,
    /// The most bytes fetched and not read yet: those of slides in stores, read from the disk cache
    /// or not, and those of local files.
    stores: u64,
    local: u64,
    /// The requests in flight to one back-end at most.
    slots: usize,
}

#[derive(Debug, Default)]
struct Shares {
    /// Counts the times a slide asked.
    now: u64,
    next: u64,
    of: HashMap<u64, Share>,
    /// What they hold together: kept up to date rather than added up.
    sums: Sums,
    /// When all of them are looked at next ([`Shares::sweep`]).
    sweep_at: u64,
}

/// What the slides of an engine hold together.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Sums {
    /// Bytes fetched from stores, and from this machine.
    stores: u64,
    local: u64,
    /// The slides read lately, and the bytes they hold decoded.
    slides: u64,
    decoded: u64,
}

impl Sums {
    fn add(&mut self, share: &Share) {
        let fetched = if share.local {
            &mut self.local
        } else {
            &mut self.stores
        };
        *fetched = fetched.saturating_add(share.fetched);
        if share.is_read {
            self.slides += 1;
            self.decoded = self.decoded.saturating_add(share.decoded);
        }
    }

    fn remove(&mut self, share: &Share) {
        let fetched = if share.local {
            &mut self.local
        } else {
            &mut self.stores
        };
        *fetched = fetched.saturating_sub(share.fetched);
        if share.is_read {
            self.slides = self.slides.saturating_sub(1);
            self.decoded = self.decoded.saturating_sub(share.decoded);
        }
    }
}

/// What the other slides of the engine hold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Others {
    /// Bytes fetched from where the slide is: on this machine, or in stores.
    fetched: u64,
    /// The slides read lately, and the bytes they hold decoded.
    slides: u64,
    decoded: u64,
}

/// What one slide holds.
#[derive(Debug, Default)]
struct Share {
    /// It is on this machine.
    local: bool,
    /// Bytes fetched and not read yet.
    fetched: u64,
    /// Bytes of the tiles decoded for windows not read yet, or being decoded.
    decoded: u64,
    /// When it last asked.
    at: u64,
    /// That was lately.
    is_read: bool,
    /// The runs that hold them.
    runs: Vec<Weak<Going>>,
}

impl AheadBudget {
    /// At most `stores` bytes of stores, on `slots` requests in flight, and `readahead` bytes of local
    /// files, 32 MiB at least.
    #[must_use]
    pub fn new(stores: u64, readahead: u64, slots: usize) -> Arc<AheadBudget> {
        Arc::new(AheadBudget {
            shares: Mutex::default(),
            stores,
            local: readahead.max(LOCAL_ROOM),
            slots,
        })
    }

    /// The requests in flight to one back-end at most.
    pub(crate) fn slots(&self) -> usize {
        self.slots
    }
}

impl Shares {
    /// What the slides but `slide`, which asks now and is on this machine (`local`) or in a store,
    /// hold.
    fn others(&mut self, slide: u64, local: bool) -> Others {
        self.now = self.now.saturating_add(1);
        if self.now >= self.sweep_at {
            self.sweep(slide);
            self.sweep_at = self.now.saturating_add((self.slides() / LOOKED_AT).max(1));
        }
        let mut others = self.sums;
        if let Some(own) = self.of.get(&slide) {
            others.remove(own);
        }
        Others {
            fetched: if local { others.local } else { others.stores },
            slides: others.slides,
            decoded: others.decoded,
        }
    }

    /// Looks at the slides but `slide` for those that did not ask for a while. The runs of a slide that
    /// nobody reads any more stop, and it holds nothing. The tiles of one that is late do not count.
    fn sweep(&mut self, slide: u64) {
        let now = self.now;
        self.of.retain(|id, share| {
            let is_kept = *id == slide || now.saturating_sub(share.at) < IDLE;
            if !is_kept {
                for run in share.runs.iter().filter_map(Weak::upgrade) {
                    run.end();
                }
                self.sums.remove(share);
            }
            is_kept
        });
        let late = LATE.max(self.slides().saturating_mul(ROUNDS));
        for (id, share) in &mut self.of {
            let is_read = now.saturating_sub(share.at) < late;
            if *id != slide && share.is_read != is_read {
                self.sums.remove(share);
                share.is_read = is_read;
                self.sums.add(share);
            }
        }
    }

    fn slides(&self) -> u64 {
        u64::try_from(self.of.len()).unwrap_or(u64::MAX)
    }

    /// Slide `slide`, which asks now, holds `fetched` and `decoded` bytes from now on.
    fn hold(&mut self, slide: u64, local: bool, fetched: u64, decoded: u64) -> &mut Share {
        let share = self.of.entry(slide).or_default();
        self.sums.remove(share);
        share.local = local;
        share.fetched = fetched;
        share.decoded = decoded;
        share.at = self.now;
        share.is_read = true;
        self.sums.add(share);
        share
    }

    /// Slide `slide` is closed.
    fn forget(&mut self, slide: u64) {
        if let Some(share) = self.of.remove(&slide) {
            self.sums.remove(&share);
        }
    }
}

/// What a run asks for: stored bytes, the pixels stored in them, and the bytes it leaves decoded.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Asked {
    pub(super) bytes: u64,
    pub(super) pixels: u64,
    pub(super) decoded: u64,
}

/// What a run waits for. Opened once.
#[derive(Debug, Default)]
pub(super) struct Gate(Mutex<(bool, Option<Waker>)>);

impl Gate {
    pub(super) fn open(&self) {
        let waker = {
            let mut gate = lock(&self.0);
            gate.0 = true;
            gate.1.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    pub(super) async fn opened(&self) {
        poll_fn(|cx| {
            let mut gate = lock(&self.0);
            if gate.0 {
                return Poll::Ready(());
            }
            gate.1 = Some(cx.waker().clone());
            Poll::Pending
        })
        .await;
    }
}

/// A run under way.
#[derive(Debug)]
pub(super) struct Going {
    pub(super) id: u64,
    pub(super) stop: AtomicBool,
    /// Its bytes may be fetched.
    pub(super) admitted: Gate,
    /// The reads are close enough for it to be decoded.
    pub(super) near: Gate,
    /// The slide was closed: nobody reads the bytes it waits for.
    pub(super) closed: Gate,
}

impl Going {
    pub(super) fn new(id: u64) -> Arc<Going> {
        Arc::new(Going {
            id,
            stop: AtomicBool::new(false),
            admitted: Gate::default(),
            near: Gate::default(),
            closed: Gate::default(),
        })
    }

    fn end(&self) {
        self.stop.store(true, Ordering::Release);
        self.admitted.open();
        self.near.open();
    }
}

/// The scans of one slide's readers.
#[derive(Default)]
pub struct Ahead {
    /// Bytes asked for and held ahead of the reads at most, without those of the disk cache; 0 when
    /// nothing is prepared.
    room: u64,
    /// The slide is on this machine.
    local: bool,
    /// What the slides of the engine hold together, and the number of this one there; `None` for a
    /// slide that prepares nothing.
    budget: Option<(Arc<AheadBudget>, u64)>,
    state: Mutex<State>,
    /// Nanoseconds reads lost since the last one was followed ([`Losses`]).
    lost: AtomicU64,
    /// How many of them lost some.
    waits: AtomicU64,
    /// The reads of the slide in progress.
    reading: AtomicUsize,
    /// The reads of the whole engine in progress lately, at most: with fewer than its threads, a core
    /// is idle.
    of_engine: AtomicUsize,
    /// Reads until a slide in a store is taken not to need it any more. [`NEEDED`] again each time a
    /// read waits for the store, or a run has bytes to fetch there.
    needs_store: AtomicU64,
    /// [`Ahead::leads`].
    leads: AtomicBool,
    /// [`Ahead::is_far`].
    far: AtomicBool,
    /// Reads until those of a slide on this machine have an idle core again ([`Ahead::note_cores`]).
    crowded: AtomicU64,
    /// The last [`ALL_CACHED`] reads found their chunks in the cache, and nothing is ahead of them: one
    /// more says nothing, and costs less when it is not followed.
    quiet: AtomicBool,
    /// Held while a run is priced and its requests are recorded.
    asking: Mutex<()>,
    /// The chunks the runs under way are bringing: no other run asks for their bytes.
    coming: Mutex<HashSet<ChunkKey>>,
}

/// Chunks one run brings, until it ends.
pub(super) struct Coming<'a> {
    of: &'a Ahead,
    keys: HashSet<ChunkKey>,
}

impl Coming<'_> {
    /// Whether this run brings the chunk; not when another one does.
    pub(super) fn takes(&mut self, key: ChunkKey) -> bool {
        let takes = lock(&self.of.coming).insert(key);
        if takes {
            self.keys.insert(key);
        }
        takes
    }

    pub(super) fn has(&self, key: &ChunkKey) -> bool {
        self.keys.contains(key)
    }
}

impl Drop for Coming<'_> {
    fn drop(&mut self) {
        let mut coming = lock(&self.of.coming);
        for key in &self.keys {
            coming.remove(key);
        }
    }
}

/// A read of a slide in progress, until it is dropped.
pub(super) struct Reading<'a>(&'a AtomicUsize);

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The most reads in progress at once over the last ones.
#[derive(Debug, Default)]
struct Most {
    lately: usize,
    /// Since `lately` was last set.
    peak: usize,
}

impl Most {
    /// Read number `reads` comes while `open` are in progress. One at least, itself.
    fn note(&mut self, open: usize, reads: u64) -> usize {
        self.peak = self.peak.max(open).max(1);
        if reads.is_multiple_of(LATELY) || self.lately < self.peak {
            self.lately = std::mem::take(&mut self.peak);
        }
        self.lately
    }
}

#[derive(Default)]
struct State {
    predictor: Predictor,
    /// Nobody reads the slide any more: nothing is started.
    closed: bool,
    /// As they were when this one last asked.
    others: Others,
    /// Averages: what a read loses, and the time from one read to the next.
    lost: u64,
    /// The reads that lost something lately, in 1,024ths ([`Loss::waits`]).
    waits: u64,
    every: u64,
    last: Option<Stamp>,
    reads: u64,
    /// Those in a row that found all their chunks in the cache.
    cached: u64,
    /// The read at which the scans are judged again ([`State::judge`]).
    judged_at: Option<u64>,
    /// The reads in progress in the engine, and those of this slide.
    of_engine: Most,
    of_slide: Most,
    /// The runs under way.
    going: HashMap<u64, Arc<Going>>,
    /// The budget knows them all ([`Share::runs`]): there may be hundreds, and every read asks it.
    are_shared: bool,
    /// Averages of what is prepared: the stored bytes of 1,024 pixels, and the time they take.
    stored: u64,
    arrival: u64,
}

impl State {
    fn start(&mut self, run: &Arc<Going>) {
        self.going.insert(run.id, Arc::clone(run));
        self.are_shared = false;
    }

    /// The readers have taken the cores that prepared their scans, or the slide does not need its store
    /// any more, whose replies told how far to prepare: the scans are judged again, from what their
    /// reads lose now. What is under way goes on meanwhile. Readers that left and came back
    /// start it over: what was lost while a core was idle says nothing of them.
    fn judge_again(&mut self) {
        self.predictor.forget_distance();
        (self.lost, self.waits) = (0, 0);
        self.judged_at = Some(self.reads.wrapping_add(JUDGED));
    }

    /// The reads made since say it: with nothing kept ahead of any scan, what is still under way only
    /// slows them down. It ends, but for the chunks that reads wait for.
    fn judge(&mut self) {
        if self.judged_at != Some(self.reads) {
            return;
        }
        self.judged_at = None;
        if self.predictor.keeps_ahead() {
            return;
        }
        for run in self.going.values() {
            run.end();
        }
        self.predictor.take_back(self.going.keys().copied());
    }

    /// Bytes of tiles this slide may hold decoded ahead of its reads: an equal part, once the others
    /// have come down to theirs.
    fn decoded_room(&self, core: &Core) -> u64 {
        let all = core.cache(CacheClass::Chunks).budget() / CACHE_SHARE;
        let equal = all / self.others.slides.saturating_add(1);
        all.saturating_sub(self.others.decoded).min(equal)
    }

    /// Tells the runs what the ledger decided of them.
    fn tell(&mut self) {
        let changes = self.predictor.take_changes();
        for id in &changes.done {
            if let Some(going) = self.going.remove(id) {
                going.end();
            }
        }
        for going in changes.admitted.iter().filter_map(|id| self.going.get(id)) {
            going.admitted.open();
        }
        for going in changes.near.iter().filter_map(|id| self.going.get(id)) {
            going.near.open();
        }
    }
}

impl Drop for Ahead {
    fn drop(&mut self) {
        if let Some((budget, slide)) = &self.budget {
            lock(&budget.shares).forget(*slide);
        }
    }
}

impl Ahead {
    /// For a slide in a store, with at most `room` bytes held ahead of its reads, and those of all
    /// the slides within `budget`.
    #[must_use]
    pub fn in_store(core: &Core, room: u64, budget: &Arc<AheadBudget>) -> Ahead {
        Ahead::of(core, room, budget)
    }

    /// For a slide on this machine, within `budget` too. With one thread, a local file has nothing to
    /// wait for but the decodes of that thread.
    #[must_use]
    pub fn local(core: &Core, budget: &Arc<AheadBudget>) -> Ahead {
        if core.pool().threads() < 2 {
            return Ahead::default();
        }
        let room = budget.local;
        let mut ahead = Ahead::of(core, room, budget);
        ahead.local = true;
        // bytes read from this machine for nothing are not billed: with more room, more guesses
        if room > LOCAL_ROOM {
            let state = ahead.state.get_mut();
            let state = state.unwrap_or_else(std::sync::PoisonError::into_inner);
            state.predictor.ledger.may_guess(room / 4);
        }
        ahead
    }

    fn of(core: &Core, room: u64, budget: &Arc<AheadBudget>) -> Ahead {
        let mut ahead = Ahead::default();
        let tuning = core.tuning();
        // a window prepared ahead is decoded whole
        if PREPARES && tuning.look_ahead && tuning.region_decode != RegionDecode::Always {
            ahead.room = room;
            let slide = {
                let mut shares = lock(&budget.shares);
                shares.next = shares.next.saturating_add(1);
                shares.next
            };
            ahead.budget = Some((Arc::clone(budget), slide));
        }
        ahead
    }

    /// Counts a read of the slide while the guard lives.
    #[must_use = "dropping the guard ends the read"]
    pub(super) fn begin_read(&self) -> Reading<'_> {
        self.reading.fetch_add(1, Ordering::Relaxed);
        Reading(&self.reading)
    }

    pub(super) fn coming(&self) -> Coming<'_> {
        Coming {
            of: self,
            keys: HashSet::new(),
        }
    }

    /// The scans of this slide have their windows prepared.
    pub(super) fn prepares(&self) -> bool {
        self.room > 0
    }

    /// Windows are being prepared: they bring what the scans read next, which the slide's files are
    /// told ([`Advice::Led`](crate::core::io::Advice::Led)).
    pub(super) fn leads(&self) -> bool {
        self.leads.load(Ordering::Relaxed)
    }

    /// So many windows are that the slide's files need not read ahead as well: they would bring
    /// more than the scan reads.
    pub(super) fn is_far(&self) -> bool {
        self.far.load(Ordering::Relaxed)
    }

    /// Notes whether the readers of a slide on this machine leave a third of the cores, now and for the
    /// last [`LATELY`] reads. A tile decoded on another core costs a third more: with fewer cores left
    /// than that, there is only something to win when the readers wait, most often for a tile that one
    /// of them decodes ([`Losses`]). Returns whether they have just stopped leaving them.
    fn note_cores(&self, core: &Core) -> bool {
        let crowded = self.crowded.load(Ordering::Relaxed);
        let now = if core.pool().open() * 3 > core.pool().threads() * 2 {
            LATELY
        } else {
            crowded.saturating_sub(1)
        };
        if now != crowded {
            self.crowded.store(now, Ordering::Relaxed);
        }
        crowded == 0 && now > 0
    }

    /// A read that does not wait could still go faster: a core has nothing to do.
    fn has_idle_core(&self, core: &Core) -> bool {
        self.of_engine.load(Ordering::Relaxed) < core.pool().threads() && !self.is_crowded()
    }

    /// A read waited for the store, or a run has bytes to fetch there.
    fn note_needed(&self) {
        self.needs_store.store(NEEDED, Ordering::Relaxed);
    }

    /// One more read. Whether it is the one after which the slide does not need its store any more.
    fn note_store(&self) -> bool {
        let order = Ordering::Relaxed;
        let left = self.needs_store.load(order);
        if left == 0 {
            return false;
        }
        // one that needs the store meanwhile starts the count over
        let counted = self
            .needs_store
            .compare_exchange(left, left - 1, order, order);
        left == 1 && counted.is_ok()
    }

    fn is_crowded(&self) -> bool {
        self.crowded.load(Ordering::Relaxed) > 0
    }

    /// Whether `reads` in progress in the engine leave request slots for a slide in a store to prepare
    /// more: a quarter of them. With fewer the requests wait for one another, and a scan is as fast as
    /// its requests are few: what is prepared adds some, and keeps the files from reading ahead by
    /// themselves in larger ones.
    fn leaves_slots(&self, reads: usize) -> bool {
        let slots = self.budget.as_ref().map_or(0, |(budget, _)| budget.slots);
        self.local || reads.saturating_mul(4) <= slots.saturating_mul(3)
    }

    /// Nobody reads the slide any more: nothing more is prepared. The bytes a run has asked for are
    /// given up, unless a read waits for them too.
    pub(crate) fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        for run in state.going.values() {
            run.end();
            run.closed.open();
        }
    }

    /// Held while a run is priced and its requests are recorded: two runs that need the same bytes
    /// would both pay for them.
    pub(super) fn asking(&self) -> MutexGuard<'_, ()> {
        lock(&self.asking)
    }

    /// Whether run `run` may fetch what it needs now. If not, it asks again once [`Going::admitted`]
    /// opens.
    ///
    /// # Errors
    ///
    /// It never may: it asks the store for more than the slide may ever hold, or needs more with what
    /// is on disk than all of them may ([`Room`]). Waiting, it would hold back those behind it.
    pub(super) fn may_fetch(
        &self,
        core: &Core,
        run: u64,
        need: ToFetch,
        asked: Asked,
    ) -> Result<bool> {
        if self.budget.is_none() {
            return Ok(true);
        }
        let mut state = lock(&self.state);
        if state.predictor.ledger.decodes(run, asked.decoded) && asked.bytes > 0 {
            let one = asked.bytes.saturating_mul(1024) / asked.pixels.max(1);
            state.stored = averaged(state.stored, one);
        }
        if need.bytes > self.room || need.in_memory() > self.shared_room() {
            return Err(Error::Cancelled);
        }
        if need.bytes > 0 && !self.local {
            self.note_needed();
        }
        let may = self.within_budget(&mut state, |state, room| {
            let decoded = state.decoded_room(core);
            state.predictor.ledger.bring_near(decoded);
            state.predictor.ledger.may_fetch(run, need, room)
        });
        state.tell();
        Ok(may)
    }

    /// The most bytes that the slides of the engine hold ahead of their reads together.
    fn shared_room(&self) -> u64 {
        let budget = self.budget.as_ref();
        budget.map_or(
            0,
            |(all, _)| if self.local { all.local } else { all.stores },
        )
    }

    /// Runs `ask`, which may change what the slide holds, with the bytes it may have fetched now.
    fn within_budget<T>(&self, state: &mut State, ask: impl FnOnce(&mut State, Room) -> T) -> T {
        let Some((budget, slide)) = &self.budget else {
            return ask(
                state,
                Room {
                    own: self.room,
                    shared: self.room,
                },
            );
        };
        let mut shares = lock(&budget.shares);
        state.others = shares.others(*slide, self.local);
        let room = Room {
            own: self.room,
            shared: self.shared_room().saturating_sub(state.others.fetched),
        };
        let got = ask(state, room);
        let ledger = &state.predictor.ledger;
        let share = shares.hold(*slide, self.local, ledger.held(), ledger.decoded());
        // a slide that was not read for long was forgotten
        if !state.are_shared || share.runs.is_empty() {
            state.are_shared = true;
            share.runs.clear();
            share.runs.extend(state.going.values().map(Arc::downgrade));
        }
        got
    }

    /// The next read counts as one that lost much time, so that its scan is prepared whatever the
    /// machine.
    #[cfg(test)]
    pub(crate) fn lose(&self) {
        self.lost.store(1 << 40, Ordering::Relaxed);
        self.waits.store(3, Ordering::Relaxed);
    }

    /// Whether windows are ready for the reads to come.
    #[cfg(test)]
    pub(crate) fn has_ready(&self) -> bool {
        lock(&self.state).predictor.ledger.ready() > 0
    }

    /// Whether no window is named that is still to be read.
    #[cfg(test)]
    pub(crate) fn names_nothing(&self) -> bool {
        lock(&self.state).predictor.ledger.is_empty()
    }

    /// The bytes of a run arrived in `ns`.
    pub(super) fn arrived(&self, ns: u64) {
        let mut state = lock(&self.state);
        state.arrival = averaged(state.arrival, ns);
    }
}

/// `average` moved towards `one`, which is the first when it is 0.
fn averaged(average: u64, one: u64) -> u64 {
    if average == 0 {
        one
    } else {
        average - average / 8 + one / 8
    }
}

/// No request to a store takes less.
pub(super) const STORE_NS: u64 = 1_000_000;

/// The time a read loses, measured only when its slide is followed. With an idle core
/// ([`Ahead::has_idle_core`]), it is all the time its chunks take; else its waits.
#[derive(Default)]
pub(super) struct Losses {
    from: Option<Stamp>,
    idle: bool,
    waited: u64,
    /// The waits for tiles of a slide in a store while the cores were busy.
    held: u64,
}

/// When a wait for bytes began.
#[derive(Clone, Copy)]
pub(super) struct Began {
    at: Stamp,
    /// [`store_waits`] then.
    asked: u64,
}

/// How many times the reads of a slide in a store had to wait for it ([`Blob::store_waits`]).
///
/// [`Blob::store_waits`]: crate::core::io::Blob::store_waits
fn store_waits(slide: &SlideState) -> u64 {
    if slide.blocking_io {
        return 0;
    }
    let blobs = slide.desc.blobs.iter();
    blobs.fold(0, |sum, blob| sum.wrapping_add(blob.store_waits()))
}

impl Losses {
    pub(super) fn begin(core: &Core, slide: &Ahead) -> Losses {
        Losses {
            from: Some(Stamp::now()),
            idle: slide.has_idle_core(core),
            waited: 0,
            held: 0,
        }
    }

    /// The read may wait for bytes from now on.
    pub(super) fn begins(&self, slide: &SlideState) -> Option<Began> {
        self.from.map(|_| Began {
            at: Stamp::now(),
            asked: store_waits(slide),
        })
    }

    /// The read waited for bytes since `from`, if that is `least` nanoseconds at least: less was work.
    /// For a slide in a store, only when something of it had to come from the store meanwhile: the
    /// time the disk cache takes is that of a copy.
    pub(super) fn waited(&mut self, slide: &SlideState, from: Option<Began>, least: u64) {
        let Some(from) = from else {
            return;
        };
        let ns = from.at.elapsed_ns();
        if ns < least {
            return;
        }
        if !slide.blocking_io {
            if store_waits(slide) == from.asked {
                return;
            }
            slide.ahead.note_needed();
        }
        self.waited = self.waited.saturating_add(ns);
    }

    /// The read waits from now on for a tile that another one makes. Whether that is lost whatever
    /// comes: on this machine always, else while cores are idle.
    pub(super) fn begins_for_tile(&self, core: &Core, slide: &SlideState) -> Option<(Stamp, bool)> {
        self.from.map(|_| {
            let is_lost = slide.blocking_io || core.pool().leaves_cores();
            (Stamp::now(), is_lost)
        })
    }

    pub(super) fn waited_for_tile(&mut self, from: Option<(Stamp, bool)>) {
        match from {
            Some((at, true)) => self.waited = self.waited.saturating_add(at.elapsed_ns()),
            Some((at, false)) => self.held = self.held.saturating_add(at.elapsed_ns()),
            None => {}
        }
    }

    /// A tile that was waited for while the cores were busy is lost if the slide needs its store: it
    /// came late because its bytes did. Else one tile made earlier makes another one late.
    pub(super) fn end(&self, slide: &Ahead) {
        let Some(from) = self.from else {
            return;
        };
        let ns = if self.idle {
            from.elapsed_ns()
        } else if slide.needs_store.load(Ordering::Relaxed) > 0 {
            self.waited.saturating_add(self.held)
        } else {
            self.waited
        };
        if ns > 0 {
            slide.lost.fetch_add(ns, Ordering::Relaxed);
            slide.waits.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Notes a read of `job`, which `found` its chunks so, and starts preparing the windows its scan
/// reads next. Whether the slide is followed: the time its reads lose is then worth knowing.
pub(super) fn follow(core: &Core, job: &ReadJob<'_>, found: Found) -> bool {
    let slide = &job.slide.ahead;
    if !slide.prepares() || !job.cache {
        return false;
    }
    if found == Found::Ready && slide.quiet.load(Ordering::Relaxed) {
        return false;
    }
    let Some(extent) = level_extent(job.slide, job.image, job.level, job.reduce) else {
        return false;
    };
    let Some(pixel) = bytes_per_pixel(job) else {
        return false;
    };
    let filled = job.slide.blocking_io && slide.note_cores(core);
    let mut state = lock(&slide.state);
    if state.closed {
        return false;
    }
    if filled || slide.note_store() {
        state.judge_again();
        slide.lost.store(0, Ordering::Relaxed);
        slide.waits.store(0, Ordering::Relaxed);
    }
    if found == Found::Ready {
        state.cached = state.cached.saturating_add(1);
    } else {
        state.cached = 0;
        if slide.quiet.swap(false, Ordering::Relaxed) {
            // the reads between were not seen
            state.last = None;
        }
    }
    let now = Stamp::now();
    let since = state.last.replace(now).map_or(0, |last| last.until(now));
    state.every = state.every - state.every / LATELY + since / LATELY;
    state.lost = state.lost - state.lost / LATELY + slide.lost.swap(0, Ordering::Relaxed) / LATELY;
    let waits = slide.waits.swap(0, Ordering::Relaxed);
    state.waits = (state.waits - state.waits / LATELY).saturating_add(waits.saturating_mul(1024));
    state.reads = state.reads.wrapping_add(1);
    let reads = state.reads;
    let of_engine = state.of_engine.note(core.pool().open(), reads);
    slide.of_engine.store(of_engine, Ordering::Relaxed);
    let reading = slide.reading.load(Ordering::Relaxed);
    let readers = u64::try_from(state.of_slide.note(reading, reads)).unwrap_or(u64::MAX);
    let read = Read {
        image: job.image,
        level: job.level,
        reduce: job.reduce,
        rect: job.rect,
        extent,
        found,
        loss: Loss {
            lost_ns: state.lost,
            waits: state.waits / 1024,
            read_ns: state.every.saturating_mul(readers),
            reads: state.reads,
            every_ns: state.every,
            arrival_ns: state.arrival,
            crowded: slide.is_crowded(),
        },
        windows: state.decoded_room(core) / job.rect.size().pixels().saturating_mul(pixel).max(1),
        stored: job.rect.size().pixels().saturating_mul(state.stored.max(1)) / 1024,
        room: if slide.leaves_slots(of_engine) {
            slide.room
        } else {
            0
        },
    };
    let held = !state.predictor.ledger.is_empty();
    let runs: Vec<(Run, Arc<Going>)> = state
        .predictor
        .read(&read)
        .into_iter()
        .map(|run| {
            let going = Going::new(run.id);
            (run, going)
        })
        .collect();
    for (_, going) in &runs {
        state.start(going);
    }
    state.judge();
    // this also tells the engine that the slide is read
    if held {
        slide.within_budget(&mut state, |state, room| {
            let decoded = state.decoded_room(core);
            state.predictor.ledger.admit(room);
            state.predictor.ledger.bring_near(decoded);
        });
    }
    state.tell();
    if state.cached >= ALL_CACHED && state.predictor.ledger.is_empty() {
        slide.quiet.store(true, Ordering::Relaxed);
    }
    let leads = state.predictor.leads();
    slide.leads.store(leads, Ordering::Relaxed);
    slide.far.store(state.predictor.is_far(), Ordering::Relaxed);
    drop(state);
    for (run, going) in runs {
        prepare(core, job, run, going);
    }
    true
}

/// The bytes of a decoded pixel of the image `job` reads.
fn bytes_per_pixel(job: &ReadJob<'_>) -> Option<u64> {
    let image = job.slide.desc.images.get(usize::from(job.image))?;
    u64::try_from(format_of(image.layout).ok()?.bytes_per_pixel()).ok()
}

/// Prepares `run`, a part of the level `job` reads.
fn prepare(core: &Core, job: &ReadJob<'_>, run: Run, going: Arc<Going>) {
    let slide = Arc::clone(job.slide);
    // the level of a Deep Zoom pyramid lives as long as its group
    let group = slide.group_of(job.image, job.level);
    let (image, level, reduce) = (job.image, job.level, job.reduce);
    let then = core.clone();
    core.spawn_ahead(
        slide.blocking_io,
        Box::pin(async move {
            let _group = group;
            let ahead = &slide.ahead;
            let window = ReadJob {
                slide: &slide,
                image,
                level,
                rect: run.rect,
                reduce,
                cache: true,
            };
            let made = AssertUnwindSafe(prepare_window(&then, &window, &going))
                .catch_unwind()
                .await;
            let mut state = lock(&ahead.state);
            state.going.remove(&run.id);
            match made {
                Ok(Ok(true)) => state.predictor.ledger.prepared(run.id),
                // a read makes a part of it: it was wanted, and came late
                Ok(Ok(false)) => {}
                // the reads of these windows meet the same error, and report it
                Ok(Err(_)) | Err(_) => {
                    state.predictor.failed(run.id);
                    // the slide may not be read again: what it held is for the others now
                    ahead.within_budget(&mut state, |_, _| ());
                }
            }
        }),
    );
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, future::Future, ops::Range, sync::mpsc, task::Context};

    use rstest::rstest;

    use super::*;
    use crate::api::lanes::default_lanes;
    use crate::core::{
        ahead::ledger::Trust,
        cursor::saturating_usize,
        exec::{
            checks::Ramp,
            claims::{
                Ctl, Dec, Nest, Threads, core, ended, is_tile, no_claims, read_on_thread, slide,
                until,
            },
            read::read_owned,
            sched::Mode,
        },
        geom::Rect,
        pixel::{PixelFormat, SampleLayout, SampleType},
        source::Missing,
        task::block_on,
        test_rng::Rng,
    };

    const COLS: u32 = 4;

    /// Windows of a run of [`ask`].
    const RUN: u64 = 8;

    /// A slide of [`COLS`] chunks side by side, in a store.
    fn in_store(blob: &Arc<Ctl>) -> Arc<SlideState> {
        let mut slide = slide(COLS, Arc::clone(blob), None);
        Arc::get_mut(&mut slide).unwrap().blocking_io = false;
        slide
    }

    /// A slide of `cols` chunks side by side on this machine.
    fn local(core: &Core, cols: u32) -> Arc<SlideState> {
        let mut slide = slide(cols, Ctl::new(u64::from(cols) * 4), None);
        Arc::get_mut(&mut slide).unwrap().ahead =
            Ahead::local(core, &AheadBudget::new(32 << 20, 0, 64));
        slide
    }

    fn whole_of(slide: &Arc<SlideState>) -> ReadJob<'_> {
        ReadJob {
            slide,
            image: 0,
            level: 0,
            rect: Rect::new(0, 0, COLS * 4, 4),
            reduce: 0,
            cache: true,
        }
    }

    /// A slide of `cols` chunks side by side in a store, whose scans are prepared.
    fn scanned(core: &Core, blob: &Arc<Ctl>, cols: u32) -> Arc<SlideState> {
        let mut slide = slide(cols, Arc::clone(blob), None);
        let state = Arc::get_mut(&mut slide).unwrap();
        state.blocking_io = false;
        state.ahead = Ahead::in_store(core, 32 << 20, &AheadBudget::new(32 << 20, 0, 64));
        slide
    }

    /// Follows a read of chunk `x`, which `found` its chunks so.
    fn follows(core: &Core, slide: &Arc<SlideState>, x: i64, found: Found) {
        let job = ReadJob {
            rect: Rect::new(x * 4, 0, 4, 4),
            ..whole_of(slide)
        };
        assert!(follow(core, &job, found));
    }

    /// As long as a request takes.
    fn sleep() {
        std::thread::sleep(std::time::Duration::from_nanos(STORE_NS));
    }

    fn is_lost(slide: &SlideState) -> bool {
        slide.ahead.waits.swap(0, Ordering::Relaxed);
        slide.ahead.lost.swap(0, Ordering::Relaxed) > 0
    }

    /// A read that waits for a tile another one makes loses nothing while the cores are busy: with
    /// reads that make tiles, reads that the cache serves, or tiles prepared ahead. This is for a slide
    /// in a store that does not need it: on this machine such a wait always counts, and while bytes
    /// are fetched too.
    #[rstest]
    #[case::cores_are_left(false, false, [3, 0, 0], true)]
    #[case::reads(false, false, [4, 0, 0], false)]
    #[case::a_read_of_the_cache(false, false, [3, 1, 0], false)]
    #[case::a_tile_ahead(false, false, [3, 0, 1], false)]
    #[case::bytes_are_fetched(false, true, [4, 0, 0], true)]
    #[case::on_this_machine(true, false, [4, 0, 0], true)]
    fn a_wait_on_busy_cores_is_no_loss(
        #[case] on_machine: bool,
        #[case] needs_store: bool,
        #[case] busy: [usize; 3],
        #[case] lost: bool,
    ) {
        let [reads, painting, ahead] = busy;
        let core = core(Dec::new(), Arc::new(Threads), 4);
        let slide = if on_machine {
            local(&core, COLS)
        } else {
            in_store(&Ctl::new(u64::from(COLS) * 4))
        };
        if needs_store {
            slide.ahead.note_needed();
        }
        let _ahead: Vec<_> = (0..ahead)
            .map(|_| block_on(core.pool().idle_core(0)))
            .collect();
        let _reads: Vec<_> = (0..reads).map(|_| core.pool().begin_read()).collect();
        let _painting: Vec<_> = (0..painting).map(|_| core.pool().begin_paint()).collect();
        let mut losses = Losses::begin(&core, &slide.ahead);
        losses.idle = false;
        let from = losses.begins_for_tile(&core, &slide);
        sleep();
        losses.waited_for_tile(from);
        losses.end(&slide.ahead);
        assert_eq!(is_lost(&slide), lost);
    }

    /// A long wait for bytes is lost when some came from the store meanwhile, and not when the disk
    /// cache had them all. What waited beside it for a tile is lost too then.
    #[test]
    fn a_wait_for_the_store_is_lost_and_one_for_the_disk_is_not() {
        let core = core(Dec::new(), Arc::new(Threads), 1);
        let blob = Ctl::new(u64::from(COLS) * 4);
        let slide = in_store(&blob);
        let _reads = [(); 2].map(|()| core.pool().begin_read());
        // the disk first: nothing told of the store yet. Last, once it did
        for from_store in [false, true, false] {
            slide.ahead.needs_store.store(0, Ordering::Relaxed);
            let [mut read, mut beside] = [(); 2].map(|()| Losses::begin(&core, &slide.ahead));
            (read.idle, beside.idle) = (false, false);
            let bytes = read.begins(&slide);
            let tile = beside.begins_for_tile(&core, &slide);
            blob.store_waits
                .fetch_add(u64::from(from_store), Ordering::Relaxed);
            sleep();
            read.waited(&slide, bytes, STORE_NS);
            read.end(&slide.ahead);
            assert_eq!(is_lost(&slide), from_store);
            beside.waited_for_tile(tile);
            beside.end(&slide.ahead);
            assert_eq!(is_lost(&slide), from_store);
        }
    }

    /// A slide needs its store for [`NEEDED`] reads after the last time it did. Its scans are then
    /// judged again.
    #[test]
    fn what_the_store_told_is_forgotten() {
        let core = core(Dec::new(), Arc::new(Threads), 4);
        let slide = scanned(&core, &Ctl::new(4096 * 4), 4096);
        // the distance after a read that lost much
        let read = |x: i64| {
            slide.ahead.lost.fetch_add(1 << 40, Ordering::Relaxed);
            slide.ahead.waits.fetch_add(1, Ordering::Relaxed);
            follows(&core, &slide, x, Found::Waited);
            lock(&slide.ahead.state).predictor.distance()
        };
        let needed = || slide.ahead.needs_store.load(Ordering::Relaxed);
        slide.ahead.note_needed();
        let last = NEEDED as i64 - 1;
        let distance = (0..last).fold(0, |_, x| read(x));
        assert!(distance > 0 && needed() == 1);
        assert_eq!(read(last), 0);
        assert_eq!(needed(), 0);
    }

    /// Nothing that a scan met before keeps it from being prepared: neither runs whose bytes were all on
    /// disk, nor slow reads of the disk, with readers on every core.
    #[test]
    fn a_scan_that_leaves_the_disk_cache_is_prepared() {
        let core = core(Dec::new(), Arc::new(Threads), 4);
        let blob = Ctl::new(4096 * 4);
        let slide = scanned(&core, &blob, 4096);
        let _readers = [(); 4].map(|()| core.pool().begin_read());
        assert_eq!(ask(&core, &slide.ahead, 1, 0), Some(true));
        for _ in 0..8 {
            assert_eq!(ask(&core, &slide.ahead, 0, 0), Some(true));
        }
        let read = |x: i64, from_store: bool| {
            follows(&core, &slide, x, Found::Waited);
            let mut losses = Losses::begin(&core, &slide.ahead);
            assert!(!losses.idle);
            let from = losses.begins(&slide);
            blob.store_waits
                .fetch_add(u64::from(from_store), Ordering::Relaxed);
            sleep();
            losses.waited(&slide, from, STORE_NS);
            losses.end(&slide.ahead);
            lock(&slide.ahead.state).predictor.distance()
        };
        // the last of the reads after which the store is not needed
        slide.ahead.needs_store.store(128, Ordering::Relaxed);
        let on_disk = 256;
        for x in 0..on_disk {
            assert_eq!(read(x, false), 0);
        }
        assert!((on_disk..on_disk + 128).any(|x| read(x, true) > 0 && slide.ahead.leads()));
    }

    /// Two levels scanned at once, the bytes of one on disk: the other is prepared.
    #[test]
    fn a_level_on_disk_does_not_hide_one_in_the_store() {
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let blob = Ctl::new(4096 * 4);
        let mut slide = slide(4096, Arc::clone(&blob), Some(Nest::new()));
        let state = Arc::get_mut(&mut slide).unwrap();
        state.blocking_io = false;
        state.ahead = Ahead::in_store(&core, 32 << 20, &AheadBudget::new(32 << 20, 0, 64));
        let _readers = [(); 2].map(|()| core.pool().begin_read());
        let read = |x: i64, level: u16| {
            let job = ReadJob {
                rect: Rect::new(x * 4, 0, 4, 4),
                level,
                ..whole_of(&slide)
            };
            assert!(follow(&core, &job, Found::Waited));
            let mut losses = Losses::begin(&core, &slide.ahead);
            let from = losses.begins(&slide);
            blob.store_waits
                .fetch_add(u64::from(level == 0), Ordering::Relaxed);
            sleep();
            losses.waited(&slide, from, STORE_NS);
            losses.end(&slide.ahead);
        };
        let prepared = (0..256).any(|x| {
            read(x, 1);
            read(x, 0);
            // of the level read last
            slide.ahead.leads()
        });
        assert!(prepared);
    }

    /// Reads that the cache serves keep a core busy each: one is idle only with fewer readers than
    /// cores.
    #[rstest]
    fn readers_of_the_cache_keep_cores_busy(#[values(2, 8, 64)] readers: usize) {
        const THREADS: usize = 8;
        let core = core(Dec::new(), Arc::new(Threads), THREADS);
        let slide = scanned(&core, &Ctl::new(4096 * 4), 4096);
        let painting: Vec<_> = (0..readers).map(|_| core.pool().begin_paint()).collect();
        follows(&core, &slide, 0, Found::Ready);
        assert_eq!(slide.ahead.has_idle_core(&core), readers < THREADS);
        drop(painting);
        for x in 1..2 * LATELY as i64 + 1 {
            follows(&core, &slide, x, Found::Ready);
        }
        assert!(slide.ahead.has_idle_core(&core));
    }

    /// Prepares the whole slide, as [`follow`] does.
    fn prepare_all(core: &Core, slide: &Arc<SlideState>) -> Arc<Going> {
        let run = Run {
            id: 7,
            rect: Rect::new(0, 0, COLS * 4, 4),
        };
        let going = Going::new(run.id);
        lock(&slide.ahead.state).start(&going);
        let job = ReadJob {
            slide,
            image: 0,
            level: 0,
            rect: run.rect,
            reduce: 0,
            cache: true,
        };
        prepare(core, &job, run, Arc::clone(&going));
        going
    }

    fn until_ended(slide: &SlideState) {
        until(
            || lock(&slide.ahead.state).going.is_empty(),
            "the run did not end",
        );
    }

    /// Reads chunk `index`, and checks its pixels.
    fn reads(core: &Core, slide: &Arc<SlideState>, index: u32) {
        let rect = Rect::new(i64::from(index) * 4, 0, 4, 4);
        let got = ended(&read_on_thread(core, slide, 0, rect, Mode::Caller));
        let got = got.expect("no panic").expect("the read ends well");
        assert!(is_tile(&got, u64::from(index)), "chunk {index}");
    }

    /// The bytes of a run are asked for once, each chunk is decoded once, and the reads find them.
    #[test]
    fn a_prepared_run_serves_the_reads() {
        let (blob, dec) = (Ctl::new(16), Dec::new());
        let core = core(dec.clone(), Arc::new(Threads), 2);
        let slide = in_store(&blob);
        prepare_all(&core, &slide).near.open();
        until_ended(&slide);
        no_claims(&core);
        for index in 0..COLS {
            reads(&core, &slide, index);
        }
        assert_eq!(dec.decoded(), [0, 1, 2, 3]);
        assert_eq!(blob.gets.load(Ordering::SeqCst), 1);
    }

    /// A run far from the reads holds bytes and no claim: a read that comes first makes its chunk
    /// itself, and the run makes the others.
    #[test]
    fn a_read_overtakes_a_run_that_waits() {
        let (blob, dec) = (Ctl::new(16), Dec::new());
        let core = core(dec.clone(), Arc::new(Threads), 2);
        let slide = in_store(&blob);
        let going = prepare_all(&core, &slide);
        until(
            || blob.gets.load(Ordering::SeqCst) == 1,
            "the bytes were not asked for",
        );
        reads(&core, &slide, 2);
        assert_eq!(dec.decoded(), [2], "the run waits");
        going.near.open();
        until_ended(&slide);
        assert_eq!(dec.decoded(), [2, 0, 1, 3]);
    }

    /// A chunk that is stored and not there is rebuilt by its read: the run gives it up before it
    /// decodes the next one, and the read does not wait for that.
    #[test]
    fn a_run_gives_up_a_chunk_that_is_not_there() {
        let dec = Dec::with(BTreeSet::from([1]), u64::MAX);
        dec.absent.lock().unwrap().insert(0);
        let core = core(dec.clone(), Arc::new(Threads), 2);
        let mut slide = in_store(&Ctl::new(16));
        let desc = Arc::get_mut(&mut Arc::get_mut(&mut slide).unwrap().desc).unwrap();
        desc.images[0].levels[0].missing = Missing::Derive(Arc::new(Ramp));
        prepare_all(&core, &slide).near.open();
        until(|| dec.decoded() == [0, 1], "the second chunk is not begun");
        let first = read_on_thread(&core, &slide, 0, Rect::new(0, 0, 4, 4), Mode::Caller);
        let got = ended(&first)
            .expect("no panic")
            .expect("the read ends well");
        assert!(is_tile(&got, 200), "rebuilt");
        dec.release(1);
        until_ended(&slide);
        no_claims(&core);
        assert_eq!(dec.decoded(), [0, 1, 0, 2, 3]);
    }

    /// A read that meets a chunk the run is decoding makes the others from the other end, and waits
    /// for that one: each is decoded once, by one of the two.
    #[test]
    fn a_read_shares_its_window_with_a_run() {
        let (blob, dec) = (Ctl::new(16), Dec::with(BTreeSet::from([0]), 1));
        let core = core(dec.clone(), Arc::new(Threads), 2);
        let slide = in_store(&blob);
        prepare_all(&core, &slide).near.open();
        until(|| dec.decoded() == [0], "the run decodes no chunk");
        let window = Rect::new(0, 0, COLS * 4, 4);
        let read = read_on_thread(&core, &slide, 0, window, Mode::Caller);
        until(
            || dec.decoded().len() == saturating_usize(u64::from(COLS)),
            "the read does not go on",
        );
        dec.release(0);
        ended(&read).expect("no panic").expect("the read ends well");
        until_ended(&slide);
        let mut decoded = dec.decoded();
        decoded.sort_unstable();
        assert_eq!(decoded, [0, 1, 2, 3]);
        no_claims(&core);
    }

    /// While the readers of a local file leave a third of the cores, a read loses all its time; when they
    /// do not, and for a while after, what it waits.
    #[test]
    fn readers_need_to_leave_cores() {
        for (threads, most) in [(2, 1), (3, 2), (4, 2), (16, 10)] {
            let core = core(Dec::new(), Arc::new(Threads), threads);
            let slide = local(&core, COLS);
            let idle = || {
                slide.ahead.note_cores(&core);
                slide.ahead.has_idle_core(&core)
            };
            let mut reads = Vec::new();
            for readers in 1..=threads {
                reads.push(core.pool().begin_read());
                assert_eq!(idle(), readers <= most, "{readers} of {threads}");
            }
            reads.clear();
            assert_eq!((0..2 * LATELY).take_while(|_| !idle()).count(), 63);
        }
    }

    /// With three readers on four cores, a scan is prepared when its reads wait for one another, and
    /// only then: that a core is idle does not count.
    #[rstest]
    #[case::they_wait(1 << 40)]
    #[case::they_work(0)]
    fn readers_on_most_cores_are_prepared_for_when_they_wait(#[case] waited: u64) {
        let core = core(Dec::new(), Arc::new(Threads), 4);
        let slide = local(&core, 64);
        let _reads = [(); 3].map(|()| core.pool().begin_read());
        for x in 0..32 {
            let job = ReadJob {
                rect: Rect::new(x * 4, 0, 4, 4),
                ..whole_of(&slide)
            };
            assert!(follow(&core, &job, Found::Waited));
            let mut losses = Losses::begin(&core, &slide.ahead);
            assert!(!losses.idle);
            losses.waited = waited;
            losses.end(&slide.ahead);
        }
        assert_eq!(slide.ahead.names_nothing(), waited == 0);
    }

    /// A scan prepared while a core was idle is not any more once the readers take most of them,
    /// unless its reads wait.
    #[rstest]
    #[case::they_wait(1 << 40)]
    #[case::they_work(0)]
    fn a_scan_is_judged_again_when_readers_take_the_cores(#[case] waited: u64) {
        let core = core(Dec::new(), Arc::new(Threads), 4);
        let slide = local(&core, 4096);
        let read = |x: i64, waited: u64| {
            let job = ReadJob {
                rect: Rect::new(x * 4, 0, 4, 4),
                ..whole_of(&slide)
            };
            assert!(follow(&core, &job, Found::Waited));
            if waited > 0 {
                slide.ahead.lost.fetch_add(waited, Ordering::Relaxed);
                slide.ahead.waits.fetch_add(1, Ordering::Relaxed);
            }
            lock(&slide.ahead.state).predictor.distance()
        };
        let mut reads = vec![core.pool().begin_read()];
        let alone = (0..16).fold(0, |_, x| read(x, 1 << 40));
        assert!(alone > 0);
        reads.extend([(); 2].map(|()| core.pool().begin_read()));
        assert_eq!(read(16, waited), 0);
        // one more run, that nothing else ends
        let run = Going::new(u64::MAX);
        lock(&slide.ahead.state).start(&run);
        let is_ended = || run.stop.load(Ordering::Acquire);
        // the read that found the cores taken counts
        let last = 15 + JUDGED as i64;
        let crowded = (17..last).fold(0, |_, x| read(x, waited));
        assert_eq!(crowded > 0, waited > 0);
        assert!(!is_ended(), "not judged yet");
        read(last, waited);
        assert_eq!(is_ended(), waited == 0);
        assert_eq!(lock(&slide.ahead.state).judged_at, None);
    }

    /// Readers that leave and come back while the scan is judged are judged from then on: what the
    /// reads lost in between says nothing of them, and they have as long to show that they wait.
    #[rstest]
    #[case::they_wait(1 << 40)]
    #[case::they_work(0)]
    fn readers_that_come_back_are_judged_anew(#[case] waited: u64) {
        let core = core(Dec::new(), Arc::new(Threads), 4);
        let slide = local(&core, 4096);
        let read = |x: i64, waited: u64| {
            let job = ReadJob {
                rect: Rect::new(x * 4, 0, 4, 4),
                ..whole_of(&slide)
            };
            assert!(follow(&core, &job, Found::Waited));
            if waited > 0 {
                slide.ahead.lost.fetch_add(waited, Ordering::Relaxed);
                slide.ahead.waits.fetch_add(1, Ordering::Relaxed);
            }
            let state = lock(&slide.ahead.state);
            (state.predictor.distance(), state.judged_at)
        };
        let crowd = || [(); 3].map(|()| core.pool().begin_read());
        let first = crowd();
        assert!(read(0, 0).1.is_some());
        drop(first);
        // long enough to have an idle core again, and to learn a distance
        let ahead = (1..200).fold(0, |_, x| read(x, 1 << 40).0);
        assert!(ahead > 0 && !slide.ahead.is_crowded());
        let _again = crowd();
        let (distance, judged_at) = read(200, waited);
        assert_eq!(distance, 0);
        let last = 199 + JUDGED as i64;
        for x in 201..last {
            assert_eq!(read(x, waited).1, judged_at);
        }
        let (distance, judged_at) = read(last, waited);
        assert_eq!(distance > 0, waited > 0);
        assert_eq!(judged_at, None);
    }

    /// Reads that find everything in the cache are not followed for ever, and those that do not are at
    /// once.
    #[test]
    fn reads_of_the_cache_alone_are_not_followed() {
        let core = core(Dec::new(), Arc::new(Threads), 4);
        let slide = local(&core, COLS);
        let read = |found| follow(&core, &whole_of(&slide), found);
        assert_eq!(
            (0..2 * ALL_CACHED)
                .take_while(|_| read(Found::Ready))
                .count(),
            4096
        );
        assert!(read(Found::Waited));
        assert!(read(Found::Ready));
        assert_eq!(lock(&slide.ahead.state).cached, 1);
    }

    /// Nobody reads the slide any more: a run that waits ends, and nothing keeps the slide.
    #[test]
    fn a_closed_slide_is_freed_under_its_runs() {
        let (blob, dec) = (Ctl::new(16), Dec::new());
        let core = core(dec.clone(), Arc::new(Threads), 2);
        let slide = in_store(&blob);
        prepare_all(&core, &slide);
        until(
            || blob.gets.load(Ordering::SeqCst) == 1,
            "the bytes were not asked for",
        );
        let alive = Arc::downgrade(&slide);
        slide.ahead.close();
        drop(slide);
        until(|| alive.strong_count() == 0, "the run keeps the slide");
        assert_eq!(dec.decoded(), [0u64; 0]);
        no_claims(&core);
    }

    /// A run of a local slide gives its thread back while a read sent to such a thread has not begun:
    /// that read may be behind it.
    #[test]
    fn a_local_run_stops_for_a_read_that_arrives() {
        let dec = Dec::new();
        let core = core(dec.clone(), Arc::new(Threads), 2);
        let slide = local(&core, COLS);
        let run = Going::new(7);
        lock(&slide.ahead.state).start(&run);
        run.near.open();
        let job = whole_of(&slide);
        let mut made = Box::pin(prepare_window(&core, &job, &run));
        let mut cx = Context::from_waker(Waker::noop());
        let arriving = core.pool().arrives();
        for _ in 0..10 * COLS {
            assert!(made.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(dec.decoded(), [0u64; 0]);
        drop(arriving);
        assert!((0..10 * COLS).any(|_| made.as_mut().poll(&mut cx).is_ready()));
        assert_eq!(dec.decoded(), [0, 1, 2, 3]);
    }

    /// A read that has begun waits for a tile, and a run is prepared on its thread meanwhile: the read
    /// goes on after the tile being decoded when its own is ready, not after the run.
    #[test]
    fn a_read_that_waits_goes_on_before_a_run() {
        const LONG: u32 = 20;
        let dec = Dec::with(BTreeSet::from([0, 1]), u64::MAX);
        let core = core(dec.clone(), default_lanes(1).unwrap(), 4);
        let slide = local(&core, LONG);
        let first = Rect::new(0, 0, 4, 4);
        let other = read_on_thread(&core, &slide, 0, first, Mode::Caller);
        until(|| dec.decoded() == [0], "the first tile is not begun");
        let (tx, rx) = mpsc::channel();
        let (of_read, slide_read, seen) = (core.clone(), Arc::clone(&slide), dec.clone());
        core.spawn_on(
            true,
            Box::pin(async move {
                let job = ReadJob {
                    rect: first,
                    ..whole_of(&slide_read)
                };
                let got = read_owned(&of_read, job, PixelFormat::Rgb8, Mode::Lane).await;
                tx.send((got.is_ok(), seen.decoded().len())).unwrap();
            }),
        );
        // the one thread takes the read first
        let run = Run {
            id: 7,
            rect: Rect::new(4, 0, (LONG - 1) * 4, 4),
        };
        let going = Going::new(run.id);
        going.near.open();
        lock(&slide.ahead.state).start(&going);
        prepare(&core, &whole_of(&slide), run, going);
        until(|| dec.decoded() == [0, 1], "the run does not begin");
        dec.release(0);
        ended(&other)
            .expect("no panic")
            .expect("the read ends well");
        dec.release(1);
        assert_eq!(rx.recv().unwrap(), (true, 2));
        until_ended(&slide);
    }

    /// The bytes of a local file that is not mapped are read a tile at a time: a read that comes to
    /// the thread meanwhile does not wait for those of a whole run.
    #[test]
    fn a_local_run_reads_a_tile_at_a_time() {
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let blob = Ctl::new(16);
        let mut slide = slide(COLS, Arc::clone(&blob), None);
        Arc::get_mut(&mut slide).unwrap().ahead =
            Ahead::local(&core, &AheadBudget::new(32 << 20, 0, 64));
        let run = Going::new(7);
        lock(&slide.ahead.state).start(&run);
        let job = whole_of(&slide);
        let mut made = Box::pin(prepare_window(&core, &job, &run));
        let mut cx = Context::from_waker(Waker::noop());
        for tile in 0..saturating_usize(u64::from(COLS)) {
            assert!(made.as_mut().poll(&mut cx).is_pending());
            assert_eq!(blob.gets.load(Ordering::SeqCst), tile);
        }
    }

    /// While nothing of a scan may be fetched, a read has its file read ahead by itself.
    #[test]
    fn a_run_that_waits_does_not_lead() {
        for full in [false, true] {
            let core = core(Dec::new(), Arc::new(Threads), 4);
            let budget = AheadBudget::new(0, 0, 64);
            let other = Ahead::local(&core, &budget);
            if full {
                assert_eq!(ask(&core, &other, LOCAL_ROOM, 0), Some(true));
            }
            let mut slide = slide(64, Ctl::new(256), None);
            Arc::get_mut(&mut slide).unwrap().ahead = Ahead::local(&core, &budget);
            scans(&core, &slide, 0..20);
            let decided = || {
                let ledger = &lock(&slide.ahead.state).predictor.ledger;
                ledger.held() > 0 || ledger.is_holding()
            };
            until(decided, "no run asks for its bytes");
            scans(&core, &slide, 20..21);
            assert_eq!(slide.ahead.leads(), !full);
            slide.ahead.close();
        }
    }

    /// Notes reads of the chunks `at` of `slide`, which lose much time.
    fn scans(core: &Core, slide: &Arc<SlideState>, at: Range<i64>) {
        for x in at {
            let job = ReadJob {
                rect: Rect::new(x * 4, 0, 4, 4),
                ..whole_of(slide)
            };
            slide.ahead.lose();
            follow(core, &job, Found::Own);
        }
    }

    /// Once the last windows prepared are read, or their run has failed, the slide holds nothing
    /// against the others, whether or not it is read again.
    #[test]
    fn a_slide_gives_back_what_it_held() {
        let core = core(Dec::new(), Arc::new(Threads), 4);
        let budget = AheadBudget::new(0, 0, 64);
        let decoded = || {
            let shares = lock(&budget.shares);
            shares.of.values().map(|share| share.decoded).sum::<u64>()
        };
        let mut read = slide(24, Ctl::new(96), None);
        Arc::get_mut(&mut read).unwrap().ahead = Ahead::local(&core, &budget);
        scans(&core, &read, 0..20);
        until(|| decoded() > 0, "nothing is prepared");
        scans(&core, &read, 20..24);
        until_ended(&read);
        assert_eq!(decoded(), 0, "all is read");

        let blob = Ctl::new(16);
        blob.panics.store(1, Ordering::SeqCst);
        let mut failed = slide(COLS, blob, None);
        Arc::get_mut(&mut failed).unwrap().ahead = Ahead::local(&core, &budget);
        prepare_all(&core, &failed);
        until_ended(&failed);
        assert_eq!(decoded(), 0, "the run failed");
    }

    /// A larger readahead is the room of local files too, and their share of guesses. What stores hold
    /// stays within a budget of its own.
    #[test]
    fn a_larger_readahead_holds_for_local_files() {
        const MIB: u64 = 1 << 20;
        let core = core(Dec::new(), Arc::new(Threads), 4);
        for (readahead, room) in [(0, 32), (8, 32), (32, 32), (128, 128), (256, 256)] {
            let budget = AheadBudget::new(16 * MIB, readahead * MIB, 64);
            let store = Ahead::in_store(&core, 64 * MIB, &budget);
            let local = Ahead::local(&core, &budget);
            let fits = |ahead: &Ahead| {
                (0..64)
                    .take_while(|_| ask(&core, ahead, 8 * MIB, 0) == Some(true))
                    .count()
            };
            assert_eq!(fits(&store), 2, "{readahead}");
            assert_eq!(fits(&local), room / 8, "{readahead}");
        }
    }

    /// The bytes of a local run count, as those of a store do.
    #[test]
    fn a_local_run_is_bounded_by_the_room() {
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let slide = local(&core, COLS);
        let id = lock(&slide.ahead.state)
            .predictor
            .ledger
            .add(4, Trust::Sure);
        let run = Going::new(id);
        lock(&slide.ahead.state).start(&run);
        let job = whole_of(&slide);
        let mut made = Box::pin(prepare_window(&core, &job, &run));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(made.as_mut().poll(&mut cx).is_pending());
        assert!(lock(&slide.ahead.state).predictor.ledger.held() > 0);
    }

    /// What is decoded ahead counts by the size of its samples.
    #[test]
    fn decoded_tiles_count_by_their_samples() {
        let deep = SampleLayout {
            sample: SampleType::U16,
            ..SampleLayout::RGB8
        };
        for (layout, bytes) in [(SampleLayout::RGB8, 3), (deep, 6)] {
            let core = core(Dec::new(), Arc::new(Threads), 2);
            let mut slide = local(&core, COLS);
            let of = Arc::get_mut(&mut slide).unwrap();
            Arc::get_mut(&mut of.desc).unwrap().images[0].layout = layout;
            let id = lock(&slide.ahead.state)
                .predictor
                .ledger
                .add(4, Trust::Sure);
            let run = Going::new(id);
            lock(&slide.ahead.state).start(&run);
            let job = whole_of(&slide);
            let mut made = Box::pin(prepare_window(&core, &job, &run));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(made.as_mut().poll(&mut cx).is_pending());
            let decoded = lock(&slide.ahead.state).predictor.ledger.decoded();
            assert_eq!(decoded, 4 * 16 * bytes);
        }
    }

    /// A read that ends after its slide was closed starts nothing more.
    #[test]
    fn a_closed_slide_starts_no_run() {
        for closed in [false, true] {
            let core = core(Dec::new(), Arc::new(Threads), 4);
            let slide = local(&core, 64);
            if closed {
                slide.ahead.close();
            }
            scans(&core, &slide, 0..32);
            // runs are numbered from 0
            let next = lock(&slide.ahead.state)
                .predictor
                .ledger
                .add(1, Trust::Sure);
            assert_eq!(next > 0, !closed);
        }
    }

    /// The bytes a run waits for are given up when its slide is closed, and only then: a run that is
    /// ended because its scan is over lets them come.
    #[rstest]
    fn a_closed_slide_gives_up_its_bytes(#[values(false, true)] closed: bool) {
        let blob = Ctl::new(16);
        blob.gate(0);
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let slide = in_store(&blob);
        let run = Going::new(7);
        lock(&slide.ahead.state).start(&run);
        let job = whole_of(&slide);
        let mut made = Box::pin(prepare_window(&core, &job, &run));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(made.as_mut().poll(&mut cx).is_pending());
        if closed {
            slide.ahead.close();
        } else {
            run.end();
        }
        let end = made.as_mut().poll(&mut cx);
        assert_eq!(end.is_ready(), closed);
        assert_eq!(blob.gets.load(Ordering::SeqCst), 0);
    }

    /// A run that fails or panics, in its fetch or in a decode, is not seen by the reads.
    #[test]
    fn a_failed_run_harms_no_read() {
        for in_fetch in [true, false] {
            let (blob, dec) = (Ctl::new(16), Dec::new());
            if in_fetch {
                blob.panics.store(1, Ordering::SeqCst);
            } else {
                dec.panic_once.lock().unwrap().insert(1);
            }
            let core = core(dec.clone(), Arc::new(Threads), 2);
            let slide = in_store(&blob);
            prepare_all(&core, &slide).near.open();
            until_ended(&slide);
            no_claims(&core);
            for index in 0..COLS {
                reads(&core, &slide, index);
            }
        }
    }

    /// A new run of `ahead` asks for `bytes`, to leave `decoded` bytes decoded: whether it may fetch
    /// them now, or `None` when it never may.
    fn ask(core: &Core, ahead: &Ahead, bytes: u64, decoded: u64) -> Option<bool> {
        ask_for(core, ahead, ToFetch { bytes, on_disk: 0 }, decoded)
    }

    /// [`ask`] for `need`, some of which may be on disk.
    fn ask_for(core: &Core, ahead: &Ahead, need: ToFetch, decoded: u64) -> Option<bool> {
        let run = {
            let mut state = lock(&ahead.state);
            let id = state.predictor.ledger.add(RUN, Trust::Sure);
            let run = Going::new(id);
            state.start(&run);
            run
        };
        let asked = Asked {
            bytes: need.in_memory(),
            pixels: 1 << 20,
            decoded,
        };
        let may = ahead.may_fetch(core, run.id, need, asked).ok();
        if may.is_none() {
            lock(&ahead.state).predictor.failed(run.id);
        }
        may
    }

    /// Sixteen slides scanned at once hold no more than their engine allows, and a slide closed gives
    /// its part back. So does one that nobody reads any more, whose runs stop.
    #[test]
    fn the_slides_of_an_engine_share_one_budget() {
        const MIB: u64 = 1 << 20;
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let budget = AheadBudget::new(32 * MIB, 0, 64);
        let mut slides: Vec<Ahead> = (0..16)
            .map(|_| Ahead::in_store(&core, 9 * MIB, &budget))
            .collect();
        let held = || {
            let shares = lock(&budget.shares);
            shares.of.values().map(|share| share.fetched).sum::<u64>()
        };
        let ask = |ahead: &Ahead| ask(&core, ahead, 4 * MIB, 0) == Some(true);
        for round in 0..3 {
            let may = slides.iter().filter(|ahead| ask(ahead)).count();
            // two runs for each slide until the 32 MiB are taken
            assert_eq!(may, if round == 0 { 8 } else { 0 }, "round {round}");
            assert_eq!(held(), 32 * MIB);
        }
        slides.remove(0);
        assert_eq!(held(), 28 * MIB);
        ask(&slides[0]);
        assert_eq!(held(), 32 * MIB, "a run that waited goes out");
        let last = &slides[14];
        for _ in 0..IDLE {
            last.within_budget(&mut lock(&last.state), |_, _| ());
        }
        ask(last);
        assert_eq!(held(), 8 * MIB, "nobody reads the others");
        let stopped = |run: &Arc<Going>| run.stop.load(Ordering::SeqCst);
        assert!(lock(&slides[0].state).going.values().all(stopped));
        assert!(!lock(&last.state).going.values().any(stopped));
        drop(slides);
        assert_eq!(held(), 0);
    }

    /// What the slides of an engine hold together is kept up to date whatever they do: with few slides
    /// it is at each ask what adding them up gives. With many, an ask looks at a few of them on
    /// average, and whether each is still read is known a little later.
    #[rstest]
    #[case::few(8)]
    #[case::many(600)]
    fn what_the_slides_hold_is_kept_up_to_date(#[case] most: u64) {
        let mut rng = Rng::new(most);
        let mut shares = Shares::default();
        let mut sweeps = 0;
        const ASKS: u64 = 40_000;
        for ask in 0..ASKS {
            // some of the slides are read for a while, then others
            let slide = (ask / 10_000 * 3 + rng.below(most / 2)) % most;
            let local = slide.is_multiple_of(3);
            let swept = shares.sweep_at;
            let got = shares.others(slide, local);
            let is_swept = shares.sweep_at != swept;
            sweeps += u64::from(is_swept);
            let mut want = Others::default();
            let late = LATE.max(shares.slides() * ROUNDS);
            for (_, share) in shares.of.iter().filter(|(id, _)| **id != slide) {
                want.fetched += if share.local == local {
                    share.fetched
                } else {
                    0
                };
                if shares.now - share.at < late {
                    want.slides += 1;
                    want.decoded += share.decoded;
                }
            }
            assert_eq!(got.fetched, want.fetched);
            assert!(is_swept || most > LOOKED_AT);
            if is_swept {
                assert_eq!(got, want);
            }
            let held = [(); 2].map(|()| rng.below(1 << 20));
            shares.hold(slide, local, held[0], held[1]);
            if rng.below(100) == 0 {
                shares.forget(rng.below(most));
            }
        }
        assert!(sweeps * most <= ASKS * LOOKED_AT * 4, "{sweeps} sweeps");
        while let Some(&slide) = shares.of.keys().next() {
            shares.forget(slide);
        }
        assert_eq!(shares.sums, Sums::default());
    }

    /// Bytes read from the disk cache are held as those of the store are: they count in what the
    /// slides of an engine share, and are given back with the slide. They are no reason to take the
    /// slide for one that needs its store.
    #[rstest]
    #[case::on_disk(0, 4)]
    #[case::half_of_them(2, 2)]
    fn bytes_on_disk_share_the_budget(#[case] of_store: u64, #[case] on_disk: u64) {
        const MIB: u64 = 1 << 20;
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let budget = AheadBudget::new(32 * MIB, 0, 64);
        let mut slides: Vec<Ahead> = (0..16)
            .map(|_| Ahead::in_store(&core, 9 * MIB, &budget))
            .collect();
        let need = ToFetch {
            bytes: of_store * MIB,
            on_disk: on_disk * MIB,
        };
        let held = || {
            let shares = lock(&budget.shares);
            shares.of.values().map(|share| share.fetched).sum::<u64>()
        };
        for may in [8, 0] {
            let ask = |ahead: &&Ahead| ask_for(&core, ahead, need, 0) == Some(true);
            assert_eq!(slides.iter().filter(ask).count(), may);
            assert_eq!(held(), 32 * MIB);
        }
        let needs_store = slides[0].needs_store.load(Ordering::Relaxed) > 0;
        assert_eq!(needs_store, of_store > 0);
        slides.remove(0);
        assert_eq!(held(), 28 * MIB);
    }

    /// Runs of large tiles that are on disk are under way several at once for one slide, though each needs
    /// more than it may ask a store for.
    #[rstest]
    #[case::three_tiles_of_1024(3 * 3)]
    #[case::two_tiles_of_2048(2 * 12)]
    fn large_tiles_on_disk_are_prepared_side_by_side(#[case] mib: u64) {
        const MIB: u64 = 1 << 20;
        let core = core(Dec::new(), Arc::new(Threads), 4);
        let ahead = Ahead::in_store(&core, 8 * MIB, &AheadBudget::new(256 * MIB, 0, 64));
        let need = ToFetch {
            bytes: 0,
            on_disk: mib * MIB,
        };
        for _ in 0..4 {
            assert_eq!(ask_for(&core, &ahead, need, 0), Some(true));
        }
    }

    /// Many slides scanned at once from the disk cache never hold more than what is for all of them,
    /// whatever they need and whichever is read, and they use it.
    #[test]
    fn many_slides_on_disk_stay_within_the_budget() {
        const MIB: u64 = 1 << 20;
        let mut rng = Rng::new(3);
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let budget = AheadBudget::new(32 * MIB, 0, 64);
        let slides: Vec<Ahead> = (0..24)
            .map(|_| Ahead::in_store(&core, 8 * MIB, &budget))
            .collect();
        let mut most = 0;
        for _ in 0..5_000 {
            let ahead = &slides[rng.below(24) as usize];
            let need = ToFetch {
                bytes: rng.below(3) * MIB,
                on_disk: rng.below(13) * MIB,
            };
            ask_for(&core, ahead, need, 0);
            // the first run of a slide is read, and those that wait may go
            let ahead = &slides[rng.below(24) as usize];
            let mut state = lock(&ahead.state);
            if let Some(first) = state.going.keys().min().copied() {
                for _ in 0..RUN {
                    state.predictor.ledger.took(first);
                }
            }
            ahead.within_budget(&mut state, |state, room| {
                state.predictor.ledger.admit(room);
            });
            state.tell();
            drop(state);
            let shares = lock(&budget.shares);
            let held: u64 = shares.of.values().map(|share| share.fetched).sum();
            assert!(held <= 32 * MIB, "{held} bytes held");
            most = most.max(held);
        }
        assert!(most > 28 * MIB, "{most} bytes at most");
    }

    /// A run that asks the store for more than the slide may ever hold is not made, nor is one that
    /// needs more than all of them may with what is on disk: it holds back none of those behind it.
    #[rstest]
    #[case::of_the_store(24, 0, 64)]
    #[case::on_disk(0, 65, 64)]
    #[case::of_the_store_with_a_small_cache(6, 0, 4)]
    #[case::on_disk_with_a_small_cache(0, 6, 4)]
    fn a_run_larger_than_the_room_holds_nothing_back(
        #[case] of_store: u64,
        #[case] on_disk: u64,
        #[case] shared: u64,
    ) {
        const MIB: u64 = 1 << 20;
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let ahead = Ahead::in_store(&core, 9 * MIB, &AheadBudget::new(shared * MIB, 0, 64));
        let leads = || lock(&ahead.state).predictor.ledger.held() > 0;
        let need = ToFetch {
            bytes: of_store * MIB,
            on_disk: on_disk * MIB,
        };
        assert_eq!(ask_for(&core, &ahead, need, 0), None);
        assert!(!leads());
        assert_eq!(ask(&core, &ahead, 4 * MIB, 0), Some(true));
        assert!(leads());
    }

    /// A run whose bytes are on disk is prepared, and holds them until it is read: also when that is
    /// more than its slide may ask a store for, if the other slides leave room for it.
    #[rstest]
    #[case::within_the_room(4, 0, true)]
    #[case::larger(24, 40, true)]
    #[case::the_others_leave_less(24, 41, false)]
    fn a_run_on_disk_holds_its_bytes(#[case] mib: u64, #[case] others: u64, #[case] goes: bool) {
        const MIB: u64 = 1 << 20;
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let budget = AheadBudget::new(64 * MIB, 0, 64);
        let other = Ahead::in_store(&core, 64 * MIB, &budget);
        ask(&core, &other, others * MIB, 0);
        let blob = Ctl::new(16);
        blob.gate(0);
        blob.on_disk.store(mib * MIB, Ordering::Relaxed);
        let mut slide = in_store(&blob);
        Arc::get_mut(&mut slide).unwrap().ahead = Ahead::in_store(&core, 9 * MIB, &budget);
        let id = lock(&slide.ahead.state)
            .predictor
            .ledger
            .add(4, Trust::Sure);
        let run = Going::new(id);
        lock(&slide.ahead.state).start(&run);
        let job = whole_of(&slide);
        let mut made = Box::pin(prepare_window(&core, &job, &run));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(made.as_mut().poll(&mut cx).is_pending());
        let held = lock(&slide.ahead.state).predictor.ledger.held();
        assert_eq!(held, if goes { mib * MIB } else { 0 });
    }

    /// The tiles decoded ahead for all the slides of an engine take a quarter of its cache at most,
    /// counted by their own size. A run with no room for its own brings its bytes, and is decoded
    /// once there is some.
    #[test]
    fn tiles_decoded_ahead_share_a_quarter_of_the_cache() {
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let half = core.cache(CacheClass::Chunks).budget() / CACHE_SHARE / 2;
        let budget = AheadBudget::new(1 << 30, 0, 64);
        let [one, two] = [(); 2].map(|()| Ahead::local(&core, &budget));
        assert!(is_near(&decodes(&core, &one, half)));
        assert!(is_near(&decodes(&core, &two, half)));
        let waits = decodes(&core, &two, half);
        assert!(!is_near(&waits));
        drop(one);
        let last = decodes(&core, &two, half);
        assert!(is_near(&waits));
        assert!(!is_near(&last), "it comes after");
    }

    /// A slide alone has the whole quarter. When another is read too, it comes down to its part as its
    /// windows are read. Left in the middle of its scan, it does not count any more, and its own runs
    /// go on.
    #[test]
    fn a_slide_leaves_the_cache_to_the_others() {
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let quarter = core.cache(CacheClass::Chunks).budget() / CACHE_SHARE;
        let budget = AheadBudget::new(1 << 30, 0, 64);
        let [left, read] = [(); 2].map(|()| Ahead::local(&core, &budget));
        let of_left = [(); 2].map(|()| decodes(&core, &left, quarter / 2));
        assert!(of_left.iter().all(|run| is_near(run)));
        let of_read = [(); 2].map(|()| decodes(&core, &read, quarter / 2));
        assert!(!is_near(&of_read[0]));
        for _ in 0..RUN {
            lock(&left.state).predictor.ledger.took(of_left[0].id);
        }
        let more = decodes(&core, &left, quarter / 2);
        assert!(!is_near(&more), "it has its part");
        decodes(&core, &read, 0);
        assert!(is_near(&of_read[0]));
        assert!(!is_near(&of_read[1]));
        for _ in 0..LATE {
            decodes(&core, &read, 0);
        }
        assert!(is_near(&of_read[1]));
        assert!(!of_left[1].stop.load(Ordering::SeqCst));
    }

    /// However many slides are read at once, each in its turn, they hold no more decoded than what is
    /// for all of them.
    #[rstest]
    #[case(3, 8)]
    #[case(100, 250)]
    #[case(500, 1250)]
    fn what_many_slides_decode_ahead_is_bounded(#[case] slides: usize, #[case] parts: u64) {
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let quarter = core.cache(CacheClass::Chunks).budget() / CACHE_SHARE;
        let budget = AheadBudget::new(1 << 40, 0, 64);
        let slides: Vec<Ahead> = (0..slides).map(|_| Ahead::local(&core, &budget)).collect();
        for _ in 0..3 {
            for slide in &slides {
                decodes(&core, slide, quarter / parts);
                let held = lock(&budget.shares)
                    .of
                    .values()
                    .map(|s| s.decoded)
                    .sum::<u64>();
                assert!(held <= quarter, "{held} of {quarter}");
            }
        }
    }

    /// A new run of `ahead`, once it may fetch its bytes, to leave `decoded` bytes decoded.
    fn decodes(core: &Core, ahead: &Ahead, decoded: u64) -> Arc<Going> {
        assert_eq!(ask(core, ahead, 1, decoded), Some(true));
        let state = lock(&ahead.state);
        let last = state.going.values().max_by_key(|run| run.id);
        Arc::clone(last.unwrap())
    }

    fn is_near(run: &Going) -> bool {
        lock(&run.near.0).0
    }
}
