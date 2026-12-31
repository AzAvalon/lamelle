//! The driver registry: what a probe sees, what an open reaches, and the open that tries the
//! drivers in detection order.

use std::{
    collections::HashMap,
    ops::Range,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use bytes::Bytes;
use futures_util::future::join_all;

#[cfg(test)]
use std::sync::LazyLock;

#[cfg(test)]
use crate::core::source::Container;
use crate::core::{
    error::{CorruptKind, Error, ErrorKind, Limit, Result, corrupt, exceeded},
    io::{
        Access, Advice, Blob, BoxFut, Dir, Entry, MaybeSend, ProfileId, ToFetch, Version,
        path::{jail, join, parent},
        read, read_many,
    },
    limits::Limits,
    pixel::SampleLayout,
    source::{BlobId, ImageDesc, Plane, SlideDesc, SlideIdentity},
    sync::lock,
};

#[cfg(feature = "fuzzing")]
use super::Sample;
use super::{
    Format, FormatInfo, FormatOptions, Paths, SlideParts, aperio, argos, bif,
    check::{MAX_METADATA, check_levels},
    czi, dicom, generic_tiff, huron, isyntax, kfb,
    lazy::{LazyBlob, lasting},
    leica, mrxs, ndpi, ome_tiff, philips_tiff,
    tiff::{Ifd, Tiff},
    trestle, vms, vsi, zarr,
};

/// A [`Format`] as the registry holds it, its type erased.
pub(crate) trait Driver: Send + Sync + 'static {
    fn info(&self) -> &'static FormatInfo;
    /// The slide of `o`, `None` when it is not of this format.
    fn open<'a>(&'a self, o: &'a Opening<'a>) -> BoxFut<'a, Result<Option<SlideDesc>>>;
}

impl<F: Format> Driver for F {
    fn info(&self) -> &'static FormatInfo {
        &F::INFO
    }

    fn open<'a>(&'a self, o: &'a Opening<'a>) -> BoxFut<'a, Result<Option<SlideDesc>>> {
        Box::pin(async move {
            let Some(found) = F::probe(&o.probe).await? else {
                return Ok(None);
            };
            let cx = o.context(F::INFO.profile);
            let parts = F::open(&cx, found).await?;
            o.describe(&F::INFO, cx, parts).map(Some)
        })
    }
}

/// The drivers, in detection order (OpenSlide's precedence; KFB, which OpenSlide does not
/// read, before TIFF):
///
/// 1. a directory: OME-Zarr (its `zarr.json` too; OpenSlide does not read it), unless it
///    holds DICOM files, then DICOM series;
/// 2. MRXS (path and companion directory);
/// 3. VSI (extension);
/// 4. DICOM (Part 10 magic);
/// 5. VMS (key file);
/// 6. iSyntax (head);
/// 7. CZI (head);
/// 8. KFB (head; OpenSlide does not read it);
/// 9. TIFF: NDPI, Trestle, Leica SCN, Aperio, Huron, BIF, Philips, ARGOS, OME-TIFF, generic.
///
/// DICOM is two drivers: a directory first, a file by its magic after VSI.
pub(crate) fn drivers() -> &'static [&'static dyn Driver] {
    &[
        // before the driver that claims every directory
        &zarr::Zarr,
        &dicom::DicomSeries,
        &mrxs::Mirax,
        &vsi::Vsi,
        &dicom::Dicom,
        &vms::Vms,
        &isyntax::Isyntax,
        &czi::Czi,
        &kfb::Kfb,
        &ndpi::Ndpi,
        &trestle::Trestle,
        &leica::Leica,
        &aperio::Aperio,
        &huron::Huron,
        &bif::Bif,
        &philips_tiff::Philips,
        &argos::Argos,
        &ome_tiff::OmeTiff,
        &generic_tiff::GenericTiff,
    ]
}

/// The driver and the sample of the fuzz target `target` (`crate::fuzzing`).
#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_driver(target: &str) -> Option<(&'static dyn Driver, &'static Sample)> {
    drivers().iter().find_map(|&d| {
        let sample = d.info().samples.iter().find(|s| s.0 == target)?;
        Some((d, sample))
    })
}

/// Bytes of the main file every probe sees without awaiting.
const HEAD: u64 = 64 << 10;

/// Reads of bytes already held (a mapped file, a warm cache) an open may make for each of its
/// [`Limits::open_requests`]. A whole open of a real slide in local files makes 47 at most (28
/// slides of 15 formats), so one request's worth covers it: only a walk that does not end meets
/// this bound.
const HELD_READS: u64 = 64;

/// The requests of one open, against [`Limits::open_requests`]: a hostile file cannot make an
/// open walk forever, even one of a local file, whose reads wait for nothing.
struct Requests {
    /// Requests awaited.
    made: AtomicU64,
    /// Reads answered from bytes already held.
    held: AtomicU64,
    max: Limits,
}

impl Requests {
    fn new(max: &Limits) -> Requests {
        Requests {
            made: AtomicU64::new(0),
            held: AtomicU64::new(0),
            max: *max,
        }
    }

    /// Counts a read of bytes already held; whether it is still free, or a request as any other.
    fn free(&self) -> bool {
        let free = self.max.open_requests.saturating_mul(HELD_READS);
        self.held.fetch_add(1, Ordering::Relaxed) < free
    }

    fn charge(&self) -> Result<()> {
        let n = self.made.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        self.max.within(Limit::OpenRequests, n)
    }
}

/// A blob of the slide as the drivers see it during the open: each awaited fetch is counted.
/// A read of what it already holds (`try_get`) costs nothing up to a bound, then is a request.
struct Counted {
    inner: Arc<dyn Blob>,
    requests: Arc<Requests>,
}

impl Blob for Counted {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn version(&self) -> Option<Version> {
        self.inner.version()
    }

    fn try_get(&self, range: Range<u64>) -> Option<Bytes> {
        self.requests
            .free()
            .then(|| self.inner.try_get(range))
            .flatten()
    }

    fn try_get_batch(&self, ranges: &[Range<u64>], why: Access) -> Vec<Option<Bytes>> {
        if self.requests.free() {
            self.inner.try_get_batch(ranges, why)
        } else {
            vec![None; ranges.len()]
        }
    }

    fn place(&self) -> Option<String> {
        self.inner.place()
    }

    fn kept_table(&self, name: &str) -> Option<Bytes> {
        self.inner.kept_table(name)
    }

    fn keep_table(&self, name: &str, table: &dyn Fn() -> Bytes) {
        self.inner.keep_table(name, table);
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], why: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            self.requests.charge()?;
            self.inner.get(ranges, why).await
        })
    }

    fn get_spare<'a>(
        &'a self,
        ranges: &'a [Range<u64>],
        why: Access,
    ) -> BoxFut<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            self.requests.charge()?;
            self.inner.get_spare(ranges, why).await
        })
    }

    fn to_fetch(&self, ranges: &[Range<u64>]) -> ToFetch {
        self.inner.to_fetch(ranges)
    }

    fn store_waits(&self) -> u64 {
        self.inner.store_waits()
    }

    fn advise(&self, advice: Advice) {
        self.inner.advise(advice);
    }

    fn fetch_ahead(&self, ranges: Vec<Range<u64>>) -> Option<Box<dyn MaybeSend>> {
        self.inner.fetch_ahead(ranges)
    }
}

/// What a probe sees: the path, whether it is a directory, the main file and its head, the
/// TIFF directories parsed once for every TIFF driver, and the slide's directory for companion
/// files.
pub(crate) struct Probe<'a> {
    path: &'a str,
    is_dir: bool,
    main: Option<Arc<dyn Blob>>,
    head: Bytes,
    limits: &'a Limits,
    dir: &'a dyn Dir,
    requests: Arc<Requests>,
    tiff: OnceLock<Option<Arc<Tiff>>>,
    /// TIFF strings asked for, by directory and tag.
    strings: Mutex<Strings>,
    /// The companion files `exists` found, opened, by path: the open takes them instead of
    /// opening them again.
    found: Mutex<Found>,
    /// The directories `list` listed, by path: the open does not list them again.
    listed: Mutex<Listed>,
}

