//! The driver registry: what a probe sees, what an open reaches, and the open that tries the
//! drivers in detection order.

use std::{
    any::Any,
    collections::{BTreeMap, HashMap},
    ops::Range,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use bytes::Bytes;
use futures_util::future::join_all;

use crate::core::{
    error::{CorruptKind, Error, ErrorKind, Limit, Result, corrupt},
    geom::Region,
    io::{
        Access, Advice, Blob, BoxFut, Dir, Entry, ProfileId, Version,
        path::{jail, join, parent},
        read, read_many,
    },
    limits::Limits,
    source::{
        AssociatedDesc, BlobId, Container, IccSource, ImageDesc, Metadata, SlideDesc, SlideIdentity,
    },
    sync::lock,
};

use super::{
    aperio, argos, bif,
    check::check_images,
    czi, dicom, generic_tiff, huron, isyntax, kfb,
    lazy::{LazyBlob, lasting},
    leica, mrxs, ndpi, ome_tiff, philips_tiff,
    tiff::Tiff,
    trestle, vms, vsi,
};

/// What a driver fills: a [`SlideDesc`] without its identity and blobs, which [`open`] adds.
/// Blobs are named by the [`BlobId`] values the [`OpenCtx`] gave.
pub(crate) struct SlideParts {
    pub meta: Metadata,
    pub properties: BTreeMap<String, String>,
    /// `images[0]` is the main image.
    pub images: Vec<ImageDesc>,
    pub associated: Vec<AssociatedDesc>,
    pub icc: Option<IccSource>,
}

/// What a probe learned, handed to the same driver's open: the fetch profile of the slide's
/// files, applied before the open reads further, and the driver's own state.
pub(crate) struct Hit {
    pub profile: ProfileId,
    pub state: Box<dyn Any + Send>,
}

/// One family of files.
pub(crate) trait Driver: Send + Sync + 'static {
    #[allow(dead_code, reason = "errors and the metrics name the container")]
    fn container(&self) -> Container;
    /// The driver's name, part of a slide's identity: two drivers that open one file must not
    /// share its cached chunks.
    fn name(&self) -> &'static str;
    /// Looks at what is already read, or awaits small memoised reads through [`Probe`].
    fn probe<'a>(&'a self, p: &'a Probe<'a>) -> BoxFut<'a, Result<Option<Hit>>>;
    fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, hit: Hit) -> BoxFut<'a, Result<SlideParts>>;
}

/// The drivers, in detection order (OpenSlide's precedence; KFB, which OpenSlide does not
/// read, before TIFF):
///
/// 1. a directory: DICOM series;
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

/// The driver a fuzz target opens with (`crate::fuzzing`): the target's name, the driver's
/// own except `dicom-series` (the directory driver) and `vmu` (VMS's driver, files of VMU).
/// A driver added to [`drivers`] gets its line here.
#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_driver(target: &str) -> Option<&'static dyn Driver> {
    let d: &'static dyn Driver = match target {
        "dicom-series" => &dicom::DicomSeries,
        "mrxs" => &mrxs::Mirax,
        "vsi" => &vsi::Vsi,
        "dicom" => &dicom::Dicom,
        "vms" | "vmu" => &vms::Vms,
        "isyntax" => &isyntax::Isyntax,
        "czi" => &czi::Czi,
        "kfb" => &kfb::Kfb,
        "ndpi" => &ndpi::Ndpi,
        "trestle" => &trestle::Trestle,
        "leica" => &leica::Leica,
        "aperio" => &aperio::Aperio,
        "huron" => &huron::Huron,
        "bif" => &bif::Bif,
        "philips" => &philips_tiff::Philips,
        "argos" => &argos::Argos,
        "ome-tiff" => &ome_tiff::OmeTiff,
        "generic-tiff" => &generic_tiff::GenericTiff,
        _ => return None,
    };
    Some(d)
}

/// Bytes of the main file every probe sees without awaiting.
const HEAD: u64 = 64 << 10;

/// The awaited requests of one open, against [`Limits::open_requests`]: a hostile file cannot
/// make an open walk forever.
struct Requests {
    made: AtomicU64,
    max: Limits,
}

impl Requests {
    fn charge(&self) -> Result<()> {
        let n = self.made.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        self.max.within(Limit::OpenRequests, n)
    }
}

