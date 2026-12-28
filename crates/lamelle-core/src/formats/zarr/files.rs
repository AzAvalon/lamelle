//! The files that hold the chunks of a slide, read as one blob.
//!
//! A Zarr slide is thousands of files, and only a listing or an open tells which are there. The
//! slide holds one blob for all of them ([`Files`]): each file has a window of its addresses, and
//! is opened by the first read that needs it. At the start of its window is its *record*: its
//! length, or that it is missing, then the index of a shard. The chunk index asks for records as
//! it asks for any table, so they are fetched together, bounded and kept like one.

use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    ops::Range,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
    },
};

use bytes::Bytes;
use futures_util::stream::{self, StreamExt, TryStreamExt};

use crate::{
    codecs::crc32c,
    core::{
        cursor::{saturating_usize, to_usize, wide},
        error::{CorruptKind, Error, ErrorKind, Result, StorageClass, StorageError, bail, corrupt},
        io::{
            Access, Advice, Blob, BoxFut, Dir, Entry, ProfileId, ToFetch, Version, read, read_many,
        },
        sync::lock,
    },
    formats::lazy::LazyBlob,
};

use super::level::{Keys, ShardIndex};

/// The addresses of one file, as a power of two.
const WINDOW: u32 = 40;

/// Where the bytes of a file start in its window, behind its record.
const DATA: u64 = 1 << 38;

/// Most files of a slide: a level 0 of 200,000 x 200,000 pixels in files of 256 x 256, of one
/// colour each, and the levels under it, are 2.5 million.
pub(super) const MAX_FILES: u64 = 1 << 23;

/// Most files one read asks for. Each is a request, sent even when the file is not there, and a
/// `zarr.json` of a few hundred bytes can describe a level of millions of them, which a small
/// picture of it reads whole. The largest window of the default `Limits::read_bytes` (1 GiB)
/// covers 5,625 files of 256 x 256 pixels, 16,875 with the colours apart.
///
/// The files are those of the chunks, or the shards. A shard takes more than one request: its
/// first block, which gives its length, and its index, both kept, then those of the chunks of the
/// read, merged when they are near each other. `Limits::planned_tiles` bounds the chunks.
pub(super) const MAX_READ_FILES: u64 = 1 << 16;

/// The longest file read.
const MAX_FILE: u64 = (1 << WINDOW) - DATA;

/// Files kept open. Each local file is a descriptor: a process starts with room for 64 of them, and
/// Linux stops all its threads for tens of milliseconds to make more. The file of a store is a
/// little memory.
const OPEN_LOCAL: usize = 32;
const OPEN_IN_STORE: usize = 1024;

/// Bytes of a record before the shard's index: the file's length and one, 0 for a missing file.
pub(super) const RECORD_HEAD: usize = 8;

/// The files of one level: its first file, how they are named and what their records hold.
pub(super) struct FileSet {
    pub first: u64,
    pub keys: Keys,
    pub index: Option<ShardIndex>,
}

/// Where the record of file `n` of the slide is, for a level whose shards have `index`.
pub(super) fn record_at(n: u64, index: Option<&ShardIndex>) -> Range<u64> {
    let start = n << WINDOW;
    start..start + wide(RECORD_HEAD) + index.map_or(0, ShardIndex::entry_bytes)
}

/// Where the bytes `range` of file `n` are; the file is no longer than [`MAX_FILE`].
pub(super) fn data_at(n: u64, range: &Range<u64>) -> Range<u64> {
    let start = (n << WINDOW) + DATA;
    start + range.start..start + range.end
}

/// A directory whose files are each read whole ([`Dir::open_whole`]).
struct Whole(Arc<dyn Dir>);

impl Dir for Whole {
    fn open<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<Arc<dyn Blob>>> {
        self.0.open_whole(path)
    }

    fn list<'a>(&'a self, path: &'a str, max: usize) -> BoxFut<'a, Result<Vec<Entry>>> {
        self.0.list(path, max)
    }

    fn is_dir<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<bool>> {
        self.0.is_dir(path)
    }
}

