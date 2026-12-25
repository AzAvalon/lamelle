//! An open slide: its description, its levels, and its reads.

use std::{
    collections::BTreeMap,
    panic::AssertUnwindSafe,
    pin::pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use bytes::Bytes;
use futures_util::{
    FutureExt,
    future::{Either, select},
};

use crate::core::{
    chunk::Chunk,
    error::{Error, InvalidRequest, Limit, Result, panicked},
    exec::{
        Mode, ReadJob, Sink, SlideState, StopOnDrop, data_regions, read, read_owned_cached,
        read_owned_until, whole,
    },
    geom::{Grid, Rect, Region},
    io::{Access, MaybeSend, read as read_blob},
    pixel::{PixelFormat, SampleLayout},
    source::{IccSource, Layout, Metadata, Plane},
    telemetry::{ReadTimer, Sharded, SlideReads, SlideStats, slide_reads},
};

use super::{
    engine::Engine,
    ids::IdPin,
    location::Location,
    oneshot::oneshot,
    request::{Image, ReadRequest},
    stream::Under,
    tiles::TileGrid,
};

/// One resolution of an image of the slide.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Level {
    /// Width in pixels.
    pub width: u64,
    /// Height in pixels.
    pub height: u64,
    /// Level-0 pixels per pixel of this level.
    pub downsample: f64,
    /// Width of the stored tiles, in pixels. For how they are laid out, see `Slide::tiles`.
    pub tile_width: u32,
    /// Height of the stored tiles, in pixels.
    pub tile_height: u32,
}

/// An image of the slide besides its pyramid: a label, a macro.
///
/// `width` and `height` are 0 when the open did not learn the size: the image was found
/// damaged (its read returns the error), or it is a MIRAX image, sized by its read (the open
/// does not read the data files that hold them). [`Slide::read_associated`] returns the
/// pixels with their size.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssociatedInfo {
    /// Its name, as OpenSlide gives it: `label`, `macro`, `thumbnail`...
    pub name: String,
    /// Width in pixels, or 0 when unknown.
    pub width: u32,
    /// Height in pixels, or 0 when unknown.
    pub height: u32,
}

/// One image of the slide. `images()[0]` is the main image, the one [`Slide::levels`] reports.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub struct ImageInfo {
    /// Scene, Z, channel and time.
    pub plane: Plane,
    /// How the samples of this image are stored.
    pub sample: SampleLayout,
    /// Finest level first.
    pub levels: Vec<Level>,
}

/// An open slide. Cheap to clone; `Send` and `Sync`. It keeps its engine alive.
#[derive(Clone)]
pub struct Slide {
    engine: Engine,
    shared: Arc<Shared>,
}

struct Shared {
    reads: Sharded<SlideReads>,
    state: Arc<SlideState>,
    levels: Vec<Level>,
    images: Vec<ImageInfo>,
    associated: Vec<AssociatedInfo>,
    /// Each level's regions, found on first use and kept.
    regions: Vec<OnceLock<Vec<Region>>>,
    /// Keeps the slide's id interned while a handle of it lives.
    _pin: Option<IdPin>,
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.state.ahead.close();
    }
}

/// Most regions a level reports: more (a crafted file, thousands of isolated tiles) become the
/// box around them all.
const MAX_REGIONS: usize = 1 << 16;

/// Most pixels of a `read_async` window of uncompressed samples read on the caller.
const CALLER_PIXELS: u64 = 512 * 512;

impl Slide {
    pub(super) fn new(
        engine: Engine,
        state: Arc<SlideState>,
        levels: Vec<Level>,
        pin: Option<IdPin>,
    ) -> Slide {
        let regions = levels.iter().map(|_| OnceLock::new()).collect();
        let images = state
            .desc
            .images
            .iter()
            .map(|img| ImageInfo {
                plane: img.plane,
                sample: img.layout,
                levels: img.levels.iter().map(level_view).collect(),
            })
            .collect();
        let associated = state
            .desc
            .associated
            .iter()
            .map(|a| AssociatedInfo {
                name: a.name.clone(),
                width: u32::try_from(a.source.extent.w).unwrap_or(u32::MAX),
                height: u32::try_from(a.source.extent.h).unwrap_or(u32::MAX),
            })
            .collect();
        Slide {
            engine,
            shared: Arc::new(Shared {
                reads: Sharded::default(),
                state,
                levels,
                images,
                associated,
                regions,
                _pin: pin,
            }),
        }
    }

