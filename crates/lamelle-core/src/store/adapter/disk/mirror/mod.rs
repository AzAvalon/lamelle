//! The local copy of one object: a sparse file of its size, the spans of it on disk, the bytes
//! on their way there, and the fetches in progress.

#[cfg(test)]
mod tests;

use std::{
    collections::BTreeMap,
    fs::File,
    future::Future,
    ops::Range,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicU64, Ordering},
        mpsc::SendError,
    },
    task::{Context, Poll, Waker},
};

use bytes::Bytes;

use super::{
    pread::{read_file, write_all_at},
    record::{Kept, Record},
    spans::{Spans, bridged, outside},
    tier::Disk,
    writer::WRITE_COST,
};
use crate::{
    core::{cursor::saturating_usize, sync::lock},
    store::OnDisk,
};

/// `lock` for the readers of a `RwLock`: a lock that outlives a panic.
pub(super) fn read_lock<T: ?Sized>(l: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    l.read().unwrap_or_else(PoisonError::into_inner)
}

/// `lock` for the writer of a `RwLock`.
pub(super) fn write_lock<T: ?Sized>(l: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    l.write().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct Mirror {
    /// The disk tier it belongs to: its counters, its writer, its tables of objects.
    pub(super) disk: Arc<Disk>,
    pub(super) file: File,
    /// Its key, and where its bytes are: a dropped mirror (every reader of the object gone)
    /// leaves them to the objects kept.
    pub(super) key: String,
    pub(super) path: PathBuf,
    pub(super) len: u64,
    /// With `keep`: where its spans are recorded, whether some are not yet, and when they last
    /// were.
    pub(super) record: Option<Record>,
    /// Spans on disk. A direct write adds a span only after the bytes are in the file. A write
    /// handed to the disk writer lists the span first and keeps the bytes in `unwritten` until
    /// the pwrite finishes. Spans are cleared before the file is truncated. The lock is not
    /// held across that file I/O: a store's `try_get` looks at the spans to note a read, and
    /// must not wait for an eviction.
    pub(super) have: RwLock<Spans>,
    /// File writes and the eviction's truncate. Held across that I/O, never together with
    /// [`Mirror::have`] held across it.
    pub(super) file_io: Mutex<()>,
    /// Last use, on the tier's clock.
    pub(super) used: AtomicU64,
    /// Ranges being fetched, each with the signal its fetch gives when its bytes are on disk:
    /// a request overlapping one waits for it instead of downloading the same bytes (neighbouring
    /// tiles share bytes: MRXS camera images, NDPI blocks, the first tiles of a scan).
    pub(super) pending: Mutex<Vec<(Range<u64>, Arc<Signal>)>>,
    /// Bytes in `have` handed to the disk writer and not on disk yet, by offset, each with the
    /// number of its write: reads take them from here. The writer removes a piece once its
    /// pwrite is done only if it is still that write's: after an eviction, a fetch of the same
    /// range lists the same offset again, often with the same bytes (a store in memory answers
    /// with slices of one buffer), and the older write's pwrite went to the file before the
    /// truncate.
    pub(super) unwritten: Mutex<BTreeMap<u64, (u64, Bytes)>>,
    /// Writes handed to the disk writer so far: the number of the next one.
    pub(super) writes: AtomicU64,
    /// Evictions of this object so far: a read that started before one discards what it read
    /// (holes read as zeros).
    pub(super) generation: AtomicU64,
}

/// The end of a fetch that claimed some bytes (written, or failed), given once. Needs no
/// runtime: it wakes the requests waiting for those bytes through their wakers.
pub(super) struct Signal(Mutex<Option<Vec<Waker>>>);

impl Signal {
    fn new() -> Arc<Signal> {
        Arc::new(Signal(Mutex::new(Some(Vec::new()))))
    }

    /// Gives the signal: every wait on it is ready, now and later.
    fn give(&self) {
        let wakers = lock(&self.0).take();
        for w in wakers.into_iter().flatten() {
            w.wake();
        }
    }
}

/// The wait for the fetch of some bytes another request claimed: ready once that fetch ends.
pub(crate) struct Fetched(Arc<Signal>);

impl Future for Fetched {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut wakers = lock(&self.0.0);
        let Some(wakers) = wakers.as_mut() else {
            return Poll::Ready(());
        };
        if !wakers.iter().any(|w| w.will_wake(cx.waker())) {
            wakers.push(cx.waker().clone());
        }
        Poll::Pending
    }
}