/// One file of the slide.
struct Handle {
    file: LazyBlob,
    /// The last use, by the clock of [`Files`].
    used: AtomicU64,
    /// It is the version the slide saw first.
    same: AtomicBool,
    /// Its waits counted in [`Files::waits`].
    waits: AtomicU64,
    /// What it was told last of [`Files::led`].
    led: AtomicU8,
}

/// What the scans of the slide do of the readahead, as [`Advice::Led`] says it.
const LED_UNSAID: u8 = 0;
const LED: u8 = 1;
const LED_ON: u8 = 2;
const LED_ALONE: u8 = 4;

/// The files of a slide, as one blob. It has no version: nothing says that no file of a slide
/// changed, so a slide shares no decoded chunk with another open of it. A file replaced or added
/// while the slide is open is an error once it is opened again.
pub(super) struct Files {
    dir: Arc<dyn Dir>,
    /// The same directory, for the files of one chunk.
    whole: Arc<dyn Dir>,
    /// By first file.
    sets: Vec<FileSet>,
    count: u64,
    profile: ProfileId,
    /// Most files kept open, and opened at once.
    most: usize,
    open: Mutex<HashMap<u32, Arc<Handle>>>,
    clock: AtomicU64,
    waits: AtomicU64,
    led: AtomicU8,
    /// What each file was when it was first opened ([`mark`]), by pages of [`PAGE`] files made
    /// when they are first needed; 0 for a file not opened yet.
    seen: Vec<OnceLock<Box<[AtomicU32]>>>,
    /// The record of a missing file, all zeros, as long as the longest of the slide: one for all
    /// of them, as that of a shard takes up to 16 MiB.
    missing: OnceLock<Bytes>,
}

const PAGE: usize = 4096;

/// The mark of a missing file.
const MISSING: u32 = 1;

/// The version of an open file, in few bytes.
fn mark(blob: &dyn Blob) -> u32 {
    let mut h = DefaultHasher::new();
    (blob.len(), blob.version()).hash(&mut h);
    let [a, b, c, d, ..] = h.finish().to_le_bytes();
    u32::from_le_bytes([a, b, c, d]).max(MISSING + 1)
}

/// The ranges of one file among those of a batch.
struct Part {
    file: u32,
    /// Which of the batch.
    asked: Vec<usize>,
    /// Relative to the file's window.
    ranges: Vec<Range<u64>>,
}

impl Files {
    /// The files of `sets` (`count` in all), which `dir` holds.
    pub fn new(
        dir: Arc<dyn Dir>,
        is_local: bool,
        sets: Vec<FileSet>,
        count: u64,
        profile: ProfileId,
    ) -> Files {
        let pages = saturating_usize(count.min(MAX_FILES)).div_ceil(PAGE);
        Files {
            whole: Arc::new(Whole(Arc::clone(&dir))),
            dir,
            sets,
            count,
            profile,
            most: if is_local { OPEN_LOCAL } else { OPEN_IN_STORE },
            open: Mutex::default(),
            clock: AtomicU64::new(0),
            waits: AtomicU64::new(0),
            led: AtomicU8::new(LED_UNSAID),
            seen: (0..pages).map(|_| OnceLock::new()).collect(),
            missing: OnceLock::new(),
        }
    }