    /// Opens the slide at `loc` with the default engine, without blocking the caller's
    /// executor.
    ///
    /// # Errors
    ///
    /// As [`Engine::open_async`], or the default engine cannot start.
    pub async fn open_async(loc: impl Into<Location>) -> Result<Slide> {
        Engine::start_global()?.open_async(loc).await
    }

    /// Typed metadata.
    #[must_use]
    pub fn info(&self) -> &Metadata {
        &self.shared.state.desc.meta
    }

    /// OpenSlide's properties.
    #[must_use]
    pub fn properties(&self) -> &BTreeMap<String, String> {
        &self.shared.state.desc.properties
    }

    /// The images of the slide. The first is the main image.
    ///
    /// ```no_run
    /// # fn main() -> lamelle_core::Result<()> {
    /// let slide = lamelle_core::Slide::open("slide.svs")?;
    /// let main = &slide.images()[0];
    /// let _ = (main.plane, main.sample, main.levels.len());
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn images(&self) -> &[ImageInfo] {
        &self.shared.images
    }

    /// The levels of the main image, finest first.
    #[must_use]
    pub fn levels(&self) -> &[Level] {
        &self.shared.levels
    }

    /// OpenSlide's best level for `downsample`: the level before the first one coarser than
    /// it, else the last.
    #[must_use]
    pub fn best_level(&self, downsample: f64) -> usize {
        let levels = &self.shared.levels;
        // a slide has at least one level (checked at open)
        if levels.first().is_none_or(|l| downsample < l.downsample) {
            return 0;
        }
        levels
            .iter()
            .skip(1)
            .position(|l| downsample < l.downsample)
            .unwrap_or(levels.len() - 1)
    }

    /// What the engine keeps for the slide.
    #[cfg(any(test, feature = "deepzoom"))]
    pub(crate) fn state(&self) -> &Arc<SlideState> {
        &self.shared.state
    }

    /// Handles of this slide alive now: this one, its clones, and those the lane tasks of its
    /// reads hold until they end.
    #[cfg(test)]
    pub(crate) fn handles(&self) -> usize {
        Arc::strong_count(&self.shared)
    }

    /// The reads of this slide (this open and its clones): region reads and Deep Zoom tiles,
    /// with their time and pixels. Counters only grow; the engine's [`Stats::reads`] holds
    /// every slide's, with the distribution of their latency.
    ///
    /// [`Stats::reads`]: super::engine::Stats::reads
    #[must_use]
    pub fn stats(&self) -> SlideStats {
        slide_reads(&self.shared.reads)
    }