/// Companion files opened by a probe, by path.
type Found = HashMap<String, Arc<dyn Blob>>;

/// Directories listed by a probe, by path.
type Listed = HashMap<String, Vec<Entry>>;

/// TIFF strings by directory and tag; `None`: not in the file.
type Strings = HashMap<(usize, u16), Option<Arc<str>>>;

#[allow(dead_code, reason = "not every driver probes with each of these")]
impl Probe<'_> {
    pub fn path(&self) -> &str {
        self.path
    }

    pub fn is_dir(&self) -> bool {
        self.is_dir
    }

    /// The first `min(len, 64 KiB)` bytes of the main file; empty for a directory.
    pub fn head(&self) -> &[u8] {
        &self.head
    }

    pub fn main(&self) -> Option<&Arc<dyn Blob>> {
        self.main.as_ref()
    }

    pub fn limits(&self) -> &Limits {
        self.limits
    }

    /// The TIFF directories of the main file, `None` when it is not a TIFF. Parsed on the first
    /// call, then shared by every TIFF driver; a driver keeps the `Arc` in what it found.
    pub async fn tiff(&self) -> Result<Option<&Arc<Tiff>>> {
        if let Some(t) = self.tiff.get() {
            return Ok(t.as_ref());
        }
        let parsed = match &self.main {
            Some(main) => Tiff::open(main.as_ref(), self.limits).await?.map(Arc::new),
            None => None,
        };
        Ok(self.tiff.get_or_init(|| parsed).as_ref())
    }

    /// [`Probe::tiff`] and its first directory, unless the file is an NDPI, whose directories use
    /// a dialect of their own: its driver, before every other TIFF driver, is the only one to
    /// read them.
    ///
    /// # Errors
    ///
    /// The file cannot be read, or is a TIFF without directories.
    pub async fn plain_tiff(&self) -> Result<Option<(&Arc<Tiff>, &Ifd)>> {
        match self.tiff().await? {
            Some(tiff) if !tiff.is_ndpi() => match tiff.ifds.first() {
                Some(first) => Ok(Some((tiff, first))),
                None => Err(corrupt(CorruptKind::Other, "TIFF without images")),
            },
            _ => Ok(None),
        }
    }

    /// The string of `tag` in TIFF directory `ifd`, `None` when the file is no TIFF, has no such
    /// directory or no such tag. Read once, then shared by every TIFF driver that asks.
    pub async fn tiff_string(&self, ifd: usize, tag: u16) -> Result<Option<Arc<str>>> {
        if let Some(s) = lock(&self.strings).get(&(ifd, tag)) {
            return Ok(s.clone());
        }
        let found = match (self.tiff().await?, &self.main) {
            (Some(tiff), Some(main)) => match tiff.ifds.get(ifd) {
                Some(d) => tiff.string(main.as_ref(), d, tag).await?.map(Arc::from),
                None => None,
            },
            _ => None,
        };
        lock(&self.strings).insert((ifd, tag), found.clone());
        Ok(found)
    }

    /// Whether the companion file `rel` (relative to the slide's directory) exists. Asking is a
    /// request of the open.
    pub async fn exists(&self, rel: &str) -> Result<bool> {
        let path = companion(self.path, rel)?;
        if lock(&self.found).contains_key(&path) {
            return Ok(true);
        }
        self.requests.charge()?;
        match self.dir.open(&path).await {
            Ok(b) => {
                lock(&self.found).insert(path, b);
                Ok(true)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Keeps the main file for the open, which asks for it by its name as for any other file.
    pub fn keep_main(&self) {
        if let Some(main) = &self.main {
            lock(&self.found).insert(self.path.to_string(), Arc::clone(main));
        }
    }

    /// Whether the companion file `rel` is one a probe or the open found and opened: no request.
    pub fn is_found(&self, rel: &str) -> bool {
        companion(self.path, rel).is_ok_and(|path| lock(&self.found).contains_key(&path))
    }

    /// Whether the first bytes of the companion file `rel`, `head` at most, are those `is_sought`
    /// says. That file stays open for the open, which does not ask for it again; another is closed.
    /// As with [`OpenCtx::sniff`], it is no request of the open.
    ///
    /// # Errors
    ///
    /// As [`OpenCtx::sniff`].
    pub async fn sniff(
        &self,
        rel: &str,
        head: u64,
        is_sought: impl Fn(&[u8]) -> bool,
    ) -> Result<bool> {
        let path = companion(self.path, rel)?;
        let blob = self.dir.open(&path).await?;
        let first = read(blob.as_ref(), 0..blob.len().min(head), Access::Metadata).await?;
        let is_sought = is_sought(&first);
        if is_sought {
            lock(&self.found).insert(path, blob);
        }
        Ok(is_sought)
    }

    /// The entries below `rel`, as [`OpenCtx::list`], which does not ask for them again.
    ///
    /// # Errors
    ///
    /// As [`OpenCtx::list`].
    pub async fn list(&self, rel: &str) -> Result<Vec<Entry>> {
        let path = beside(self.path, rel)?;
        if let Some(entries) = lock(&self.listed).get(&path) {
            return Ok(entries.clone());
        }
        self.requests.charge()?;
        let entries = self.dir.list(&path, LIST_MAX).await?;
        lock(&self.listed).insert(path, entries.clone());
        Ok(entries)
    }
}

/// `rel` beside the slide at `path`: in the directory holding it, jailed.
fn companion(path: &str, rel: &str) -> Result<String> {
    if rel.is_empty() {
        return Err(corrupt(CorruptKind::PathOutside, "an empty companion path"));
    }
    Ok(join(parent(path), jail(rel)?))
}

/// The directory `rel` beside the slide at `path`, jailed; empty, the one that holds the slide.
fn beside(path: &str, rel: &str) -> Result<String> {
    if rel.is_empty() {
        Ok(parent(path).to_string())
    } else {
        companion(path, rel)
    }
}

/// Entries a companion listing returns at most.
const LIST_MAX: usize = 10_000;

/// One blob of the slide during the open: what the drivers read through (each awaited fetch
/// counted, except for derived blobs), and the blob the slide reads after the open.
struct Held {
    view: Arc<dyn Blob>,
    blob: Arc<dyn Blob>,
}

/// A companion file opened by [`OpenCtx::sniff`] and not held by the slide: dropped, it is
/// closed.
pub(crate) struct Loose(Held);

impl Loose {
    /// The file as the open reads it: each awaited read a request of the open.
    pub fn view(&self) -> Arc<dyn Blob> {
        Arc::clone(&self.0.view)
    }
}

/// Whether an error reading one of several files of a slide (a sibling of a DICOM series, a
/// stack of a VSI) fails the open rather than skips that file: the storage failing (no file
/// descriptor left, a fault of the disk, a failed request, a file replaced since it was opened:
/// the file may read next time), a limit passed, or the open cancelled. A file that is gone,
/// refused, of another format or damaged is skipped. Skipping a file the storage could not read
/// would open the slide without one of its levels, and say nothing.
pub(crate) fn fails_the_open(e: &Error) -> bool {
    match e {
        Error::Shared(e) => fails_the_open(e),
        Error::LimitExceeded { .. } | Error::Cancelled | Error::NotAdmitted => true,
        e => e.storage_failed(),
    }
}

/// Whether an error reading a part of the slide's main file (a directory of a TIFF) fails the open
/// rather than leaves that part out: every error that does not say the part is damaged or not
/// supported. The file was there when the open began, so one that is gone or refused in the
/// middle of the open (credentials that expire) is a failure of the storage too, unlike a
/// sibling file ([`fails_the_open`]).
pub(crate) fn main_file_fails_the_open(e: &Error) -> bool {
    fails_the_open(e) || !matches!(e.kind(), ErrorKind::BadInput | ErrorKind::Unsupported)
}

/// A part of the slide's main file the slide can do without, `None` when it is damaged or not
/// read. A part the storage failed to give fails the open instead ([`main_file_fails_the_open`]):
/// the slide would open without it, and say nothing.
pub(crate) fn optional<T>(part: Result<T>) -> Result<Option<T>> {
    match part {
        Ok(part) => Ok(Some(part)),
        Err(e) if main_file_fails_the_open(&e) => Err(e),
        Err(_) => Ok(None),
    }
}

/// What a driver's open reaches: the limits, the slide's directory, and the blobs of the slide,
/// each awaited read counted against [`Limits::open_requests`].
pub(crate) struct OpenCtx<'a> {
    limits: &'a Limits,
    dir: &'a dyn Dir,
    path: &'a str,
    requests: Arc<Requests>,
    profile: ProfileId,
    /// How [`OpenCtx::open_lazy`] opens its files.
    lazy: LazyFiles,
    /// Every blob, in [`BlobId`] order: the main file, then the files opened and the blobs
    /// derived, in the order the driver asked for them.
    held: Mutex<Vec<Held>>,
    /// The TIFF strings the probes read, and those the open reads: each read once.
    strings: Mutex<Strings>,
    /// The companion files the probes opened, taken by the open's first `open` of each.
    found: Mutex<Found>,
    /// The directories the probes listed, taken by the open's first `list` of each.
    listed: Mutex<Listed>,
    options: &'a FormatOptions,
    /// Bytes of the tables the open holds.
    tables: AtomicU64,
}

#[allow(dead_code, reason = "not every driver opens with each of these")]
impl OpenCtx<'_> {
    /// Charges `bytes` more of the tables the slide holds from its open, before they are
    /// allocated: one budget for all its files and levels.
    ///
    /// # Errors
    ///
    /// They would take more than [`Limits::tile_table_bytes`].
    pub fn charge_table(&self, bytes: u64) -> Result<()> {
        let add = |held: u64| Some(held.saturating_add(bytes));
        let held = self
            .tables
            .try_update(Ordering::Relaxed, Ordering::Relaxed, add)
            .unwrap_or(u64::MAX);
        self.limits
            .within(Limit::TileTableBytes, held.saturating_add(bytes))
    }

    pub fn limits(&self) -> &Limits {
        self.limits
    }

    /// The main file.
    pub fn main(&self) -> BlobId {
        BlobId(0)
    }

    /// The blob `id`, as the open reads it.
    ///
    /// # Errors
    ///
    /// `id` was not given by this context.
    pub fn blob(&self, id: BlobId) -> Result<Arc<dyn Blob>> {
        usize::try_from(id.0)
            .ok()
            .and_then(|i| lock(&self.held).get(i).map(|h| Arc::clone(&h.view)))
            .ok_or_else(|| {
                corrupt(
                    CorruptKind::OutOfRange,
                    format!("blob {} is not one of this slide's blobs", id.0),
                )
            })
    }

    /// The string of `tag` in directory `ifd` of the main file's `tiff`, as
    /// [`Probe::tiff_string`] reads it: a string a probe read is not read again.
    ///
    /// # Errors
    ///
    /// The read fails, or the tag is past `tag_bytes`.
    pub async fn tiff_string(&self, tiff: &Tiff, ifd: usize, tag: u16) -> Result<Option<Arc<str>>> {
        if let Some(s) = lock(&self.strings).get(&(ifd, tag)) {
            return Ok(s.clone());
        }
        let found = match tiff.ifds.get(ifd) {
            Some(d) => {
                let main = self.blob(self.main())?;
                tiff.string(main.as_ref(), d, tag).await?.map(Arc::from)
            }
            None => None,
        };
        lock(&self.strings).insert((ifd, tag), found.clone());
        Ok(found)
    }

    /// Adds a blob; its id.
    fn hold(&self, held: Held) -> BlobId {
        let mut all = lock(&self.held);
        all.push(held);
        // a slide has a handful of blobs; `open_requests` bounds the opens
        BlobId(u32::try_from(all.len() - 1).unwrap_or(u32::MAX))
    }

    /// Opens the companion file `rel`, relative to the slide's directory and jailed in it. The
    /// open is a request; the blob gets the slide's fetch profile.
    ///
    /// # Errors
    ///
    /// `rel` leaves the directory, the file cannot be opened, or the open passes
    /// `open_requests`.
    pub async fn open(&self, rel: &str) -> Result<BlobId> {
        let held = self.opened(rel).await?;
        Ok(self.hold(held))
    }

    /// The companion file `rel`, opened and not held yet.
    async fn opened(&self, rel: &str) -> Result<Held> {
        let path = companion(self.path, rel)?;
        let found = lock(&self.found).remove(&path);
        let blob = match found {
            // its request was the probe's
            Some(b) => b,
            None => {
                self.requests.charge()?;
                self.dir.open(&path).await?
            }
        };
        blob.advise(Advice::Profile(self.profile));
        let view = Arc::new(Counted {
            inner: Arc::clone(&blob),
            requests: Arc::clone(&self.requests),
        });
        Ok(Held { view, blob })
    }

    /// The companion file `rel` (relative to the slide's directory, jailed in it), opened by
    /// the first read of it after the open; until then it costs no request and has no version
    /// (the slide's identity is then its own). Local files are opened now, as
    /// [`OpenCtx::open`]: their versions name the slide; one that fails for a passing reason
    /// (an I/O error, such as no file descriptor left) is opened by its first read instead, as
    /// a later read would open it again anyway. A read of it during the open opens it and
    /// counts as one request.
    ///
    /// # Errors
    ///
    /// `rel` leaves the directory; when opened now, as [`OpenCtx::open`] for an error that
    /// says something of the file (missing, damaged) or for `open_requests`.
    pub async fn open_lazy(&self, rel: &str) -> Result<BlobId> {
        let dir = match &self.lazy {
            #[cfg(test)]
            LazyFiles::Now => return self.open(rel).await,
            LazyFiles::NowOrOnRead(dir) => match self.opened(rel).await {
                Ok(held) => return Ok(self.hold(held)),
                Err(e) if !lasting(&e) => dir,
                Err(e) => return Err(e),
            },
            LazyFiles::OnRead(dir) => dir,
        };
        let path = companion(self.path, rel)?;
        let blob: Arc<dyn Blob> = Arc::new(LazyBlob::new(Arc::clone(dir), path, self.profile));
        let view = Arc::new(Counted {
            inner: Arc::clone(&blob),
            requests: Arc::clone(&self.requests),
        });
        Ok(self.hold(Held { view, blob }))
    }

    /// Opens every file of `rels` at once (on a store, under its limiter). Their ids follow
    /// the order asked, whichever open ends first: one slide gets one identity however its
    /// files answer.
    ///
    /// # Errors
    ///
    /// As [`OpenCtx::open`], for the first file that fails; then none of them is held.
    pub async fn open_many(&self, rels: &[String]) -> Result<Vec<BlobId>> {
        let opened = join_all(rels.iter().map(|r| self.opened(r)))
            .await
            .into_iter()
            .collect::<Result<Vec<Held>>>()?;
        Ok(opened.into_iter().map(|h| self.hold(h)).collect())
    }

    /// Opens the companion file `rel` without holding it, and reads its first `head` bytes
    /// (at most). Neither the open nor that read is a request of the open
    /// ([`Limits::open_requests`]): a listing names at most 10,000 files, which bounds them, and
    /// the other files of a directory (a DICOM file among thousands of others) must not use up
    /// the open's requests. Reads through [`Loose::view`] are requests of the open. Dropped, the
    /// file is closed; [`OpenCtx::keep`] makes it one of the slide's blobs.
    ///
    /// # Errors
    ///
    /// `rel` leaves the directory, or the file cannot be opened or read.
    pub async fn sniff(&self, rel: &str, head: u64) -> Result<(Loose, Bytes)> {
        let path = companion(self.path, rel)?;
        let found = lock(&self.found).remove(&path);
        let blob = match found {
            // the probe opened it
            Some(b) => b,
            None => self.dir.open(&path).await?,
        };
        blob.advise(Advice::Profile(self.profile));
        let first = read(blob.as_ref(), 0..blob.len().min(head), Access::Metadata).await?;
        let view = Arc::new(Counted {
            inner: Arc::clone(&blob),
            requests: Arc::clone(&self.requests),
        });
        Ok((Loose(Held { view, blob }), first))
    }

    /// Holds a file [`OpenCtx::sniff`] opened: one of the slide's blobs from now on.
    pub fn keep(&self, file: Loose) -> BlobId {
        self.hold(file.0)
    }

    /// Opens every file of `rels` at once, as [`OpenCtx::open_many`], and keeps those that open:
    /// one answer a file, in the order asked, and their ids in that order whichever open ends
    /// first. A file that cannot be opened is not held, and the others are (the siblings of a
    /// DICOM series, the stacks of a VSI: one unreadable file does not fail the slide).
    ///
    /// # Errors
    ///
    /// The opens pass `open_requests`: a limit fails the open, it does not skip a file.
    pub async fn open_each(&self, rels: &[String]) -> Result<Vec<Result<BlobId>>> {
        let mut opened = join_all(rels.iter().map(|r| self.opened(r))).await;
        if let Some(i) = opened
            .iter()
            .position(|o| matches!(o, Err(Error::LimitExceeded { .. })))
        {
            return Err(opened
                .swap_remove(i)
                .err()
                .unwrap_or_else(|| corrupt(CorruptKind::Other, "an open passed open_requests")));
        }
        Ok(opened
            .into_iter()
            .map(|o| o.map(|h| self.hold(h)))
            .collect())
    }

    /// The entries below `rel` (relative to the slide's directory), at most 10,000. A request.
    ///
    /// # Errors
    ///
    /// `rel` leaves the directory, the listing fails, or it passes `open_requests`.
    pub async fn list(&self, rel: &str) -> Result<Vec<Entry>> {
        let path = beside(self.path, rel)?;
        if let Some(entries) = lock(&self.listed).remove(&path) {
            return Ok(entries);
        }
        self.requests.charge()?;
        self.dir.list(&path, LIST_MAX).await
    }

    /// What the caller says of the formats.
    pub fn options(&self) -> &FormatOptions {
        self.options
    }

    /// The path, in the directory [`OpenCtx::make`] gives, of the directory `rel` beside the slide
    /// (a slash at its end, or empty): with a slash at its end, or empty.
    ///
    /// # Errors
    ///
    /// `rel` leaves the slide's directory.
    pub fn beside(&self, rel: &str) -> Result<String> {
        let mut dir = beside(self.path, rel.trim_end_matches('/'))?;
        if !dir.is_empty() && !dir.ends_with('/') {
            dir.push('/');
        }
        Ok(dir)
    }

    /// Holds a blob that opens files of the slide's directory as it needs them, made from that
    /// directory and whether its files are local. What it opens is not checked here: it must take
    /// the paths of [`OpenCtx::beside`].
    ///
    /// # Errors
    ///
    /// The slide's directory was only lent for the open.
    pub fn make(&self, make: impl FnOnce(Arc<dyn Dir>, bool) -> Arc<dyn Blob>) -> Result<BlobId> {
        let made = match &self.lazy {
            #[cfg(test)]
            LazyFiles::Now => {
                return Err(corrupt(CorruptKind::Other, "a directory lent for the open"));
            }
            LazyFiles::NowOrOnRead(dir) => make(Arc::clone(dir), true),
            LazyFiles::OnRead(dir) => make(Arc::clone(dir), false),
        };
        Ok(self.hold(Held {
            view: Arc::clone(&made),
            blob: made,
        }))
    }

    /// The bytes `range` of a file.
    ///
    /// # Errors
    ///
    /// The read fails, or is of more than [`Limits::read_bytes`] or [`MAX_METADATA`].
    pub async fn read(&self, id: BlobId, range: Range<u64>) -> Result<Bytes> {
        self.within_metadata(&range)?;
        read(self.blob(id)?.as_ref(), range, Access::Metadata).await
    }

    /// [`OpenCtx::read`] of several ranges at once.
    pub async fn read_many(&self, id: BlobId, ranges: &[Range<u64>]) -> Result<Vec<Bytes>> {
        ranges.iter().try_for_each(|r| self.within_metadata(r))?;
        read_many(self.blob(id)?.as_ref(), ranges, Access::Metadata).await
    }

    fn within_metadata(&self, range: &Range<u64>) -> Result<()> {
        let len = range.end.saturating_sub(range.start);
        self.limits.within(Limit::ReadBytes, len)?;
        if len > MAX_METADATA {
            return Err(exceeded(Limit::MetadataBytes, len, MAX_METADATA));
        }
        Ok(())
    }

    /// A blob of the slide made over blob `of` (as the slide reads it after the open, not
    /// counted): bytes a driver reads later as a chunk but that are not stored as such (the
    /// base64 JPEG images of an iSyntax header, decoded when they are read).
    ///
    /// # Errors
    ///
    /// `of` was not given by this context.
    pub fn derive(
        &self,
        of: BlobId,
        make: impl FnOnce(Arc<dyn Blob>) -> Arc<dyn Blob>,
    ) -> Result<BlobId> {
        let inner = usize::try_from(of.0)
            .ok()
            .and_then(|i| lock(&self.held).get(i).map(|h| Arc::clone(&h.blob)))
            .ok_or_else(|| {
                corrupt(
                    CorruptKind::OutOfRange,
                    format!("blob {} is not one of this slide's blobs", of.0),
                )
            })?;
        let made = make(inner);
        Ok(self.hold(Held {
            view: Arc::clone(&made),
            blob: made,
        }))
    }
}