    /// File `n`, if it is among those kept open.
    fn kept(&self, n: u32) -> Option<Arc<Handle>> {
        let handle = Arc::clone(lock(&self.open).get(&n)?);
        handle.used.store(self.tick(), Ordering::Relaxed);
        Some(handle)
    }

    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed)
    }

    /// The set of file `n`.
    fn set(&self, n: u32) -> Result<&FileSet> {
        let at = self.sets.partition_point(|s| s.first <= u64::from(n));
        at.checked_sub(1)
            .and_then(|i| self.sets.get(i))
            .filter(|_| u64::from(n) < self.count)
            .ok_or_else(|| corrupt(CorruptKind::OutOfRange, format!("Zarr: no file {n}")))
    }

    /// File `n`, kept open from now on; the files used least recently make room for it.
    fn handle(&self, n: u32) -> Result<Arc<Handle>> {
        if let Some(handle) = self.kept(n) {
            return Ok(handle);
        }
        let set = self.set(n)?;
        let path = set.keys.path(u64::from(n) - set.first);
        let dir = if set.index.is_some() {
            &self.dir
        } else {
            &self.whole
        };
        let new = Arc::new(Handle {
            file: LazyBlob::new(Arc::clone(dir), path, self.profile),
            used: AtomicU64::new(self.tick()),
            same: AtomicBool::new(false),
            waits: AtomicU64::new(0),
            led: AtomicU8::new(LED_UNSAID),
        });
        let mut dropped = Vec::new();
        let mut open = lock(&self.open);
        let handle = Arc::clone(open.entry(n).or_insert(new));
        if open.len() > self.most {
            let mut by_use: Vec<(u64, u32)> = open
                .iter()
                .map(|(&n, h)| (h.used.load(Ordering::Relaxed), n))
                .collect();
            by_use.sort_unstable();
            // several at once: the next opens find room
            for (_, old) in by_use.into_iter().take(1 + self.most / 8) {
                if old != n {
                    dropped.extend(open.remove(&old));
                }
            }
        }
        // closed without the lock
        drop(open);
        drop(dropped);
        Ok(handle)
    }

    /// What file `n` was first, or is from now on.
    fn first_mark(&self, n: u32, now: u32) -> u32 {
        let n = saturating_usize(n);
        let page = self.seen.get(n / PAGE).map(|page| {
            page.get_or_init(|| (0..PAGE).map(|_| AtomicU32::new(0)).collect::<Box<[_]>>())
        });
        let Some(first) = page.and_then(|page| page.get(n % PAGE)) else {
            return now;
        };
        match first.compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => now,
            Err(first) => first,
        }
    }

    /// The open file `n`, `None` when it is missing.
    ///
    /// # Errors
    ///
    /// It cannot be opened, or is not what it was when the slide first opened it.
    async fn opened(&self, n: u32, handle: &Handle) -> Result<Option<Arc<dyn Blob>>> {
        let file = match handle.file.opened().await {
            Ok(file) => Some(file),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        if !handle.same.load(Ordering::Relaxed) {
            let now = file.as_ref().map_or(MISSING, |f| mark(f.as_ref()));
            if self.first_mark(n, now) != now {
                let set = self.set(n)?;
                let path = set.keys.path(u64::from(n) - set.first);
                return Err(Error::Storage(StorageError::of(
                    StorageClass::Changed,
                    &path,
                )));
            }
            handle.same.store(true, Ordering::Relaxed);
        }
        if let Some(file) = &file {
            self.lead(handle, file.as_ref());
        }
        Ok(file)
    }

    /// Tells an open file what [`Advice::Led`] last said.
    fn lead(&self, handle: &Handle, file: &dyn Blob) {
        let led = self.led.load(Ordering::Relaxed);
        if led != LED_UNSAID && handle.led.swap(led, Ordering::Relaxed) != led {
            file.advise(Advice::Led {
                on: led & LED_ON != 0,
                alone: led & LED_ALONE != 0,
            });
        }
    }

    /// Counts the waits of a file since the last count.
    fn count_waits(&self, handle: &Handle) {
        let now = handle.file.store_waits();
        let before = handle.waits.fetch_max(now, Ordering::Relaxed);
        self.waits
            .fetch_add(now.saturating_sub(before), Ordering::Relaxed);
    }

    /// The record of a missing file, `size` bytes: that of one of the sets.
    fn missing(&self, size: usize) -> Result<Bytes> {
        let entries = |set: &FileSet| set.index.as_ref().map_or(0, ShardIndex::entry_bytes);
        let longest = RECORD_HEAD + to_usize(self.sets.iter().map(entries).max().unwrap_or(0))?;
        let zeros = self.missing.get_or_init(|| vec![0; longest].into());
        Ok(zeros.slice(..size.min(longest)))
    }

    /// The record of file `n`, of the set `set`.
    async fn record(&self, set: &FileSet, file: Option<&dyn Blob>) -> Result<Bytes> {
        let entries = set.index.as_ref().map_or(0, ShardIndex::entry_bytes);
        let size = RECORD_HEAD + to_usize(entries)?;
        let Some(file) = file else {
            return self.missing(size);
        };
        let len = file.len();
        if len > MAX_FILE {
            bail!(
                OutOfRange,
                "Zarr: a file of {len} bytes, more than {MAX_FILE}"
            );
        }
        let mut record = Vec::with_capacity(size);
        record.extend_from_slice(&(len + 1).to_le_bytes());
        if let Some(index) = &set.index {
            let stored = index.stored_bytes();
            let Some(last) = len.checked_sub(stored) else {
                bail!(
                    Truncated,
                    "Zarr: a shard of {len} bytes, whose index takes {stored}"
                );
            };
            let at = if index.at_start { 0 } else { last };
            let bytes = read(file, at..at + stored, Access::Metadata).await?;
            let entries = if index.has_checksum {
                crc32c::verified(&bytes)
            } else {
                Some(&bytes[..])
            };
            let Some(entries) = entries else {
                bail!(
                    Inconsistent,
                    "Zarr: the index of a shard is not the one its checksum (CRC-32C) was made of"
                );
            };
            record.extend_from_slice(entries);
        }
        Ok(record.into())
    }

    /// The bytes of the ranges of one file.
    async fn read_part(&self, part: &Part, why: Access) -> Result<Vec<Bytes>> {
        let handle = self.handle(part.file)?;
        let file = self.opened(part.file, &handle).await?;
        let got = self.read_opened(part, file.as_deref(), why).await;
        self.count_waits(&handle);
        got
    }

    async fn read_opened(
        &self,
        part: &Part,
        file: Option<&dyn Blob>,
        why: Access,
    ) -> Result<Vec<Bytes>> {
        let of_data = |r: &Range<u64>| Some(r.start.checked_sub(DATA)?..r.end.checked_sub(DATA)?);
        if let Some(ranges) = part.ranges.iter().map(of_data).collect::<Option<Vec<_>>>() {
            let Some(file) = file else {
                bail!(OutOfRange, "Zarr: bytes of a missing file");
            };
            return read_many(file, &ranges, why).await;
        }
        // records are asked for alone, whole, one a file
        let set = self.set(part.file)?;
        let record = self.record(set, file).await?;
        part.ranges
            .iter()
            .map(|r| {
                let whole = r.start == 0 && r.end == wide(record.len());
                whole.then(|| record.clone()).ok_or_else(|| {
                    corrupt(CorruptKind::OutOfRange, "Zarr: a part of a file's record")
                })
            })
            .collect()
    }

    /// The bytes of the ranges of one file, for speculation. Opening a file is a request of a read:
    /// one that is not open is left to it.
    async fn read_spare(&self, part: &Part, why: Access) -> Result<Vec<Bytes>> {
        let (handle, ranges) = self.data_of(part).ok_or(Error::NotAdmitted)?;
        let got = handle.file.get_spare(&ranges, why).await;
        self.count_waits(&handle);
        got
    }

    /// The answers of `reads`, one a file, as many at once as files are kept open.
    async fn all(&self, reads: Vec<BoxFut<'_, Result<Vec<Bytes>>>>) -> Result<Vec<Vec<Bytes>>> {
        stream::iter(reads).buffered(self.most).try_collect().await
    }

    /// The ranges of a batch by file. Ranges of no bytes, a part of a chunk that is not stored,
    /// need none.
    fn parts(ranges: &[Range<u64>]) -> Result<Vec<Part>> {
        let mut parts: Vec<Part> = Vec::new();
        // the place in `parts` of the files met, when they are many
        let mut at: HashMap<u32, usize> = HashMap::new();
        for (i, r) in ranges.iter().enumerate().filter(|(_, r)| !r.is_empty()) {
            let window = r.start >> WINDOW;
            let base = window << WINDOW;
            let file = u32::try_from(window).ok();
            let Some(file) = file.filter(|_| (r.end - 1) >> WINDOW == window) else {
                bail!(OutOfRange, "Zarr: a range over two files");
            };
            let k = match parts.last() {
                Some(last) if last.file == file => parts.len() - 1,
                _ => *at.entry(file).or_insert(parts.len()),
            };
            if k == parts.len() {
                parts.push(Part {
                    file,
                    asked: Vec::new(),
                    ranges: Vec::new(),
                });
            }
            if let Some(part) = parts.get_mut(k) {
                part.asked.push(i);
                part.ranges.push(r.start - base..r.end - base);
            }
        }
        Ok(parts)
    }

    /// The answers of `parts` in the order of a batch of `n` ranges.
    fn in_order(n: usize, parts: &[Part], got: Vec<Vec<Bytes>>) -> Vec<Bytes> {
        let mut out = vec![Bytes::new(); n];
        for (part, got) in parts.iter().zip(got) {
            for (&i, bytes) in part.asked.iter().zip(got) {
                if let Some(slot) = out.get_mut(i) {
                    *slot = bytes;
                }
            }
        }
        out
    }

    /// The open files the data ranges of `parts` are of, with those ranges in the file.
    fn data_of(&self, part: &Part) -> Option<(Arc<Handle>, Vec<Range<u64>>)> {
        let ranges = part
            .ranges
            .iter()
            .map(|r| Some(r.start.checked_sub(DATA)?..r.end.checked_sub(DATA)?))
            .collect::<Option<Vec<_>>>()?;
        let handle = self.kept(part.file)?;
        // a range past the end of the file is left to `get`, which says so
        let is_ready = handle.same.load(Ordering::Relaxed)
            && ranges.iter().all(|r| r.end <= handle.file.len());
        is_ready.then_some((handle, ranges))
    }
}