    /// One read of this slide, timed and counted from now ([`ReadTimer::end`]).
    pub(crate) fn timer(&self) -> ReadTimer<'_> {
        ReadTimer::start(self.engine.core().reads(), &self.shared.reads)
    }

    /// The slide's other images, in the format's order.
    #[must_use]
    pub fn associated(&self) -> &[AssociatedInfo] {
        &self.shared.associated
    }

    /// The pixels of the associated image `name`, RGB, read whole and not cached.
    pub(super) async fn associated_in(&self, name: &str, mode: Mode) -> Result<Image> {
        let desc = &self.shared.state.desc;
        let a = desc
            .associated
            .iter()
            .find(|a| a.name == name)
            .ok_or_else(|| Error::NoAssociatedImage(name.to_string()))?;
        match whole(self.engine.core(), &self.shared.state, &a.source, mode).await? {
            Chunk::U8 {
                size,
                layout: SampleLayout::RGB8,
                data,
            } => Ok(Image::new(
                size.w,
                size.h,
                PixelFormat::Rgb8,
                data.into_vec(),
            )),
            _ => Err(InvalidRequest::Format {
                format: PixelFormat::Rgb8,
            }
            .into()),
        }
    }

    /// [`Slide::data_regions`] for an async caller (a browser has no blocking calls). Its name
    /// and place are still open.
    ///
    /// # Errors
    ///
    /// As [`Slide::data_regions`].
    #[doc(hidden)]
    pub async fn data_regions_async(&self, level: usize) -> Result<Vec<Region>> {
        self.image_data_regions_async(0, level).await
    }

    /// [`Slide::data_regions_async`] of image `image`.
    ///
    /// # Errors
    ///
    /// As [`Slide::data_regions_async`], and an image the slide does not have.
    #[doc(hidden)]
    pub async fn image_data_regions_async(
        &self,
        image: usize,
        level: usize,
    ) -> Result<Vec<Region>> {
        let s = self.clone();
        self.engine
            .run(async move { s.regions_in(image, level).await })
            .await
    }

    /// [`Slide::icc_profile`] for an async caller.
    ///
    /// # Errors
    ///
    /// As [`Slide::icc_profile`].
    #[doc(hidden)]
    pub async fn icc_profile_async(&self) -> Result<Option<Bytes>> {
        let s = self.clone();
        self.engine.run(async move { s.icc_in().await }).await
    }

    /// [`Slide::read_associated`] for an async caller.
    ///
    /// # Errors
    ///
    /// As [`Slide::read_associated`].
    #[doc(hidden)]
    pub async fn read_associated_async(&self, name: &str) -> Result<Image> {
        let (s, name) = (self.clone(), name.to_string());
        self.engine
            .run(async move { s.associated_in(&name, Mode::Pool).await })
            .await
    }

    /// A whole [`Mode::Lane`] read of a local slide as one task on a local-I/O lane. When the
    /// returned future is dropped, the flag given to `work` is set. A task that has not started
    /// then does nothing. One that has goes on until `work` returns: it keeps producing the
    /// chunks other reads wait on and drops the others, so no waiter sees its claim abandoned by
    /// a drop.
    pub(super) async fn lane_read<T: MaybeSend + 'static, F>(
        &self,
        work: impl FnOnce(Arc<AtomicBool>) -> F,
    ) -> Result<T>
    where
        F: Future<Output = Result<T>> + MaybeSend + 'static,
    {
        let cancel = Arc::new(AtomicBool::new(false));
        // set here, not by the task: `work` may decode for long without giving its thread back,
        // and the task cannot look for its receiver meanwhile
        let _stop = StopOnDrop(Arc::clone(&cancel));
        let fut = work(Arc::clone(&cancel));
        let (tx, rx) = oneshot();
        self.engine.core().spawn_on(
            true,
            Box::pin(async move {
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let mut fut = pin!(AssertUnwindSafe(fut).catch_unwind());
                let got = {
                    let gone = pin!(tx.receiver_gone());
                    match select(fut.as_mut(), gone).await {
                        Either::Left((got, _)) => {
                            Some(got.unwrap_or_else(|payload| Err(panicked(payload))))
                        }
                        Either::Right(_) => None,
                    }
                };
                match got {
                    Some(got) => tx.send(got),
                    None => {
                        // the receiver may be dropped just before the flag is set
                        cancel.store(true, Ordering::Release);
                        let _ = fut.await;
                    }
                }
            }),
        );
        rx.await.ok_or(Error::Cancelled)?
    }

    /// The tiles under the window of `r`, those of its level that exist: where the format places its
    /// tiles freely, about. `None` when `r` does not fit the slide.
    pub(super) fn tiles_under(&self, r: &ReadRequest) -> Option<Under> {
        let level = self.level_of(r.image, r.level).ok()?;
        let rect = self.rect_of(r).ok()?;
        let reduce = u32::from(r.reduce.min(31));
        let along = |from: i64, size: u32, tile: u32, of: u64| {
            let of = i64::try_from(of).unwrap_or(i64::MAX);
            let first = from.saturating_mul(1 << reduce);
            let end = first.saturating_add(i64::from(size) << reduce);
            let tile = i64::from(tile.max(1));
            let (first, end) = (first.clamp(0, of), end.clamp(0, of));
            first / tile..first.max(end + tile - 1) / tile
        };
        let pixels = u64::from(level.tile_width) * u64::from(level.tile_height);
        Some(Under {
            cols: along(rect.x, rect.w, level.tile_width, level.width),
            rows: along(rect.y, rect.h, level.tile_height, level.height),
            tile_bytes: (pixels >> (2 * reduce)).saturating_mul(3),
        })
    }

    /// Bytes of one image at most: a larger read is refused.
    pub(super) fn read_limit(&self) -> u64 {
        let own = self.shared.state.limits.as_deref();
        let limits = own.unwrap_or_else(|| self.engine.core().limits());
        limits.read_bytes.into()
    }

    /// The slide's bytes come from a store: its reads wait for requests, not for this machine.
    pub(super) fn in_store(&self) -> bool {
        !self.shared.state.blocking_io
    }

    /// The engine the slide reads with.
    #[must_use]
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// Reads without blocking the caller's executor: decodes run on the engine's pool, and a
    /// local slide's file reads on its local-I/O threads.
    ///
    /// # Errors
    ///
    /// The request does not fit the slide, or a chunk cannot be read or decoded.
    pub async fn read_async(&self, r: impl Into<ReadRequest>) -> Result<Image> {
        let timer = self.timer();
        let got = self.read_untimed(r.into()).await;
        timer.end(&got, Image::pixels);
        got
    }

    async fn read_untimed(&self, r: ReadRequest) -> Result<Image> {
        if !self.shared.state.blocking_io {
            return self.read_in(r, Mode::Pool).await;
        }
        // a local slide whose chunks are all cached, in a small window: painted here, as a
        // remote slide's are, without the two handoffs of a lane
        if let Some(img) = self.read_cached(&r)? {
            return Ok(img);
        }
        // a small window of small uncompressed chunks of a mapped file: its decodes are copies,
        // cheaper than the lane's two hand-offs, so it is read here, never waiting for a decode
        // slot. A dropped read leaves its claims abandoned and their waiters claim
        // again.
        if self.reads_on_caller(&r)? {
            return self
                .read_in_until(r, Mode::Here, &AtomicBool::new(false))
                .await;
        }
        // otherwise the whole read is one task on a lane, as a blocking read on a thread of
        // the caller's (four handoffs a read, and paints on the caller's executor,
        // otherwise)
        self.read_on_lane(r).await
    }

    async fn read_on_lane(&self, r: ReadRequest) -> Result<Image> {
        let s = self.clone();
        self.lane_read(move |cancel| async move { s.read_in_until(r, Mode::Lane, &cancel).await })
            .await
    }

    /// [`Slide::read_async`] for one of many reads that a single task waits for: a local slide's is
    /// always one task on a lane. The task that waits would paint the cached windows alone, one after
    /// the other. A panic is the error of its read, on a lane or here.
    pub(super) async fn read_of_many(&self, r: ReadRequest) -> Result<Image> {
        let timer = self.timer();
        let got = if self.in_store() {
            AssertUnwindSafe(self.read_untimed(r))
                .catch_unwind()
                .await
                .unwrap_or_else(|payload| Err(panicked(payload)))
        } else {
            self.read_on_lane(r).await
        };
        timer.end(&got, Image::pixels);
        got
    }

    /// Reads into `out` without blocking the caller's executor, as [`Slide::read_async`].
    ///
    /// # Errors
    ///
    /// As [`Slide::read_into`].
    pub async fn read_into_async(
        &self,
        r: impl Into<ReadRequest>,
        out: &mut (dyn Sink + Send),
    ) -> Result<()> {
        let timer = self.timer();
        let r = r.into();
        let got = self.read_into_in(r, out, Mode::Pool).await;
        timer.end(&got, |()| u64::from(r.w) * u64::from(r.h));
        got
    }

    /// The window of `r` in the pixels it is read in (the level's, halved `reduce` times): a
    /// level-0 origin divided by the level's downsample times `2^reduce`, rounded down to a whole
    /// pixel, negative origins too, so that every pixel covers as many level-0 origins as the
    /// next one. OpenSlide keeps the fraction and resamples there instead, but for its Leica
    /// reader.
    fn rect_of(&self, r: &ReadRequest) -> Result<Rect> {
        if !r.level0 {
            return Ok(Rect::new(r.x, r.y, r.w, r.h));
        }
        let ds = self.level_of(r.image, r.level)?.downsample;
        // a downsample is finite and positive (checked at open); the cast saturates
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_precision_loss,
            reason = "a double divided, rounded down to a whole level pixel"
        )]
        let ds = ds * 2f64.powi(i32::from(r.reduce));
        let to_level = |v: i64| (v as f64 / ds).floor() as i64;
        Ok(Rect::new(to_level(r.x), to_level(r.y), r.w, r.h))
    }

    /// The job of `r`: its image and level as the core numbers them, its window.
    fn job_of(&self, r: &ReadRequest) -> Result<ReadJob<'_>> {
        let image = u16::try_from(r.image).map_err(|_| InvalidRequest::Image {
            image: r.image,
            images: self.shared.state.desc.images.len(),
        })?;
        let level = self.level_index(r.image, r.level)?;
        Ok(ReadJob {
            slide: &self.shared.state,
            image,
            level,
            rect: self.rect_of(r)?,
            reduce: r.reduce,
            cache: true,
        })
    }

    pub(super) async fn read_into_in(
        &self,
        r: ReadRequest,
        out: &mut dyn Sink,
        mode: Mode,
    ) -> Result<()> {
        let job = self.job_of(&r)?;
        let layout = out.layout();
        if layout.format != r.format {
            return Err(InvalidRequest::BufferFormat {
                expected: r.format,
                actual: layout.format,
            }
            .into());
        }
        if r.w == 0 || r.h == 0 {
            return Ok(());
        }
        read(self.engine.core(), job, out, mode).await
    }

    /// [`Slide::read`] and [`Slide::read_async`], in `mode`.
    pub(crate) async fn read_in(&self, r: ReadRequest, mode: Mode) -> Result<Image> {
        self.read_in_until(r, mode, &AtomicBool::new(false)).await
    }

    /// The read's pixels when its window is small and every chunk it paints is cached,
    /// painted on this thread; `None`, with nothing done, otherwise ([`read_owned_cached`]).
    fn read_cached(&self, r: &ReadRequest) -> Result<Option<Image>> {
        let job = self.job_of(r)?;
        if r.w == 0 || r.h == 0 {
            return Ok(Some(Image::new(r.w, r.h, r.format, Vec::new())));
        }
        Ok(read_owned_cached(self.engine.core(), job, r.format)?
            .map(|data| Image::new(r.w, r.h, r.format, data)))
    }

    /// Whether a `read_async` of a local slide runs on the caller's executor: a window of at
    /// most [`CALLER_PIXELS`] of a grid level whose codecs are all uncompressed samples
    /// ([`Codec::is_uncompressed`](crate::core::source::Codec::is_uncompressed)), whose
    /// chunks are under the decoders' heavy size (none fans out, so the read never waits for
    /// a pool slot behind another read's decodes, and each decode copies at most a small
    /// chunk), of a slide whose files are all mapped (no positional read on the executor).
    /// Every other codec, a placed, derived or added level, larger chunks or window, and a file
    /// read without a map go to a lane.
    fn reads_on_caller(&self, r: &ReadRequest) -> Result<bool> {
        if u64::from(r.w) * u64::from(r.h) > CALLER_PIXELS {
            return Ok(false);
        }
        let job = self.job_of(r)?;
        let Some(level) = job
            .slide
            .desc
            .images
            .get(usize::from(job.image))
            .and_then(|img| img.levels.get(usize::from(job.level)))
        else {
            return Ok(false);
        };
        let Layout::Grid { grid, .. } = &level.layout else {
            return Ok(false);
        };
        let chunk = u64::from(grid.tile.w) * u64::from(grid.tile.h);
        let decoders = self.engine.core().decoders();
        let light = !level.codecs.is_empty()
            && level.codecs.iter().all(|c| {
                c.is_uncompressed() && chunk <= CALLER_PIXELS && chunk < decoders.heavy_pixels(c)
            });
        // an empty range of a mapped file is a view of its map; without a map it is `None`
        let mapped = || {
            job.slide
                .desc
                .blobs
                .iter()
                .all(|b| b.try_get(0..0).is_some())
        };
        Ok(light && mapped())
    }

    /// [`Slide::read_in`] that stops once `cancel` is set ([`read_owned_until`]).
    async fn read_in_until(
        &self,
        r: ReadRequest,
        mode: Mode,
        cancel: &AtomicBool,
    ) -> Result<Image> {
        let job = self.job_of(&r)?;
        if r.w == 0 || r.h == 0 {
            return Ok(Image::new(r.w, r.h, r.format, Vec::new()));
        }
        let data = read_owned_until(self.engine.core(), job, r.format, mode, cancel).await?;
        Ok(Image::new(r.w, r.h, r.format, data))
    }

    /// Level `level` of image `image`.
    fn level_of(&self, image: usize, level: usize) -> Result<Level> {
        let images = &self.shared.images;
        let levels = &images
            .get(image)
            .ok_or(InvalidRequest::Image {
                image,
                images: images.len(),
            })?
            .levels;
        levels.get(level).copied().ok_or_else(|| {
            InvalidRequest::Level {
                level,
                levels: levels.len(),
            }
            .into()
        })
    }

    /// The index of level `level` of image `image` as the core numbers it.
    fn level_index(&self, image: usize, level: usize) -> Result<u16> {
        self.level_of(image, level)?;
        // at most MAX_LEVELS levels
        u16::try_from(level).map_err(|_| {
            InvalidRequest::Level {
                level,
                levels: self.shared.levels.len(),
            }
            .into()
        })
    }

    /// The rectangles of `level` of `image` holding data, clipped to it; the whole level when
    /// the format says nothing. Those of the main image are kept after the first call.
    pub(super) async fn regions_in(&self, image: usize, level: usize) -> Result<Vec<Region>> {
        let index = self.level_index(image, level)?;
        let kept = (image == 0)
            .then(|| self.shared.regions.get(level))
            .flatten();
        if let Some(r) = kept.and_then(OnceLock::get) {
            return Ok(r.clone());
        }
        let l = self.level_of(image, level)?;
        let image = u16::try_from(image).map_err(|_| InvalidRequest::Image {
            image,
            images: self.shared.images.len(),
        })?;
        let found = data_regions(self.engine.core(), &self.shared.state, image, index).await?;
        let fitted = fit(found, l.width, l.height);
        Ok(kept.map_or(fitted.clone(), |slot| slot.get_or_init(|| fitted).clone()))
    }

    /// The slide's ICC profile, `None` when it has none.
    pub(super) async fn icc_in(&self) -> Result<Option<Bytes>> {
        let desc = &self.shared.state.desc;
        match &desc.icc {
            None => Ok(None),
            Some(IccSource::Bytes(b)) => Ok(Some(b.clone())),
            Some(IccSource::Range { blob, range }) => {
                let len = range.end.saturating_sub(range.start);
                // as a tag read: at most `tag_bytes`, the slide's own when its open set them
                let state = &self.shared.state;
                state
                    .limits
                    .as_deref()
                    .unwrap_or_else(|| self.engine.core().limits())
                    .within(Limit::TagBytes, len)?;
                let b = desc
                    .blobs
                    .get(usize::try_from(blob.0).unwrap_or(usize::MAX))
                    .ok_or_else(|| Error::from(InvalidRequest::Settings("no such blob".into())))?;
                read_blob(b.as_ref(), range.clone(), Access::Metadata)
                    .await
                    .map(Some)
            }
        }
    }

    /// The stored-chunk grid of `level` of `image`. `None` when the level is not a grid.
    ///
    /// # Errors
    ///
    /// `image` or `level` is not one of the slide's.
    pub(crate) fn tiles_of(&self, image: usize, level: usize) -> Result<Option<TileGrid>> {
        Ok(self.grid_at(image, level)?.and_then(TileGrid::new))
    }

    /// The stored grid of `level` of `image`, or `None` when that level is not a grid.
    fn grid_at(&self, image: usize, level: usize) -> Result<Option<Grid>> {
        let index = self.level_index(image, level)?;
        let src = self
            .shared
            .state
            .desc
            .images
            .get(image)
            .and_then(|img| img.levels.get(usize::from(index)))
            .ok_or(InvalidRequest::Level {
                level,
                levels: self.shared.levels.len(),
            })?;
        Ok(match &src.layout {
            Layout::Grid { grid, .. } => Some(*grid),
            Layout::Placed { .. } | Layout::Derived(_) => None,
        })
    }
}