/// Opens the slide at `path` of `dir`: finds its driver, opens it, and adds the identity and
/// the blobs.
///
/// # Errors
///
/// [`Error::UnknownFormat`] when no driver knows the file; what the file or the driver
/// reports; [`Error::LimitExceeded`] past [`Limits::open_requests`].
#[cfg(test)]
pub(crate) async fn open(dir: &dyn Dir, path: &str, limits: &Limits) -> Result<SlideDesc> {
    open_with(drivers(), dir, path, limits).await
}

/// [`open`] with the drivers `list`, tried in its order.
#[cfg(test)]
pub(crate) async fn open_with(
    list: &[&dyn Driver],
    dir: &dyn Dir,
    path: &str,
    limits: &Limits,
) -> Result<SlideDesc> {
    let options = FormatOptions::default();
    open_in(list, dir, LazyFiles::Now, path, limits, &options).await
}

/// How [`OpenCtx::open_lazy`] opens a companion file. The directories are the open's.
#[derive(Clone)]
pub(crate) enum LazyFiles {
    /// At once; one that does not open fails as [`OpenCtx::open`] (the tests of a directory
    /// lent for the open).
    #[cfg(test)]
    Now,
    /// At once (local files: an open is no request, and the files' versions name the slide);
    /// one that fails for a passing reason is opened from this directory by its first read.
    NowOrOnRead(Arc<dyn Dir>),
    /// By its first read, from this directory (a store: the open makes no request for it).
    OnRead(Arc<dyn Dir>),
}