impl Blob for Files {
    fn len(&self) -> u64 {
        self.count << WINDOW
    }

    fn version(&self) -> Option<Version> {
        None
    }

    fn try_get(&self, range: Range<u64>) -> Option<Bytes> {
        self.try_get_batch(std::slice::from_ref(&range), Access::Tiles)
            .pop()?
    }

    fn try_get_batch(&self, ranges: &[Range<u64>], why: Access) -> Vec<Option<Bytes>> {
        let mut out: Vec<Option<Bytes>> = ranges
            .iter()
            .map(|r| r.is_empty().then(Bytes::new))
            .collect();
        for part in Files::parts(ranges).unwrap_or_default() {
            let Some((handle, ranges)) = self.data_of(&part) else {
                continue;
            };
            let got = handle.file.try_get_batch(&ranges, why);
            self.count_waits(&handle);
            for (&i, bytes) in part.asked.iter().zip(got) {
                if let Some(slot) = out.get_mut(i) {
                    *slot = bytes;
                }
            }
        }
        out
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], why: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            let parts = Files::parts(ranges)?;
            let got = match &parts[..] {
                [one] => vec![self.read_part(one, why).await?],
                _ => {
                    let reads = parts
                        .iter()
                        .map(|part| -> BoxFut<'_, _> { Box::pin(self.read_part(part, why)) });
                    self.all(reads.collect()).await?
                }
            };
            Ok(Files::in_order(ranges.len(), &parts, got))
        })
    }

    fn get_spare<'a>(
        &'a self,
        ranges: &'a [Range<u64>],
        why: Access,
    ) -> BoxFut<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            let parts = Files::parts(ranges)?;
            let reads = parts
                .iter()
                .map(|part| -> BoxFut<'_, _> { Box::pin(self.read_spare(part, why)) });
            let got = self.all(reads.collect()).await?;
            Ok(Files::in_order(ranges.len(), &parts, got))
        })
    }

    fn to_fetch(&self, ranges: &[Range<u64>]) -> ToFetch {
        let parts = Files::parts(ranges).unwrap_or_default();
        parts
            .iter()
            .filter_map(|part| self.data_of(part))
            .map(|(handle, ranges)| handle.file.to_fetch(&ranges))
            .fold(ToFetch::default(), ToFetch::plus)
    }

    fn store_waits(&self) -> u64 {
        self.waits.load(Ordering::Relaxed)
    }

    fn advise(&self, advice: Advice) {
        match advice {
            Advice::Led { on, alone } => {
                let led = LED | if on { LED_ON } else { 0 } | if alone { LED_ALONE } else { 0 };
                self.led.store(led, Ordering::Relaxed);
            }
            Advice::WillNeed(ranges) => {
                for part in Files::parts(&ranges).unwrap_or_default() {
                    if let Some((handle, ranges)) = self.data_of(&part) {
                        handle.file.advise(Advice::WillNeed(ranges));
                    }
                }
            }
            // each file is given its profile when it is opened; a scan reads one after another
            Advice::Profile(_) | Advice::Sequential => {}
        }
    }
}