impl Slide {
    /// The stored-chunk grid of `level`. `None` when `level` is not a level, or not a grid.
    ///
    /// ```no_run
    /// # fn main() -> lamelle_core::Result<()> {
    /// # let slide = lamelle_core::Slide::open("slide.svs")?;
    /// if let Some(grid) = slide.tiles(0) {
    ///     let _ = grid.rect(0, 0);
    /// }
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn tiles(&self, level: usize) -> Option<TileGrid> {
        self.image_tiles(0, level)
    }

    /// [`Slide::tiles`] of image `image`.
    #[must_use]
    pub fn image_tiles(&self, image: usize, level: usize) -> Option<TileGrid> {
        self.tiles_of(image, level).ok().flatten()
    }
}

/// The public view of one level.
fn level_view(l: &crate::core::source::LevelSource) -> Level {
    Level {
        width: l.extent.w,
        height: l.extent.h,
        downsample: l.downsample,
        tile_width: l.tile_hint.w,
        tile_height: l.tile_hint.h,
    }
}

/// Regions clipped to a `w` x `h` level, empty ones dropped; past [`MAX_REGIONS`], the box
/// around them.
fn fit(regions: Vec<Region>, w: u64, h: u64) -> Vec<Region> {
    let (wi, hi) = (
        i64::try_from(w).unwrap_or(i64::MAX),
        i64::try_from(h).unwrap_or(i64::MAX),
    );
    let mut out: Vec<Region> = regions
        .into_iter()
        .filter_map(|r| {
            let x0 = r.x.max(0);
            let y0 = r.y.max(0);
            let x1 = r.x.saturating_add_unsigned(r.width).min(wi);
            let y1 = r.y.saturating_add_unsigned(r.height).min(hi);
            (x1 > x0 && y1 > y0).then(|| Region {
                x: x0,
                y: y0,
                width: x1.abs_diff(x0),
                height: y1.abs_diff(y0),
            })
        })
        .collect();
    if out.len() > MAX_REGIONS {
        let x0 = out.iter().map(|r| r.x).min().unwrap_or(0);
        let y0 = out.iter().map(|r| r.y).min().unwrap_or(0);
        let x1 = out
            .iter()
            .map(|r| r.x.saturating_add_unsigned(r.width))
            .max()
            .unwrap_or(0);
        let y1 = out
            .iter()
            .map(|r| r.y.saturating_add_unsigned(r.height))
            .max()
            .unwrap_or(0);
        out = vec![Region {
            x: x0,
            y: y0,
            width: x1.abs_diff(x0),
            height: y1.abs_diff(y0),
        }];
    }
    out
}