/// [`open`] with the drivers `list`, under the caller's `options`; `lazy` says how the files a
/// driver asks for with [`OpenCtx::open_lazy`] are opened.
pub(crate) async fn open_in(
    list: &[&dyn Driver],
    dir: &dyn Dir,
    lazy: LazyFiles,
    path: &str,
    limits: &Limits,
    options: &FormatOptions,
) -> Result<SlideDesc> {
    let requests = Arc::new(Requests::new(limits));
    // opening the main file is a request on a store (a HEAD)
    requests.charge()?;
    let mut found = Found::new();
    // why the directory did not open, with the files of known names in it that did
    let mut refused = None;
    let main = match dir.open(path).await {
        Ok(b) => Some(b),
        // a store that does not answer: the listing would wait out all its own tries too
        Err(e) if e.timed_out() => return Err(e),
        // a directory is a slide too (a DICOM series): asked only when it is not a file, so a
        // file costs no listing. After any other failure: some servers answer the GET of a
        // directory with an error of theirs
        Err(e) => match dir.is_dir(path).await {
            Ok(true) => None,
            // credentials that may read the files and not list them, or a server without listings:
            // a directory with a file of a known name is told by that file. A path with the
            // extension of a slide's file is not a directory: nothing is asked for below it
            Err(listed)
                if listed.refused() && !list.iter().any(|d| d.info().paths.has_extension(path)) =>
            {
                let is_missing = e.kind() == ErrorKind::NotFound;
                match named(list, dir, path, &requests).await {
                    Ok(files) if !files.is_empty() => found = files,
                    // the file may be there, or may open later: the directory's error says less
                    Err(of_a_file) if is_missing || of_a_file.kind() == ErrorKind::Retryable => {
                        return Err(of_a_file);
                    }
                    _ => return Err(e),
                }
                refused = (!is_missing).then(|| (e, found.clone()));
                None
            }
            _ => return Err(e),
        },
    };
    let view = main.as_ref().map(|b| {
        Arc::new(Counted {
            inner: Arc::clone(b),
            requests: Arc::clone(&requests),
        }) as Arc<dyn Blob>
    });
    let head = match &view {
        Some(v) => read(v.as_ref(), 0..v.len().min(HEAD), Access::Metadata).await?,
        None => Bytes::new(),
    };
    let probe = Probe {
        path,
        is_dir: main.is_none(),
        main: view,
        head,
        limits,
        dir,
        requests: Arc::clone(&requests),
        tiff: OnceLock::new(),
        strings: Mutex::new(HashMap::new()),
        found: Mutex::new(found),
        listed: Mutex::new(HashMap::new()),
    };
    let o = Opening {
        main,
        probe,
        lazy,
        options,
    };
    let mut opened = Err(Error::unknown_format(path));
    for driver in list {
        if let Some(slide) = driver.open(&o).await.transpose() {
            opened = slide;
            break;
        }
    }
    match (opened, refused) {
        // a server that answers any address with a page of its own
        (Err(_), Some((e, files))) if any_page(&files).await => Err(e),
        (opened, _) => opened,
    }
}