/// The ranges a fetch registered as pending; dropping it (bytes written, or the fetch failed)
/// releases the requests waiting on them.
pub(crate) struct Claim {
    mirror: Arc<Mirror>,
    signal: Arc<Signal>,
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut pending = lock(&self.mirror.pending);
        pending.retain(|(_, s)| !Arc::ptr_eq(s, &self.signal));
        self.signal.give();
    }
}

/// Every reader of the object gone: its file is closed (a server opening thousands of objects
/// kept a descriptor per object for its lifetime), its spans kept for the next open of the
/// version.
impl Drop for Mirror {
    fn drop(&mut self) {
        #[cfg(test)]
        if let Some(hook) = lock(&self.disk.faults.mirror_dropped).take() {
            hook(&self.disk);
        }
        let mut all = lock(&self.disk.mirrors);
        // a mirror opened since for the key (this one was being dropped) owns the file now,
        // created anew: these bytes are gone
        if !all
            .get(&self.key)
            .is_some_and(|l| std::ptr::eq(l.mirror.as_ptr(), self))
        {
            let gone = write_lock(&self.have).bytes();
            self.disk.total.fetch_sub(gone, Ordering::Relaxed);
            return;
        }
        all.remove(&self.key);
        let spans = std::mem::take(&mut *write_lock(&self.have));
        let unrecorded = self
            .record
            .as_ref()
            .is_some_and(|r| r.dirty.load(Ordering::Relaxed));
        lock(&self.disk.kept).insert(
            self.key.clone(),
            Kept {
                file: self.path.clone(),
                spans,
                used: self.used.load(Ordering::Relaxed),
                unrecorded,
            },
        );
    }
}

impl Mirror {
    fn touch(&self) {
        self.used.store(self.disk.tick(), Ordering::Relaxed);
    }