/// Whether the `w` x `h` window at (`x`, `y`) meets one of `regions`. An empty window meets
/// none.
pub(super) fn meets(regions: &[Region], x: i64, y: i64, w: u64, h: u64) -> bool {
    if w == 0 || h == 0 {
        return false;
    }
    let x1 = x.saturating_add_unsigned(w);
    let y1 = y.saturating_add_unsigned(h);
    regions.iter().any(|r| {
        r.x < x1
            && x < r.x.saturating_add_unsigned(r.width)
            && r.y < y1
            && y < r.y.saturating_add_unsigned(r.height)
    })
}

impl Slide {
    /// Whether the window `r` reads meets a data region of its level: `false` means the read
    /// would be background only. The window is taken as [`Slide::read`] places it (a level-0
    /// origin, `reduce`); the pixel format is ignored.
    pub(super) async fn has_data_in(&self, r: ReadRequest) -> Result<bool> {
        let rect = self.rect_of(&r)?;
        let regions = self.regions_in(r.image, r.level).await?;
        // a reduced read's window is in pixels 2^reduce level pixels wide
        let scale = |v: i64| v.saturating_mul(1i64 << r.reduce.min(62));
        let side = |v: u32| u64::from(v).saturating_mul(1u64 << r.reduce.min(63));
        Ok(meets(
            &regions,
            scale(rect.x),
            scale(rect.y),
            side(rect.w),
            side(rect.h),
        ))
    }

    /// Whether the window a read request reads meets a data region of its level, from async
    /// code: `false` means the read would be background only. The window is placed as
    /// [`Slide::read`] places it (level-0 origin, `reduce`); the pixel format is ignored.
    ///
    /// # Errors
    ///
    /// As [`Slide::data_regions_async`], and an image the slide does not have.
    pub async fn has_data_of_async(&self, r: impl Into<ReadRequest>) -> Result<bool> {
        let (s, r) = (self.clone(), r.into());
        self.engine.run(async move { s.has_data_in(r).await }).await
    }

    /// Whether a window intersects any data at this level.
    pub async fn has_data_async(
        &self,
        level: usize,
        x: i64,
        y: i64,
        w: u64,
        h: u64,
    ) -> Result<bool> {
        let regions = self.data_regions_async(level).await?;
        Ok(meets(&regions, x, y, w, h))
    }
}