/// Whether one of `files`, found by their names, is a page of the server's: those names are of JSON
/// objects, and it starts with something else than a `{`. An empty file is a damaged one.
async fn any_page(files: &Found) -> bool {
    for file in files.values() {
        let start = 0..file.len().min(HEAD);
        let Ok(head) = read(file.as_ref(), start, Access::Metadata).await else {
            continue;
        };
        let text = head.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&head);
        if text.trim_ascii_start().first().is_some_and(|&b| b != b'{') {
            return true;
        }
    }
    false
}

/// The files of the directory `path` that name a slide of one of the drivers `list`
/// ([`Paths::Named`]), opened. Without any, the error of the first that failed for another reason than
/// that it is not there.
async fn named(
    list: &[&dyn Driver],
    dir: &dyn Dir,
    path: &str,
    requests: &Requests,
) -> Result<Found> {
    let mut found = Found::new();
    let mut failed = None;
    for driver in list {
        if let Paths::Named(name) = driver.info().paths {
            requests.charge()?;
            let file = join(path, name);
            match dir.open(&file).await {
                Ok(blob) => {
                    found.insert(file, blob);
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => failed = failed.or(Some(e)),
            }
        }
    }
    match failed {
        Some(e) if found.is_empty() => Err(e),
        _ => Ok(found),
    }
}

/// One slide being opened: what each driver is asked about in turn.
pub(crate) struct Opening<'a> {
    /// The main file, `None` for a directory.
    main: Option<Arc<dyn Blob>>,
    probe: Probe<'a>,
    lazy: LazyFiles,
    options: &'a FormatOptions,
}

impl<'a> Opening<'a> {
    /// The context of the driver that knows the slide: the files the probes opened and the
    /// strings they read go to it. The profile applies to the open's own reads, so it is set
    /// first.
    fn context(&self, profile: ProfileId) -> OpenCtx<'a> {
        let Probe {
            path,
            limits,
            dir,
            requests,
            strings,
            found,
            listed,
            ..
        } = &self.probe;
        if let Some(b) = &self.main {
            b.advise(Advice::Profile(profile));
        }
        let held = self
            .main
            .iter()
            .zip(&self.probe.main)
            .map(|(blob, view)| Held {
                view: Arc::clone(view),
                blob: Arc::clone(blob),
            });
        OpenCtx {
            limits,
            dir: *dir,
            path,
            requests: Arc::clone(requests),
            profile,
            lazy: self.lazy.clone(),
            held: Mutex::new(held.collect()),
            strings: Mutex::new(std::mem::take(&mut *lock(strings))),
            found: Mutex::new(std::mem::take(&mut *lock(found))),
            listed: Mutex::new(std::mem::take(&mut *lock(listed))),
            options: self.options,
            tables: AtomicU64::new(0),
        }
    }

    /// The slide of what the driver `info` found, its levels checked.
    fn describe(
        &self,
        info: &FormatInfo,
        cx: OpenCtx<'_>,
        mut parts: SlideParts,
    ) -> Result<SlideDesc> {
        check_levels(&parts.levels)?;
        let blobs: Vec<Arc<dyn Blob>> = cx
            .held
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .into_iter()
            .map(|h| h.blob)
            .collect();
        parts
            .properties
            .entry("openslide.vendor".into())
            .or_insert_with(|| info.flavor.into());
        let meta = info.metadata(&parts.properties);
        Ok(SlideDesc {
            identity: SlideIdentity {
                driver: info.name,
                location: self.probe.path.to_string(),
                versions: blobs.iter().map(|b| b.version()).collect(),
                limits: None,
            },
            images: vec![ImageDesc {
                plane: Plane::default(),
                layout: SampleLayout::RGB8,
                background: meta.background,
                levels: parts.levels,
            }],
            meta,
            properties: parts.properties,
            associated: parts.associated,
            icc: parts.icc,
            blobs,
            profile: info.profile,
        })
    }
}

/// The options of the contexts that tests build: the defaults.
#[cfg(test)]
static TEST_OPTIONS: LazyLock<FormatOptions> = LazyLock::new(FormatOptions::default);

/// An open context over `dir` for the slide at `path`, holding no blob yet: for the tests of a
/// driver's parsers, which open their files through it.
#[cfg(test)]
pub(crate) fn test_cx<'a>(dir: &'a dyn Dir, path: &'a str, limits: &'a Limits) -> OpenCtx<'a> {
    OpenCtx {
        limits,
        dir,
        path,
        requests: Arc::new(Requests::new(limits)),
        profile: ProfileId::DEFAULT,
        lazy: LazyFiles::Now,
        held: Mutex::new(Vec::new()),
        strings: Mutex::new(HashMap::new()),
        found: Mutex::new(HashMap::new()),
        listed: Mutex::new(HashMap::new()),
        options: &TEST_OPTIONS,
        tables: AtomicU64::new(0),
    }
}

/// A level's downsample as OpenSlide computes it: the mean of its width and height ratios to
/// level 0 (`base`).
pub(crate) fn mean_downsample(base: (u64, u64), level: (u64, u64)) -> f64 {
    f64::midpoint(
        base.0 as f64 / level.0 as f64,
        base.1 as f64 / level.1 as f64,
    )
}

/// The facts of a test's driver.
#[cfg(test)]
const fn double(name: &'static str) -> FormatInfo {
    FormatInfo {
        name,
        container: Container::Tiff,
        vendor: None,
        flavor: name,
        profile: ProfileId::GENERIC_TIFF,
        paths: Paths::Single(&[]),
        samples: &[],
    }
}