/// A blob of the slide as the drivers see it during the open: each awaited fetch is counted.
/// What it already holds (`try_get`) costs nothing.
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
        self.inner.try_get(range)
    }

    fn try_get_batch(&self, ranges: &[Range<u64>], why: Access) -> Vec<Option<Bytes>> {
        self.inner.try_get_batch(ranges, why)
    }

    fn place(&self) -> Option<String> {
        self.inner.place()
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], why: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            self.requests.charge()?;
            self.inner.get(ranges, why).await
        })
    }

    fn advise(&self, advice: Advice) {
        self.inner.advise(advice);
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
}

/// Companion files opened by a probe, by path.
type Found = HashMap<String, Arc<dyn Blob>>;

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

    /// The TIFF directories of the main file, `None` when it is not a TIFF. Parsed on the first
    /// call, then shared by every TIFF driver; a driver keeps the `Arc` in its [`Hit`].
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
}

/// `rel` beside the slide at `path`: in the directory holding it, jailed.
fn companion(path: &str, rel: &str) -> Result<String> {
    if rel.is_empty() {
        return Err(corrupt(CorruptKind::PathOutside, "an empty companion path"));
    }
    Ok(join(parent(path), jail(rel)?))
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
        Error::LimitExceeded { .. } | Error::Cancelled => true,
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
}

#[allow(dead_code, reason = "not every driver opens with each of these")]
impl OpenCtx<'_> {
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
        let blob = self.dir.open(&path).await?;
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
        let path = if rel.is_empty() {
            parent(self.path).to_string()
        } else {
            companion(self.path, rel)?
        };
        self.requests.charge()?;
        self.dir.list(&path, LIST_MAX).await
    }

    pub async fn read(&self, id: BlobId, range: Range<u64>) -> Result<Bytes> {
        read(self.blob(id)?.as_ref(), range, Access::Metadata).await
    }

    pub async fn read_many(&self, id: BlobId, ranges: &[Range<u64>]) -> Result<Vec<Bytes>> {
        read_many(self.blob(id)?.as_ref(), ranges, Access::Metadata).await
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
    open_in(drivers(), dir, LazyFiles::Now, path, limits).await
}