    /// Whether all the bytes of `r` are on disk; `None` when the spans lock is busy.
    pub(crate) fn has(&self, r: &Range<u64>) -> Option<bool> {
        match self.have.try_read() {
            Ok(have) => Some(have.covers(r)),
            Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner().covers(r)),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// The bytes of `r` when all are on disk (or on their way there), waiting for the disk.
    pub(crate) fn read(&self, r: &Range<u64>) -> Option<Bytes> {
        let parts = std::slice::from_ref(r);
        self.read_parts(parts, false).ok().flatten()?.pop()
    }

    /// The bytes of each of `parts`, which one request reads, when all are on disk: counted as one
    /// hit. With `nowait`, `Err(OnDisk)` when some of them are not in memory.
    pub(crate) fn read_parts(
        &self,
        parts: &[Range<u64>],
        nowait: bool,
    ) -> Result<Option<Vec<Bytes>>, OnDisk> {
        let got: Result<Option<Vec<Bytes>>, OnDisk> =
            parts.iter().map(|r| self.read_with(r, nowait)).collect();
        let Some(got) = got? else {
            return Ok(None);
        };
        if !self.disk.owns_dir_still() {
            return Ok(None);
        }
        if !got.is_empty() {
            self.hit(got.iter().map(|b| b.len() as u64).sum());
        }
        Ok(Some(got))
    }

    /// [`Mirror::read`] of each of `ranges` without waiting for the disk: `Err(OnDisk)` for the
    /// bytes that are on disk but not all in memory (read them with [`Mirror::read`] on a thread
    /// that may block). Whether the directory is still this tier's is checked once, after the
    /// last read and before any byte is given: a tile of many small ranges pays for one check.
    pub(crate) fn read_nowait(&self, ranges: &[Range<u64>]) -> Vec<Result<Option<Bytes>, OnDisk>> {
        let mut got: Vec<_> = ranges.iter().map(|r| self.read_with(r, true)).collect();
        if got.iter().any(|g| matches!(g, Ok(Some(_)))) && !self.disk.owns_dir_still() {
            got.fill_with(|| Ok(None));
        }
        for b in got.iter().flatten().flatten() {
            self.hit(b.len() as u64);
        }
        got
    }

    /// The bytes of `r`, for [`Mirror::read`] and [`Mirror::read_nowait`]: they check that the
    /// directory is still this tier's, which this does not, before they give the bytes. A tier
    /// known to be off is not read at all.
    pub(super) fn read_with(&self, r: &Range<u64>, nowait: bool) -> Result<Option<Bytes>, OnDisk> {
        if self.disk.is_off() {
            return Ok(None);
        }
        // an inverted range holds no byte to read: a miss
        let Some(want) = r.end.checked_sub(r.start) else {
            return Ok(None);
        };
        // what is listed, and the bytes not on disk yet: taken together, then no lock while the
        // file is read (an eviction meanwhile changes the generation)
        let (pieces, generation) = {
            let have = read_lock(&self.have);
            if !have.covers(r) {
                return Ok(None);
            }
            let mut pieces: Vec<(u64, Bytes)> = Vec::new();
            if self.disk.unwritten.load(Ordering::Relaxed) > 0 {
                let unwritten = lock(&self.unwritten);
                // a piece ends inside the object (`write` cuts it there): no overflow
                pieces.extend(
                    unwritten
                        .range(..r.end)
                        .filter(|&(&o, (_, b))| o + b.len() as u64 > r.start)
                        .map(|(&o, (_, b))| (o, b.clone())),
                );
            }
            (pieces, self.generation.load(Ordering::Acquire))
        };
        if let [(o, b)] = pieces.as_slice() {
            // all of it in one piece: the piece, or a copy of its part, which may be kept much
            // longer than the piece
            if *o <= r.start && o + b.len() as u64 >= r.end {
                let part = saturating_usize(r.start - o)..saturating_usize(r.end - o);
                return Ok(Some(if part.len() == b.len() {
                    b.clone()
                } else {
                    Bytes::copy_from_slice(&b[part])
                }));
            }
        }
        // past the address space (32-bit targets): no buffer holds it, a miss
        let Ok(len) = usize::try_from(want) else {
            return Ok(None);
        };
        #[cfg(test)]
        if let Some(hook) = lock(&self.disk.faults.before_file_read).take() {
            hook(self);
        }
        let read = read_file(&self.file, len, r.start, nowait);
        #[cfg(test)]
        let read = if nowait && self.disk.faults.nowait_refused.load(Ordering::Relaxed) {
            Err(std::io::ErrorKind::Unsupported.into())
        } else {
            read
        };
        let mut buf = match read {
            Ok(Some(b)) => b,
            Ok(None) => return Err(OnDisk),
            // the read that waits tells whether the bytes are there
            Err(_) if nowait => return Err(OnDisk),
            Err(_) => return Ok(None),
        };
        if self.generation.load(Ordering::Acquire) != generation {
            // evicted while it was read: the bytes may be holes
            return Ok(None);
        }
        for (o, b) in pieces {
            let (a, z) = (o.max(r.start), (o + b.len() as u64).min(r.end));
            let at = |from: u64, to: u64| saturating_usize(to - from);
            buf[at(r.start, a)..at(r.start, z)].copy_from_slice(&b[at(o, a)..at(o, z)]);
        }
        Ok(Some(Bytes::from(buf)))
    }

    fn hit(&self, bytes: u64) {
        self.touch();
        self.disk.hits.fetch_add(1, Ordering::Relaxed);
        self.disk.hit_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    /// What a request for `r` must do: the parts to fetch itself (not on disk, not being
    /// fetched; see [`Spans::gaps`]), claimed until the [`Claim`] is dropped, and the fetches in
    /// progress to wait for (they bring the other missing bytes). Both at once: a request never
    /// waits for one fetch before starting its own.
    pub(crate) fn claim(
        self: &Arc<Self>,
        r: &Range<u64>,
        bridge: u64,
    ) -> (Vec<Range<u64>>, Option<Claim>, Vec<Fetched>) {
        let mut pending = lock(&self.pending);
        let gaps = read_lock(&self.have).gaps(r, bridge);
        let mut own: Vec<Range<u64>> = Vec::new();
        let mut waits: Vec<Arc<Signal>> = Vec::new();
        for g in gaps {
            // the gap minus the ranges other requests are fetching
            let mut cut = vec![g.clone()];
            let mut others = Vec::new();
            for (p, signal) in pending.iter() {
                if cut.iter().any(|c| p.start < c.end && c.start < p.end) {
                    cut = outside(cut, p);
                    others.push((p.start.max(g.start)..p.end.min(g.end), signal));
                }
            }
            // A few bytes on their way between two parts are fetched here too: one request, that
            // waits for no other
            let cut = bridged(cut, bridge);
            for (p, signal) in others {
                let fetched = cut.iter().any(|c| c.start <= p.start && p.end <= c.end);
                if !fetched && !waits.iter().any(|w| Arc::ptr_eq(w, signal)) {
                    waits.push(Arc::clone(signal));
                }
            }
            own.extend(cut);
        }
        // a signal given after this point is seen by these waits: it is given under `pending`
        let waits = waits.into_iter().map(Fetched).collect();
        if own.is_empty() {
            return (own, None, waits);
        }
        let signal = Signal::new();
        pending.extend(own.iter().map(|g| (g.clone(), Arc::clone(&signal))));
        let claim = Claim {
            mirror: Arc::clone(self),
            signal,
        };
        (own, Some(claim), waits)
    }

    /// Keeps bytes fetched at `offset`: hands them to the disk writer (or, past
    /// `DiskOptions::max_unwritten`, drops them), then makes room if the cache is over budget.
    pub(crate) fn write(self: &Arc<Self>, offset: u64, data: &Bytes) {
        let end = offset.saturating_add(data.len() as u64).min(self.len);
        if end <= offset {
            return;
        }
        let data = data.slice(..saturating_usize(end - offset));
        let n = data.len() as u64;
        let cost = n + WRITE_COST;
        let disk = &self.disk;
        if disk.is_off() {
            return;
        }
        let writer = disk.writer.get();
        // Admission is its own step: the spans lock stays off the file write below it.
        let queued = if writer.is_some() {
            // one counter for every object: two writers cannot both pass the cap
            match disk
                .unwritten
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |now| {
                    let next = now.saturating_add(cost);
                    (next <= disk.max_unwritten).then_some(next)
                }) {
                Ok(_) => true,
                Err(_) => {
                    // the disk is behind by `max_unwritten`: these bytes are not kept (a cache
                    // the disk cannot keep up with must not slow the reads down to its speed)
                    disk.skipped.fetch_add(n, Ordering::Relaxed);
                    return;
                }
            }
        } else {
            false
        };
        // `file_io` covers a direct file write and the span that publishes it, so an eviction
        // cannot truncate between the two. A queued write only lists here; the writer thread
        // pwrites later with no lock, and an eviction that wins first leaves those bytes
        // unlisted. The spans lock is not held across the write.
        let seq = self.writes.fetch_add(1, Ordering::Relaxed);
        // whether a longer run that is still to be written holds these bytes
        let mut held = false;
        let added = if queued {
            let _io = lock(&self.file_io);
            let mut have = write_lock(&self.have);
            if have.covers(&(offset..end)) {
                // kept already, on disk or on its way there. Listed again, a short run would
                // take the place of a longer one still in memory at its offset, and the reads
                // of the rest would find the holes of the file.
                disk.unwritten.fetch_sub(cost, Ordering::Relaxed);
                return;
            }
            let added = have.add(offset..end);
            disk.total.fetch_add(added, Ordering::Relaxed);
            // listed in `have` and in `unwritten` at once: a read sees both or neither
            let mut unwritten = lock(&self.unwritten);
            held = unwritten
                .get(&offset)
                .is_some_and(|(_, run)| run.len() >= data.len());
            if held {
                // Its start was unlisted when another write of it failed. It is written still,
                // and the reads of its rest find their bytes nowhere else.
                disk.unwritten.fetch_sub(cost, Ordering::Relaxed);
            } else {
                unwritten.insert(offset, (seq, data.clone()));
            }
            added
        } else {
            let io = lock(&self.file_io);
            if let Err(e) = self.write_file(&data, offset) {
                // an eviction, which this may start, takes `file_io`
                drop(io);
                disk.write_failed(&e);
                return;
            }
            let mut have = write_lock(&self.have);
            let added = have.add(offset..end);
            // counted under the lock: an eviction clearing this object in between would take
            // off bytes not counted yet, and the total would wrap below zero
            disk.total.fetch_add(added, Ordering::Relaxed);
            added
        };
        if let Some(tx) = writer.filter(|_| queued && !held)
            && let Err(SendError((_, offset, seq, data))) =
                tx.send((Arc::clone(self), offset, seq, data))
        {
            // the writer is gone: this one here
            self.write_out(offset, seq, &data);
        }
        self.touch();
        if let Some(r) = &self.record {
            // recorded by the tier's flush thread (it syncs the file: never on an I/O thread)
            r.dirty.store(true, Ordering::Relaxed);
        }
        if added > 0 && disk.total.load(Ordering::Relaxed) > disk.budget.load(Ordering::Relaxed) {
            disk.evict();
        }
    }

    /// Writes `data` at `offset` of the file.
    pub(super) fn write_file(&self, data: &[u8], offset: u64) -> std::io::Result<()> {
        #[cfg(test)]
        if self.disk.faults.disk_full.load(Ordering::Relaxed) {
            return Err(std::io::ErrorKind::StorageFull.into());
        }
        write_all_at(&self.file, data, offset)
    }

    /// Puts the bytes of the file on the disk itself.
    pub(super) fn sync_file(&self) -> std::io::Result<()> {
        #[cfg(test)]
        if self.disk.faults.sync_fails.swap(false, Ordering::Relaxed) {
            return Err(std::io::Error::other("told to fail"));
        }
        self.file.sync_data()
    }

    /// Drops every byte on disk (the file stays, empty and sparse; its record goes). The spans
    /// are swapped out under their lock; the file I/O happens after that lock is released, so a
    /// `try_get` noting a read does not wait on it. `file_io` keeps a write from listing new
    /// spans until the truncate has finished.
    pub(super) fn clear(&self) {
        let _io = lock(&self.file_io);
        let record = {
            let mut have = write_lock(&self.have);
            self.generation.fetch_add(1, Ordering::AcqRel);
            if let Some(r) = &self.record {
                r.dirty.store(false, Ordering::Relaxed);
            }
            let n = have.bytes();
            *have = Spans::default();
            self.disk.total.fetch_sub(n, Ordering::Relaxed);
            // what the disk writer still holds is written to the emptied file, unlisted
            lock(&self.unwritten).clear();
            self.record.as_ref().map(|r| r.path.clone())
        };
        #[cfg(test)]
        if let Some(hook) = lock(&self.disk.faults.during_evict_io).take() {
            hook(self);
        }
        if let Some(path) = record {
            let _ = std::fs::remove_file(path);
        }
        // set_len(0) frees the blocks; the holes read as zeros, but no span points at them
        let _ = self
            .file
            .set_len(0)
            .and_then(|()| self.file.set_len(self.len));
    }
}