/// A driver that tells a file by its name, as VSI (extension) and MRXS (path) do: any TIFF whose
/// path ends in `.alt`, read as generic TIFF. Put before generic TIFF, one file with two names
/// opens with two drivers.
#[cfg(test)]
pub(crate) struct ByName;

#[cfg(test)]
impl Format for ByName {
    const INFO: FormatInfo = double("by-name");
    type Found = Arc<Tiff>;

    async fn probe(p: &Probe<'_>) -> Result<Option<Arc<Tiff>>> {
        if !p.path().ends_with(".alt") {
            return Ok(None);
        }
        generic_tiff::GenericTiff::probe(p).await
    }

    async fn open(cx: &OpenCtx<'_>, tiff: Arc<Tiff>) -> Result<SlideParts> {
        <generic_tiff::GenericTiff as Format>::open(cx, tiff).await
    }
}

/// [`ByName`], then generic TIFF.
#[cfg(test)]
pub(crate) fn by_name_first() -> &'static [&'static dyn Driver] {
    &[&ByName, &generic_tiff::GenericTiff]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        core::{
            error::{StorageClass, StorageError},
            geom::{Extent, Size},
            io::{MemBlob, MemDir},
            size::ByteSize,
            source::LevelSource,
            task::block_on,
        },
        formats::{
            associated::failed,
            properties::Properties,
            tiff::{
                tag,
                testutil::{self, V},
            },
            watched::Watched,
        },
    };
    use rstest::rstest;

    /// A file of 65 pyramid directories is refused by its driver, before the engine counts the
    /// levels of what it made; one of 64 opens.
    #[rstest]
    #[case::generic("generic-tiff", vec![], None)]
    #[case::aperio("aperio", vec![(tag::IMAGE_DESCRIPTION, "Aperio x")], None)]
    #[case::huron("huron", vec![(tag::MAKE, "Huron")], None)]
    #[case::trestle("trestle", vec![(tag::SOFTWARE, "MedScan"), (tag::IMAGE_DESCRIPTION, "a=b")], None)]
    #[case::argos("argos", vec![(65000, "<Argos.Scan.Metadata><MinZ>0</MinZ><MaxZ>0</MaxZ></Argos.Scan.Metadata>")], None)]
    #[case::philips("philips", vec![
        (tag::SOFTWARE, "Philips"),
        (tag::IMAGE_DESCRIPTION, "<DataObject ObjectType='DPUfsImport'/>"),
    ], None)]
    #[case::bif("ventana", vec![(tag::XMP, "<iScan/>")], Some("level=0 mag=20"))]
    fn drivers_refuse_more_than_64_levels(
        #[case] flavor: &str,
        #[case] first: Vec<(u16, &str)>,
        #[case] each: Option<&str>,
    ) {
        let pyramid = |n: u32| {
            let mut dirs: Vec<testutil::Dir> = (0..n)
                .map(|i| {
                    // ever smaller: an ARGOS directory as wide as the one before starts a plane
                    let mut d = testutil::tiled_rgb(1000 - i, 8, 1000, 8, vec![1]);
                    d.extend(each.map(|e| (tag::IMAGE_DESCRIPTION, V::Ascii(e.into()))));
                    d
                })
                .collect();
            dirs[0].extend(first.iter().map(|&(t, v)| (t, V::Ascii(v.into()))));
            for d in &mut dirs {
                d.sort_by_key(|e| e.0);
            }
            let (f, _) = testutil::build(&dirs, &[7; 64]);
            let dir = MemDir::new().with("s.tif", f).unwrap();
            block_on(open(&dir, "s.tif", &Limits::DEFAULT))
        };
        let slide = pyramid(64).unwrap_or_else(|e| panic!("{flavor}: {e}"));
        assert_eq!(slide.meta.flavor, flavor);
        assert_eq!(slide.images[0].levels.len(), 64);
        let e = pyramid(65).err().expect("refused");
        assert!(e.to_string().contains("more than 64 levels"), "{e}");
    }

    /// A slide of one pixel with these properties.
    fn one_pixel(properties: Properties) -> SlideParts {
        let nothing = failed("level", corrupt(CorruptKind::Other, "not read")).source;
        SlideParts {
            properties,
            levels: vec![LevelSource {
                extent: Extent { w: 1, h: 1 },
                tile_hint: Size { w: 1, h: 1 },
                ..nothing
            }],
            associated: Vec::new(),
            icc: None,
        }
    }

    /// A driver that tries the companion calls: the probe asks for a TIFF string and whether
    /// companions exist; the open opens companions, lists them and derives a blob. What each
    /// gave is written into the properties.
    struct Companions;

    impl Format for Companions {
        const INFO: FormatInfo = double("companions");
        type Found = String;

        async fn probe(p: &Probe<'_>) -> Result<Option<String>> {
            let desc = p.tiff_string(0, 270).await?;
            let again = p.tiff_string(0, 270).await?;
            let none = p.tiff_string(7, 270).await?;
            let found = [
                p.exists("a.bin").await?,
                p.exists("sub/c.bin").await?,
                p.exists("nope.bin").await?,
            ];
            let outside = p.exists("../x").await.is_err();
            Ok(Some(format!(
                "{desc:?} {} {none:?} {found:?} {outside}",
                Arc::ptr_eq(desc.as_ref().unwrap(), again.as_ref().unwrap())
            )))
        }

        async fn open(cx: &OpenCtx<'_>, probe: String) -> Result<SlideParts> {
            let mut props = Properties::new();
            props.insert("probe".into(), probe);
            let a = cx.open("a.bin").await?;
            let d = cx.derive(a, |b| b)?;
            let many = cx
                .open_many(&["b.bin".to_string(), "sub/c.bin".to_string()])
                .await?;
            props.insert("ids".into(), format!("{a:?} {d:?} {many:?}"));
            let head = cx.read(many[1], 0..3).await?;
            props.insert("c".into(), format!("{:?}", &head[..]));
            let refused = [
                cx.open("../outside").await.is_err(),
                cx.open("/abs").await.is_err(),
                cx.open("").await.is_err(),
                cx.open("gone.bin").await.is_err(),
                cx.blob(BlobId(99)).is_err(),
            ];
            props.insert("refused".into(), format!("{refused:?}"));
            let mut names: Vec<String> =
                cx.list("sub").await?.into_iter().map(|e| e.path).collect();
            names.sort();
            props.insert("list".into(), names.join(","));
            Ok(one_pixel(props))
        }
    }

    /// A directory whose open of `s/slow.bin` answers after the others: it yields a few times.
    struct Slow(MemDir);

    impl Dir for Slow {
        fn open<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<Arc<dyn Blob>>> {
            Box::pin(async move {
                if path == "s/slow.bin" {
                    for _ in 0..4 {
                        let mut yielded = false;
                        std::future::poll_fn(|cx| {
                            if yielded {
                                std::task::Poll::Ready(())
                            } else {
                                yielded = true;
                                cx.waker().wake_by_ref();
                                std::task::Poll::Pending
                            }
                        })
                        .await;
                    }
                }
                self.0.open(path).await
            })
        }

        fn list<'a>(&'a self, path: &'a str, max: usize) -> BoxFut<'a, Result<Vec<Entry>>> {
            self.0.list(path, max)
        }

        fn is_dir<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<bool>> {
            self.0.is_dir(path)
        }
    }

    /// The blobs an open reads through (counting its requests) keep their file's place, as the
    /// slide's blobs do: a table parsed through them is shared between engines.
    #[test]
    fn the_open_sees_each_file_at_its_place() {
        let mut dir = MemDir::new();
        let file = Watched::new(MemBlob::new(b"abc".to_vec()), true).at("http://h/s/a.bin");
        dir.insert("s/a.bin", Arc::new(file)).unwrap();
        let limits = Limits::default();
        let cx = test_cx(&dir, "s/slide.tif", &limits);
        let id = block_on(cx.open("a.bin")).unwrap();
        assert_eq!(
            cx.blob(id).unwrap().place().as_deref(),
            Some("http://h/s/a.bin")
        );
    }

    /// `open_many` gives ids in the order asked, whichever open ends
    /// first, so one slide's blobs, and its identity, do not depend on how its files answer.
    #[test]
    fn open_many_ids_follow_the_order_asked() {
        let mut dir = MemDir::new();
        for (p, b) in [
            ("s/slow.bin", b"slow".to_vec()),
            ("s/fast.bin", b"f".to_vec()),
        ] {
            dir.insert(p, Arc::new(MemBlob::new(b))).unwrap();
        }
        let dir = Slow(dir);
        let limits = Limits::default();
        let cx = OpenCtx {
            limits: &limits,
            dir: &dir,
            path: "s/slide.tif",
            requests: Arc::new(Requests::new(&limits)),
            profile: ProfileId::GENERIC_TIFF,
            lazy: LazyFiles::Now,
            held: Mutex::new(Vec::new()),
            strings: Mutex::new(HashMap::new()),
            found: Mutex::new(HashMap::new()),
            listed: Mutex::default(),
            options: &TEST_OPTIONS,
            tables: AtomicU64::new(0),
        };
        let ids =
            block_on(cx.open_many(&["slow.bin".to_string(), "fast.bin".to_string()])).unwrap();
        assert_eq!(ids, [BlobId(0), BlobId(1)]);
        assert_eq!(
            cx.blob(ids[0]).unwrap().len(),
            4,
            "the first asked, the slow one"
        );
        assert_eq!(cx.blob(ids[1]).unwrap().len(), 1);
        // one that fails holds none
        assert!(block_on(cx.open_many(&["fast.bin".to_string(), "gone.bin".to_string()])).is_err());
        assert!(cx.blob(BlobId(2)).is_err());
    }

    /// `open_each` holds the files that open, in the order asked whichever ends first, and
    /// answers the others with their error; a file past `open_requests` fails it whole.
    #[test]
    fn open_each_keeps_the_files_that_open() {
        let mut dir = MemDir::new();
        for (p, b) in [
            ("s/slow.bin", b"slow".to_vec()),
            ("s/fast.bin", b"f".to_vec()),
        ] {
            dir.insert(p, Arc::new(MemBlob::new(b))).unwrap();
        }
        let dir = Slow(dir);
        let cx_with = |limits: &'static Limits| OpenCtx {
            limits,
            dir: &dir,
            path: "s/slide.tif",
            requests: Arc::new(Requests::new(limits)),
            profile: ProfileId::GENERIC_TIFF,
            lazy: LazyFiles::Now,
            held: Mutex::new(Vec::new()),
            strings: Mutex::new(HashMap::new()),
            found: Mutex::new(HashMap::new()),
            listed: Mutex::default(),
            options: &TEST_OPTIONS,
            tables: AtomicU64::new(0),
        };
        static DEFAULT: Limits = Limits::DEFAULT;
        let cx = cx_with(&DEFAULT);
        let rels = ["slow.bin", "gone.bin", "fast.bin", "../out.bin"].map(String::from);
        let got = block_on(cx.open_each(&rels)).unwrap();
        assert_eq!(got[0].as_ref().ok(), Some(&BlobId(0)));
        assert_eq!(
            got[1].as_ref().err().map(Error::kind),
            Some(ErrorKind::NotFound)
        );
        assert_eq!(got[2].as_ref().ok(), Some(&BlobId(1)));
        assert!(got[3].is_err());
        assert_eq!(
            cx.blob(BlobId(0)).unwrap().len(),
            4,
            "the slow one, asked first"
        );
        assert_eq!(cx.blob(BlobId(1)).unwrap().len(), 1);
        assert!(cx.blob(BlobId(2)).is_err(), "nothing else held");
        // two opens allowed, three asked: the limit fails the call, no file is held
        static TWO: Limits = Limits {
            open_requests: 2,
            ..Limits::DEFAULT
        };
        let cx = cx_with(&TWO);
        let e = block_on(cx.open_each(&rels[..3])).unwrap_err();
        assert!(matches!(e, Error::LimitExceeded { .. }), "{e}");
        assert!(cx.blob(BlobId(0)).is_err());
    }

    fn companion_dir() -> MemDir {
        let tiff = testutil::build(&[vec![(270, V::Ascii("hello".into()))]], &[]).0;
        let mut dir = MemDir::new();
        for (p, b) in [
            ("s/slide.tif", tiff),
            ("s/a.bin", b"aaa".to_vec()),
            ("s/b.bin", b"bbb".to_vec()),
            ("s/sub/c.bin", b"ccc".to_vec()),
            ("s/sub/d.bin", b"ddd".to_vec()),
        ] {
            dir.insert(p, Arc::new(MemBlob::new(b))).unwrap();
        }
        dir
    }

    /// `Probe::tiff_string` (read once), `Probe::exists`, `OpenCtx::open`,
    /// `open_many`, `list` and `derive`, all relative to the slide's directory and jailed; the
    /// slide's blobs in the order of their ids.
    #[test]
    fn companions_are_opened_beside_the_slide() {
        let dir = companion_dir();
        let desc = block_on(open_with(
            &[&Companions],
            &dir,
            "s/slide.tif",
            &Limits::default(),
        ))
        .unwrap();
        let p = &desc.properties;
        assert_eq!(
            p["probe"],
            "Some(\"hello\") true None [true, true, false] true"
        );
        assert_eq!(p["ids"], "BlobId(1) BlobId(2) [BlobId(3), BlobId(4)]");
        assert_eq!(p["c"], "[99, 99, 99]");
        assert_eq!(p["list"], "s/sub/c.bin,s/sub/d.bin");
        assert_eq!(p["refused"], "[true, true, true, true, true]");
        assert_eq!(desc.blobs.len(), 5);
        assert_eq!(desc.identity.versions.len(), 5);
    }

    /// A driver that reads one TIFF string twice in its open, one the probes did not read;
    /// whether it got the same string back is its property `same`.
    struct ReadsTwice;

    impl Format for ReadsTwice {
        const INFO: FormatInfo = double("reads-twice");
        type Found = Arc<Tiff>;

        async fn probe(p: &Probe<'_>) -> Result<Option<Arc<Tiff>>> {
            let tiff = Arc::clone(p.tiff().await?.unwrap());
            Ok(Some(tiff))
        }

        async fn open(cx: &OpenCtx<'_>, tiff: Arc<Tiff>) -> Result<SlideParts> {
            let a = cx.tiff_string(&tiff, 0, 305).await?;
            let b = cx.tiff_string(&tiff, 0, 305).await?;
            let mut props = Properties::new();
            props.insert(
                "same".into(),
                format!(
                    "{a:?} {}",
                    Arc::ptr_eq(a.as_ref().unwrap(), b.as_ref().unwrap())
                ),
            );
            Ok(one_pixel(props))
        }
    }

    /// `OpenCtx::tiff_string` keeps what it reads for the rest of the
    /// open: a string read twice is read once (the same string back).
    #[test]
    fn an_open_reads_a_tiff_string_once() {
        let tiff = testutil::build(
            &[vec![
                (270, V::Ascii("hello".into())),
                (305, V::Ascii("soft".into())),
            ]],
            &[],
        )
        .0;
        let mut dir = MemDir::new();
        dir.insert("s/slide.tif", Arc::new(MemBlob::new(tiff)))
            .unwrap();
        let desc = block_on(open_with(
            &[&ReadsTwice],
            &dir,
            "s/slide.tif",
            &Limits::default(),
        ))
        .unwrap();
        assert_eq!(desc.properties["same"], "Some(\"soft\") true");
    }

    /// The ranges [`ReadsBatches`] reads in one `OpenCtx::read_many`.
    const BATCH: &[Range<u64>] = &[10..12, 20..24, 30..31];

    /// A driver whose open reads [`BATCH`] of the main file and of the companion `a.bin`, each
    /// in one `OpenCtx::read_many`.
    struct ReadsBatches;

    impl Format for ReadsBatches {
        const INFO: FormatInfo = double("reads-batches");
        type Found = ();

        async fn probe(_: &Probe<'_>) -> Result<Option<()>> {
            Ok(Some(()))
        }

        async fn open(cx: &OpenCtx<'_>, (): ()) -> Result<SlideParts> {
            let a = cx.open("a.bin").await?;
            cx.read_many(cx.main(), BATCH).await?;
            cx.read_many(a, BATCH).await?;
            Ok(one_pixel(Properties::new()))
        }
    }

    /// A driver that finds no level.
    struct NoLevel;

    impl Format for NoLevel {
        const INFO: FormatInfo = double("no-level");
        type Found = ();

        async fn probe(_: &Probe<'_>) -> Result<Option<()>> {
            Ok(Some(()))
        }

        async fn open(_: &OpenCtx<'_>, (): ()) -> Result<SlideParts> {
            Ok(SlideParts {
                levels: Vec::new(),
                ..one_pixel(Properties::new())
            })
        }
    }

    #[test]
    fn a_slide_without_a_level_is_refused() {
        let dir = MemDir::new().with("s.x", vec![0; 8]).unwrap();
        let slide = block_on(open_with(&[&NoLevel], &dir, "s.x", &Limits::default()));
        let e = slide.err().expect("refused");
        assert!(e.to_string().contains("0 levels"), "{e}");
    }

    /// The open's counted view of a blob passes a batch on as one
    /// batch, so a source that follows its readers sees the open's reads as the slide's: the
    /// main file and a companion each get `BATCH` as one `try_get_batch`.
    #[test]
    fn an_open_passes_a_batch_on_whole() {
        let file = || Arc::new(Watched::new(MemBlob::new(vec![1; 64]), true));
        let (main, comp) = (file(), file());
        let mut dir = MemDir::new();
        dir.insert("s/slide.tif", main.clone()).unwrap();
        dir.insert("s/a.bin", comp.clone()).unwrap();
        block_on(open_with(
            &[&ReadsBatches],
            &dir,
            "s/slide.tif",
            &Limits::default(),
        ))
        .unwrap();
        let seen = main.reads(Access::Metadata);
        assert!(seen.contains(&BATCH.to_vec()), "main: {seen:?}");
        assert_eq!(comp.reads(Access::Metadata), [BATCH.to_vec()], "companion");
    }

    /// Reads of bytes in memory are free up to their bound, then requests as any other.
    #[test]
    fn endless_reads_of_a_local_file_are_bounded() {
        let limits = Limits {
            open_requests: 3,
            ..Limits::DEFAULT
        };
        let blob = Counted {
            inner: Arc::new(MemBlob::new(vec![7; 16])),
            requests: Arc::new(Requests::new(&limits)),
        };
        let done = (0..1000)
            .map(|_| block_on(read(&blob, 0..4, Access::Metadata)))
            .take_while(|r| r.is_ok())
            .count();
        assert_eq!(done as u64, 3 * HELD_READS + 3);
        let e = block_on(read_many(&blob, &[0..4, 8..9], Access::Metadata)).unwrap_err();
        assert!(e.to_string().contains("open_requests"), "{e}");
    }

    /// A piece of metadata past `read_bytes` names that limit; one past the bound of every slide,
    /// which no setting raises, names that bound.
    #[test]
    fn a_metadata_read_names_the_bound_it_passes() {
        let dir = MemDir::new();
        let past = |read_bytes: ByteSize| {
            let limits = Limits {
                read_bytes,
                ..Limits::DEFAULT
            };
            let e = test_cx(&dir, "a.tif", &limits)
                .within_metadata(&(1..MAX_METADATA + 2))
                .unwrap_err();
            match e {
                Error::LimitExceeded { limit, max, .. } => (limit, max),
                e => panic!("{e}"),
            }
        };
        assert_eq!(past(ByteSize::mib(1)), (Limit::ReadBytes, 1 << 20));
        assert_eq!(past(ByteSize::gib(1)), (Limit::MetadataBytes, MAX_METADATA));
    }

    /// Each companion open, existence check and listing is a request of the open: past
    /// `open_requests` the open fails.
    #[test]
    fn companion_requests_count_against_open_requests() {
        let dir = companion_dir();
        let made = |max: u64| {
            let limits = Limits {
                open_requests: max,
                ..Limits::default()
            };
            block_on(open_with(&[&Companions], &dir, "s/slide.tif", &limits))
        };
        let mut need = 1;
        while made(need).is_err() {
            need += 1;
            assert!(need < 100);
        }
        // the main file, 3 existence checks, 1 + 2 opens (two of them of files a check found,
        // which the open takes from the probe: no request), a listing, the open of a file that
        // is not there; paths refused by the jail and reads of bytes in memory cost nothing
        assert_eq!(need, 7);
        assert!(matches!(
            made(need - 1),
            Err(Error::LimitExceeded {
                limit: Limit::OpenRequests,
                ..
            })
        ));
    }

    /// The identity names the driver that opened the slide: one file under two names, each
    /// opened by another driver, gives two identities that differ only in it.
    #[test]
    fn the_identity_names_the_driver() {
        let bytes = Bytes::from(
            testutil::build(&[testutil::tiled_rgb(32, 32, 16, 16, vec![1; 4])], &[0; 4]).0,
        );
        let mut dir = MemDir::new();
        dir.insert("x.tif", Arc::new(MemBlob::new(bytes.clone())))
            .unwrap();
        dir.insert("x.alt", Arc::new(MemBlob::new(bytes))).unwrap();
        let limits = Limits::default();
        let a = block_on(open_with(by_name_first(), &dir, "x.tif", &limits)).unwrap();
        let b = block_on(open_with(by_name_first(), &dir, "x.alt", &limits)).unwrap();
        assert_eq!(a.identity.driver, "generic-tiff");
        assert_eq!(b.identity.driver, "by-name");
        assert_eq!(a.identity.versions, b.identity.versions);
        let c = block_on(open(&dir, "x.alt", &limits)).unwrap();
        assert_eq!(c.identity.driver, "generic-tiff", "the built-in list");
    }

    /// Which errors on one of a slide's files fail the open
    /// rather than skip the file: the storage failing, a limit, the open cancelled, also when
    /// shared from another read; not a file gone, refused, of another format or damaged. In the
    /// main file, gone and refused fail the open too.
    #[test]
    fn the_errors_that_fail_an_open() {
        let limit = || Error::LimitExceeded {
            limit: Limit::OpenRequests,
            value: 2,
            max: 1,
        };
        let io = |e: std::io::Error| Error::Io(e);
        let shared = |e: Error| Error::Shared(Arc::new(e));
        for (e, sibling, main) in [
            (Error::Cancelled, true, true),
            (shared(Error::Cancelled), true, true),
            (limit(), true, true),
            (shared(limit()), true, true),
            (io(std::io::Error::from_raw_os_error(24)), true, true),
            (io(std::io::Error::other("a fault of the disk")), true, true),
            (shared(io(std::io::Error::other("a fault"))), true, true),
            (
                StorageError::of(StorageClass::Changed, "s3://b/k").into(),
                true,
                true,
            ),
            (
                shared(StorageError::of(StorageClass::Changed, "s3://b/k").into()),
                true,
                true,
            ),
            (
                io(std::io::Error::from(std::io::ErrorKind::NotFound)),
                false,
                true,
            ),
            (
                io(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
                false,
                true,
            ),
            (Error::unknown_format("x.bin"), false, false),
            (corrupt(CorruptKind::Truncated, "cut"), false, false),
        ] {
            assert_eq!(fails_the_open(&e), sibling, "a sibling file: {e}");
            assert_eq!(main_file_fails_the_open(&e), main, "the main file: {e}");
        }
    }
}