/// [`open`] with the drivers `list`, tried in its order.
#[cfg(test)]
pub(crate) async fn open_with(
    list: &[&dyn Driver],
    dir: &dyn Dir,
    path: &str,
    limits: &Limits,
) -> Result<SlideDesc> {
    open_in(list, dir, LazyFiles::Now, path, limits).await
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

/// [`open`] with the drivers `list`; `lazy` says how the files a driver asks for with
/// [`OpenCtx::open_lazy`] are opened.
pub(crate) async fn open_in(
    list: &[&dyn Driver],
    dir: &dyn Dir,
    lazy: LazyFiles,
    path: &str,
    limits: &Limits,
) -> Result<SlideDesc> {
    let requests = Arc::new(Requests {
        made: AtomicU64::new(0),
        max: *limits,
    });
    // opening the main file is a request on a store (a HEAD)
    requests.charge()?;
    let main = match dir.open(path).await {
        Ok(b) => Some(b),
        // a directory is a slide too (a DICOM series): asked only when it is not a file, so a
        // file costs no listing
        Err(e) => match dir.is_dir(path).await {
            Ok(true) => None,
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
        found: Mutex::new(HashMap::new()),
    };
    for driver in list {
        let Some(hit) = driver.probe(&probe).await? else {
            continue;
        };
        // the profile applies to the open's own reads, so it is set first
        if let Some(b) = &main {
            b.advise(Advice::Profile(hit.profile));
        }
        let profile = hit.profile;
        let held = match (&main, &probe.main) {
            (Some(blob), Some(view)) => vec![Held {
                view: Arc::clone(view),
                blob: Arc::clone(blob),
            }],
            _ => Vec::new(),
        };
        let cx = OpenCtx {
            limits,
            dir,
            path,
            requests: Arc::clone(&requests),
            profile,
            lazy: lazy.clone(),
            held: Mutex::new(held),
            strings: Mutex::new(std::mem::take(&mut *lock(&probe.strings))),
            found: Mutex::new(std::mem::take(&mut *lock(&probe.found))),
        };
        let parts = driver.open(&cx, hit).await?;
        check_images(&parts.images)?;
        let blobs: Vec<Arc<dyn Blob>> = cx
            .held
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .into_iter()
            .map(|h| h.blob)
            .collect();
        let identity = SlideIdentity {
            driver: driver.name(),
            location: path.to_string(),
            versions: blobs.iter().map(|b| b.version()).collect(),
            limits: None,
        };
        return Ok(SlideDesc {
            identity,
            meta: parts.meta,
            properties: parts.properties,
            images: parts.images,
            associated: parts.associated,
            icc: parts.icc,
            blobs,
            profile,
        });
    }
    Err(Error::unknown_format(path))
}

/// An open context over `dir` for the slide at `path`, holding no blob yet: for the tests of a
/// driver's parsers, which open their files through it.
#[cfg(test)]
pub(crate) fn test_cx<'a>(dir: &'a dyn Dir, path: &'a str, limits: &'a Limits) -> OpenCtx<'a> {
    OpenCtx {
        limits,
        dir,
        path,
        requests: Arc::new(Requests {
            made: AtomicU64::new(0),
            max: *limits,
        }),
        profile: ProfileId::DEFAULT,
        lazy: LazyFiles::Now,
        held: Mutex::new(Vec::new()),
        strings: Mutex::new(HashMap::new()),
        found: Mutex::new(HashMap::new()),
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

/// The background of a slide: `openslide.background-color` (`RRGGBB`), else white.
pub(crate) fn background(props: &BTreeMap<String, String>) -> [u8; 3] {
    props
        .get("openslide.background-color")
        .and_then(|v| u32::from_str_radix(v, 16).ok())
        .map_or([255; 3], |v| {
            let [_, r, g, b] = v.to_be_bytes();
            [r, g, b]
        })
}

/// `openslide.bounds-x`, `-y`, `-width` and `-height`, all four, as a region.
pub(crate) fn bounds(props: &BTreeMap<String, String>) -> Option<Region> {
    let get = |k: &str| props.get(k).and_then(|v| v.parse::<i64>().ok());
    let (x, y) = (get("openslide.bounds-x")?, get("openslide.bounds-y")?);
    let width = u64::try_from(get("openslide.bounds-width")?).ok()?;
    let height = u64::try_from(get("openslide.bounds-height")?).ok()?;
    Some(Region {
        x,
        y,
        width,
        height,
    })
}

/// `openslide.mpp-x` and `openslide.mpp-y`, both, as positive finite numbers
/// (`Metadata::mpp`). The decimal separator may be a comma, as some scanners write it (Aperio's
/// `MPP = 0,4990`), which the property keeps.
pub(crate) fn mpp(props: &BTreeMap<String, String>) -> Option<(f64, f64)> {
    let get = |k: &str| {
        props
            .get(k)
            .and_then(|v| v.replace(',', ".").parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
    };
    get("openslide.mpp-x").zip(get("openslide.mpp-y"))
}

/// A driver that tells a file by its name, as VSI (extension) and MRXS (path) do: any TIFF whose
/// path ends in `.alt`, read as generic TIFF. Put before generic TIFF, one file with two names
/// opens with two drivers.
#[cfg(test)]
pub(crate) struct ByName;

#[cfg(test)]
impl Driver for ByName {
    fn container(&self) -> Container {
        Container::Tiff
    }

    fn name(&self) -> &'static str {
        "by-name"
    }

    fn probe<'a>(&'a self, p: &'a Probe<'a>) -> BoxFut<'a, Result<Option<Hit>>> {
        Box::pin(async move {
            if !p.path().ends_with(".alt") {
                return Ok(None);
            }
            generic_tiff::GenericTiff.probe(p).await
        })
    }

    fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, hit: Hit) -> BoxFut<'a, Result<SlideParts>> {
        generic_tiff::GenericTiff.open(cx, hit)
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
            pixel::SampleLayout,
            source::{LevelSource, Plane},
            task::block_on,
        },
        formats::{
            restart::failed,
            tiff::{
                tag,
                testutil::{self, V},
            },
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

    /// An image of one pixel, which no test reads.
    fn one_pixel() -> Vec<ImageDesc> {
        let nothing = failed("level", corrupt(CorruptKind::Other, "not read")).source;
        vec![ImageDesc {
            plane: Plane::default(),
            layout: SampleLayout::RGB8,
            background: [255; 3],
            levels: vec![LevelSource {
                extent: Extent { w: 1, h: 1 },
                tile_hint: Size { w: 1, h: 1 },
                ..nothing
            }],
        }]
    }

    /// A driver that tries the companion calls: the probe asks for a TIFF string and whether
    /// companions exist; the open opens companions, lists them and derives a blob. What each
    /// gave is written into the properties.
    struct Companions;

    impl Driver for Companions {
        fn container(&self) -> Container {
            Container::Tiff
        }

        fn name(&self) -> &'static str {
            "companions"
        }

        fn probe<'a>(&'a self, p: &'a Probe<'a>) -> BoxFut<'a, Result<Option<Hit>>> {
            Box::pin(async move {
                let desc = p.tiff_string(0, 270).await?;
                let again = p.tiff_string(0, 270).await?;
                let none = p.tiff_string(7, 270).await?;
                let found = [
                    p.exists("a.bin").await?,
                    p.exists("sub/c.bin").await?,
                    p.exists("nope.bin").await?,
                ];
                let outside = p.exists("../x").await.is_err();
                Ok(Some(Hit {
                    profile: ProfileId::GENERIC_TIFF,
                    state: Box::new(format!(
                        "{desc:?} {} {none:?} {found:?} {outside}",
                        Arc::ptr_eq(desc.as_ref().unwrap(), again.as_ref().unwrap())
                    )),
                }))
            })
        }

        fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, hit: Hit) -> BoxFut<'a, Result<SlideParts>> {
            Box::pin(async move {
                let mut props = BTreeMap::new();
                props.insert("probe".into(), *hit.state.downcast::<String>().unwrap());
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
                Ok(SlideParts {
                    meta: Metadata {
                        container: Container::Tiff,
                        vendor: None,
                        flavor: "companions",
                        mpp: None,
                        objective_power: None,
                        bounds: None,
                        background: [255; 3],
                    },
                    properties: props,
                    images: one_pixel(),
                    associated: Vec::new(),
                    icc: None,
                })
            })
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

    /// A file at a place (a binding's URL).
    struct Placed(MemBlob);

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
            Some("http://h/s/a.bin".into())
        }
    }

    /// The blobs an open reads through (counting its requests) keep their file's place, as the
    /// slide's blobs do: a table parsed through them is shared between engines.
    #[test]
    fn the_open_sees_each_file_at_its_place() {
        let mut dir = MemDir::new();
        dir.insert("s/a.bin", Arc::new(Placed(MemBlob::new(b"abc".to_vec()))))
            .unwrap();
        let limits = Limits::default();
        let cx = OpenCtx {
            limits: &limits,
            dir: &dir,
            path: "s/slide.tif",
            requests: Arc::new(Requests {
                made: AtomicU64::new(0),
                max: limits,
            }),
            profile: ProfileId::GENERIC_TIFF,
            lazy: LazyFiles::Now,
            held: Mutex::new(Vec::new()),
            strings: Mutex::new(HashMap::new()),
            found: Mutex::new(HashMap::new()),
        };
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
            requests: Arc::new(Requests {
                made: AtomicU64::new(0),
                max: limits,
            }),
            profile: ProfileId::GENERIC_TIFF,
            lazy: LazyFiles::Now,
            held: Mutex::new(Vec::new()),
            strings: Mutex::new(HashMap::new()),
            found: Mutex::new(HashMap::new()),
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
            requests: Arc::new(Requests {
                made: AtomicU64::new(0),
                max: *limits,
            }),
            profile: ProfileId::GENERIC_TIFF,
            lazy: LazyFiles::Now,
            held: Mutex::new(Vec::new()),
            strings: Mutex::new(HashMap::new()),
            found: Mutex::new(HashMap::new()),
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

    impl Driver for ReadsTwice {
        fn container(&self) -> Container {
            Container::Tiff
        }

        fn name(&self) -> &'static str {
            "reads-twice"
        }

        fn probe<'a>(&'a self, p: &'a Probe<'a>) -> BoxFut<'a, Result<Option<Hit>>> {
            Box::pin(async move {
                let tiff = Arc::clone(p.tiff().await?.unwrap());
                Ok(Some(Hit {
                    profile: ProfileId::GENERIC_TIFF,
                    state: Box::new(tiff),
                }))
            })
        }

        fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, hit: Hit) -> BoxFut<'a, Result<SlideParts>> {
            Box::pin(async move {
                let tiff = hit.state.downcast::<Arc<Tiff>>().unwrap();
                let a = cx.tiff_string(&tiff, 0, 305).await?;
                let b = cx.tiff_string(&tiff, 0, 305).await?;
                let mut props = BTreeMap::new();
                props.insert(
                    "same".into(),
                    format!(
                        "{a:?} {}",
                        Arc::ptr_eq(a.as_ref().unwrap(), b.as_ref().unwrap())
                    ),
                );
                Ok(SlideParts {
                    meta: Metadata {
                        container: Container::Tiff,
                        vendor: None,
                        flavor: "reads-twice",
                        mpp: None,
                        objective_power: None,
                        bounds: None,
                        background: [255; 3],
                    },
                    properties: props,
                    images: one_pixel(),
                    associated: Vec::new(),
                    icc: None,
                })
            })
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

    /// A blob in memory that keeps each batch asked of it from memory.
    struct Batches {
        inner: MemBlob,
        seen: Mutex<Vec<Vec<Range<u64>>>>,
    }

    impl Batches {
        fn new(bytes: Vec<u8>) -> Arc<Batches> {
            Arc::new(Batches {
                inner: MemBlob::new(bytes),
                seen: Mutex::new(Vec::new()),
            })
        }
    }

    impl Blob for Batches {
        fn len(&self) -> u64 {
            self.inner.len()
        }

        fn version(&self) -> Option<Version> {
            self.inner.version()
        }

        fn try_get(&self, range: Range<u64>) -> Option<Bytes> {
            self.inner.try_get(range)
        }

        fn try_get_batch(&self, ranges: &[Range<u64>], why: Access) -> Vec<Option<Bytes>> {
            lock(&self.seen).push(ranges.to_vec());
            self.inner.try_get_batch(ranges, why)
        }

        fn get<'a>(
            &'a self,
            ranges: &'a [Range<u64>],
            why: Access,
        ) -> BoxFut<'a, Result<Vec<Bytes>>> {
            self.inner.get(ranges, why)
        }
    }

    /// A driver whose open reads [`BATCH`] of the main file and of the companion `a.bin`, each
    /// in one `OpenCtx::read_many`.
    struct ReadsBatches;

    impl Driver for ReadsBatches {
        fn container(&self) -> Container {
            Container::Tiff
        }

        fn name(&self) -> &'static str {
            "reads-batches"
        }

        fn probe<'a>(&'a self, _: &'a Probe<'a>) -> BoxFut<'a, Result<Option<Hit>>> {
            Box::pin(async move {
                Ok(Some(Hit {
                    profile: ProfileId::GENERIC_TIFF,
                    state: Box::new(()),
                }))
            })
        }

        fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, _: Hit) -> BoxFut<'a, Result<SlideParts>> {
            Box::pin(async move {
                let a = cx.open("a.bin").await?;
                cx.read_many(cx.main(), BATCH).await?;
                cx.read_many(a, BATCH).await?;
                Ok(SlideParts {
                    meta: Metadata {
                        container: Container::Tiff,
                        vendor: None,
                        flavor: "reads-batches",
                        mpp: None,
                        objective_power: None,
                        bounds: None,
                        background: [255; 3],
                    },
                    properties: BTreeMap::new(),
                    images: one_pixel(),
                    associated: Vec::new(),
                    icc: None,
                })
            })
        }
    }

    /// The open's counted view of a blob passes a batch on as one
    /// batch, so a source that follows its readers sees the open's reads as the slide's: the
    /// main file and a companion each get `BATCH` as one `try_get_batch`.
    #[test]
    fn an_open_passes_a_batch_on_whole() {
        let main = Batches::new(vec![1; 64]);
        let comp = Batches::new(vec![7; 64]);
        let mut dir = MemDir::new();
        dir.insert("s/slide.tif", Arc::clone(&main) as Arc<dyn Blob>)
            .unwrap();
        dir.insert("s/a.bin", Arc::clone(&comp) as Arc<dyn Blob>)
            .unwrap();
        block_on(open_with(
            &[&ReadsBatches],
            &dir,
            "s/slide.tif",
            &Limits::default(),
        ))
        .unwrap();
        let seen = lock(&main.seen);
        assert!(seen.contains(&BATCH.to_vec()), "main: {seen:?}");
        assert_eq!(*lock(&comp.seen), [BATCH.to_vec()], "companion");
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
