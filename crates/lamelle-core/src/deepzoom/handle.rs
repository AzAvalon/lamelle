//! [`DeepZoom`]: a pyramid over a slide, its geometry and tile reads.

use std::{
    fmt,
    sync::{Arc, Mutex},
};

use crate::{
    api::{Image, Slide},
    core::{
        buf::PoolBuf,
        chunk::Chunk,
        error::{CorruptKind, Error, InvalidRequest, Limit, Result, corrupt, refuses_reduce},
        exec::{DecodeJob, ExtraGroup, ExtraLevel, Mode, ReadJob, read_owned, read_owned_cached},
        geom::{Extent, Rect, Size},
        limits::Limits,
        pixel::PixelFormat,
        plan,
        sync::lock,
    },
};

use super::{
    compose::{LevelSynth, MAX_THUMBNAIL_PIXELS, ResizeJob, Source, layout_of, region_under},
    options::DeepZoomOptions,
    pyramid::{Bounds, NativeLevel, Pyramid, TileRegion},
    resize::{self, crop_inside},
};

/// A Deep Zoom pyramid over a slide: its geometry, computed once, and tile reads. Cheap to
/// clone (the slide is a shared handle), `Send + Sync`.
#[derive(Clone)]
pub struct DeepZoom {
    slide: Slide,
    options: DeepZoomOptions,
    pyramid: Arc<Pyramid>,
    /// With [`DeepZoomOptions::composed_levels`]: the levels made of blocks.
    blocks: Option<Arc<Blocks>>,
}

/// The levels of a pyramid made of blocks, registered as extra levels of the slide while a
/// handle of the pyramid lives.
struct Blocks {
    /// The number of the pyramid's options in block keys: shared by the pyramids whose options
    /// give the same blocks (all but the tile size and the overlap).
    options: u32,
    /// The composed levels and the levels they are made from (`None` when there is none),
    /// registered while the pyramid lives.
    _group: Option<Arc<ExtraGroup>>,
    /// The extra level of each Deep Zoom level in `group`.
    levels: Vec<Option<u16>>,
    /// Levels a thumbnail is resized from that `group` does not hold, one group each.
    more: Mutex<Vec<(usize, Arc<ExtraGroup>)>>,
}

/// Bits of a block variant below the option set's number: the Deep Zoom level (a pyramid has at
/// most 65 levels, one per halving of a `u64` side).
const LEVEL_BITS: u32 = 7;

/// The group key of a pyramid's composed levels, apart from the levels a thumbnail adds one by
/// one (keyed by their level, below this).
const ALL_LEVELS: u32 = (1 << LEVEL_BITS) - 1;

impl fmt::Debug for DeepZoom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeepZoom")
            .field("options", &self.options)
            .field("levels", &self.pyramid.dimensions)
            .finish_non_exhaustive()
    }
}

impl DeepZoom {
    /// The pyramid of `slide` (a handle is kept).
    ///
    /// # Errors
    ///
    /// [`InvalidRequest::Settings`] for a tile size of 0, an overlap larger than the tile size,
    /// a tolerance that is negative or not finite, or a pixel format other than `Rgb8` and
    /// `Rgba8`.
    pub fn new(slide: &Slide, options: DeepZoomOptions) -> Result<DeepZoom> {
        if !matches!(options.pixel_format, PixelFormat::Rgb8 | PixelFormat::Rgba8) {
            return Err(InvalidRequest::Settings(
                format!(
                    "Deep Zoom tiles are Rgb8 or Rgba8, not {:?}",
                    options.pixel_format
                )
                .into(),
            )
            .into());
        }
        let levels: Vec<NativeLevel> = slide
            .levels()
            .iter()
            .map(|l| NativeLevel {
                width: l.width,
                height: l.height,
                downsample: l.downsample,
            })
            .collect();
        let bounds = options.limit_bounds.then(|| bounds_of(slide));
        let pyramid = Arc::new(Pyramid::new(&levels, bounds, &options)?);
        let blocks = if options.composed_levels {
            // `Send` and `Sync` on every target with threads; a browser module has one thread
            #[allow(
                clippy::arc_with_non_send_sync,
                reason = "in a browser the engine's values stay on its one thread"
            )]
            Some(Arc::new(register(slide, &pyramid, &options)?))
        } else {
            None
        };
        Ok(DeepZoom {
            slide: slide.clone(),
            options,
            pyramid,
            blocks,
        })
    }

    /// The slide the tiles are read from.
    #[must_use]
    pub fn slide(&self) -> &Slide {
        &self.slide
    }

    /// The settings of the pyramid.
    #[must_use]
    pub fn options(&self) -> &DeepZoomOptions {
        &self.options
    }

    /// Number of Deep Zoom levels: level 0 is 1 x 1 px, the last one the full resolution.
    #[must_use]
    pub fn level_count(&self) -> usize {
        self.pyramid.dimensions.len()
    }

    /// Width and height of each Deep Zoom level, coarsest (1 x 1) first.
    #[must_use]
    pub fn level_dimensions(&self) -> &[(u64, u64)] {
        &self.pyramid.dimensions
    }

    /// Columns and rows of tiles of each Deep Zoom level.
    #[must_use]
    pub fn level_tiles(&self) -> &[(u64, u64)] {
        &self.pyramid.tiles
    }

    /// Tiles of all levels together.
    #[must_use]
    pub fn tile_count(&self) -> u64 {
        self.pyramid
            .tiles
            .iter()
            .fold(0u64, |n, &(c, r)| n.saturating_add(c.saturating_mul(r)))
    }

    /// The native region tile (`col`, `row`) of Deep Zoom level `level` is read from, and its
    /// size.
    ///
    /// For the levels made from the next finer level ([`DeepZoom::composed`]), the region the
    /// tile covers: those tiles are not read from it.
    ///
    /// # Errors
    ///
    /// [`InvalidRequest::DeepZoomLevel`] or [`InvalidRequest::DeepZoomTile`].
    pub fn tile_region(&self, level: usize, col: u64, row: u64) -> Result<TileRegion> {
        self.pyramid.tile_region(level, col, row)
    }

    /// Whether Deep Zoom level `level` is made from the next finer level rather than read from a
    /// native level: with [`DeepZoomOptions::composed_levels`] only (false for every level
    /// without it), the levels above the coarsest native one but the first (more than 3
    /// native pixels per pixel), and those reading a native level more than 8 times finer
    /// (native levels more than 16 times apart). Their reads would grow with the slide (a
    /// slide without small levels reads its whole base level for one overview tile); made from
    /// the next finer level, each pixel from four, through blocks kept in the engine's Deep
    /// Zoom cache ([`EngineBuilder::deepzoom_cache`](crate::EngineBuilder::deepzoom_cache)),
    /// every read stays within a few times the tile size, and a pyramid's overview levels read
    /// each pixel of the level they start from once. Pixels are those of a resize in steps of 2
    /// instead of one.
    #[must_use]
    pub fn composed(&self, level: usize) -> bool {
        self.options.composed_levels && self.pyramid.composed(level)
    }

    /// Tile (`col`, `row`) of Deep Zoom level `level`, in [`DeepZoomOptions::pixel_format`],
    /// without blocking the caller's executor: the reads are [`Slide::read_async`]'s, and the
    /// resize runs on the engine's decode pool.
    ///
    /// # Errors
    ///
    /// [`InvalidRequest::DeepZoomLevel`] or [`InvalidRequest::DeepZoomTile`];
    /// [`Error::LimitExceeded`] before anything is allocated when the tile or the native region
    /// it reads passes [`Limits::read_bytes`]: without
    /// [`DeepZoomOptions::composed_levels`], the overview tiles of a slide without small levels
    /// read a large part of its base level (all of it for the top tiles); and the errors of
    /// the reads.
    pub async fn tile_async(&self, level: usize, col: u64, row: u64) -> Result<Image> {
        self.tile_in(level, col, row, Mode::Pool).await
    }

    pub(crate) async fn tile_in(
        &self,
        level: usize,
        col: u64,
        row: u64,
        mode: Mode,
    ) -> Result<Image> {
        let timer = self.slide.timer();
        let got = self.tile_untimed(level, col, row, mode).await;
        timer.end(&got, Image::pixels);
        got
    }

    async fn tile_untimed(&self, level: usize, col: u64, row: u64, mode: Mode) -> Result<Image> {
        if self.composed(level) {
            let (x, y, w, h) = self.pyramid.tile_rect(level, col, row)?;
            return self.read_blocks(level, x, y, w, h, mode).await;
        }
        let r = self.tile_region(level, col, row)?;
        self.render(r, mode).await
    }

    /// The pyramid's image fitting in `max_width` x `max_height`, aspect ratio kept (each side
    /// rounded, at least 1 px), in [`DeepZoomOptions::pixel_format`]: never larger than the
    /// pyramid's full resolution. Made off the caller's executor.
    ///
    /// Without [`DeepZoomOptions::composed_levels`] (the default), OpenSlide's way: the native
    /// region of the coarsest Deep Zoom level at least that large (the coarsest native level
    /// large enough, as the pyramid's level selection picks it) read whole, resized once. A
    /// slide without small levels reads its whole base level: past [`Limits::read_bytes`] that
    /// fails before allocating it.
    ///
    /// With it, resized from that Deep Zoom level made of blocks ([`DeepZoom::composed`]):
    /// memory stays within about 5 times the thumbnail's bytes plus the Deep Zoom cache,
    /// whatever the slide, and the blocks it reads serve the pyramid's overview tiles too.
    ///
    /// # Errors
    ///
    /// [`InvalidRequest::Settings`] for a size of 0; [`Error::LimitExceeded`] for a thumbnail
    /// of more than [`MAX_THUMBNAIL_PIXELS`] ([`Limit::ThumbnailPixels`]), or a read past
    /// [`Limits::read_bytes`]; the
    /// errors of the reads.
    pub async fn thumbnail_async(&self, max_width: u32, max_height: u32) -> Result<Image> {
        self.thumbnail_in(max_width, max_height, Mode::Pool).await
    }

    pub(crate) async fn thumbnail_in(
        &self,
        max_width: u32,
        max_height: u32,
        mode: Mode,
    ) -> Result<Image> {
        let (z, tw, th) = self.thumbnail_plan(max_width, max_height)?;
        let (lw, lh) = self.pyramid.dimensions[z];
        if !self.options.composed_levels {
            let mut r = self.pyramid.rect_region(z, 0, 0, lw, lh);
            (r.tile_width, r.tile_height) = (tw, th);
            return self.render(r, mode).await;
        }
        let image = self.read_blocks(z, 0, 0, lw, lh, mode).await?;
        self.resize(image, None, tw, th, mode)
            .await?
            .ok_or_else(not_resized)
    }

    /// The level a thumbnail is resized from, and its size.
    fn thumbnail_plan(&self, max_width: u32, max_height: u32) -> Result<(usize, u32, u32)> {
        if max_width == 0 || max_height == 0 {
            return Err(InvalidRequest::Settings(
                format!("thumbnail of {max_width}x{max_height} pixels: at least 1x1").into(),
            )
            .into());
        }
        let dims = &self.pyramid.dimensions;
        let (w, h) = *dims
            .last()
            .ok_or_else(|| corrupt(CorruptKind::Inconsistent, "no Deep Zoom level"))?;
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the thumbnail scale: a ratio of two sides, rounded and clamped"
        )]
        let (tw, th) = {
            let scale = (f64::from(max_width) / w as f64)
                .min(f64::from(max_height) / h as f64)
                .min(1.0);
            let side = |v: u64, max: u32| {
                ((v as f64 * scale).round() as u64).clamp(1, u64::from(max)) as u32
            };
            (side(w, max_width), side(h, max_height))
        };
        let pixels = u64::from(tw) * u64::from(th);
        if pixels > MAX_THUMBNAIL_PIXELS {
            return Err(crate::core::error::exceeded(
                Limit::ThumbnailPixels,
                pixels,
                MAX_THUMBNAIL_PIXELS,
            ));
        }
        // the full-resolution level always is that large
        let z = dims
            .iter()
            .position(|&(lw, lh)| lw >= u64::from(tw) && lh >= u64::from(th))
            .unwrap_or(dims.len() - 1);
        Ok((z, tw, th))
    }

    fn bytes_per_pixel(&self) -> u64 {
        u64::try_from(self.options.pixel_format.bytes_per_pixel()).unwrap_or(u64::MAX)
    }

    /// The limits of the slide's reads.
    fn limits(&self) -> &Limits {
        self.slide
            .state()
            .limits
            .as_deref()
            .unwrap_or_else(|| self.slide.engine().core().limits())
    }

    /// Refuses a `w` x `h` image past `Limits::read_bytes`, before its read and its allocation.
    fn check_size(&self, w: u64, h: u64) -> Result<()> {
        self.limits().within(
            Limit::ReadBytes,
            w.saturating_mul(h).saturating_mul(self.bytes_per_pixel()),
        )
    }

    /// The tile of region `r`: read (reduced first, with
    /// [`DeepZoomOptions::reduced_decode`]), then resized.
    async fn render(&self, r: TileRegion, mode: Mode) -> Result<Image> {
        let format = self.options.pixel_format;
        // the tile itself, before its read and its allocation: it can be larger than its region
        self.check_size(u64::from(r.tile_width), u64::from(r.tile_height))?;
        let native = self
            .slide
            .levels()
            .get(r.level)
            .map(|l| (l.width, l.height));
        if let Some(q) = native.and_then(|n| reduced(self.options.reduced_decode, &r, n)) {
            let request = crate::ReadRequest::at_level(r.level, q.x, q.y, q.w, q.h)
                .with_format(format)
                .with_reduce(q.shift);
            match self.slide.read_in(request, mode).await {
                Ok(image) => {
                    let t = self
                        .resize(image, Some(q.crop), r.tile_width, r.tile_height, mode)
                        .await?;
                    if let Some(t) = t {
                        return Ok(t);
                    }
                }
                // the level does not read that window reduced: read it whole
                Err(e) if refuses_reduce(&e) => {}
                Err(e) => return Err(e),
            }
        }
        let request =
            crate::ReadRequest::at_level(r.level, r.x, r.y, r.width, r.height).with_format(format);
        let image = self.slide.read_in(request, mode).await?;
        self.resize(image, None, r.tile_width, r.tile_height, mode)
            .await?
            .ok_or_else(not_resized)
    }

    /// `image` (its part `crop`) resized to `width` x `height`: on this thread for a blocking
    /// call, as a job of the decode pool for an async one. `None` when the crop is not inside
    /// the image (the caller reads the region whole).
    async fn resize(
        &self,
        image: Image,
        crop: Option<[f64; 4]>,
        width: u32,
        height: u32,
        mode: Mode,
    ) -> Result<Option<Image>> {
        let format = image.format();
        if let Some(c) = crop
            && !crop_inside(c, image.width(), image.height(), width, height)
        {
            return Ok(None);
        }
        if crop.is_none() && (image.width(), image.height()) == (width, height) {
            return Ok(Some(image));
        }
        let filter = self.options.resize_filter;
        if mode == Mode::Caller {
            let src = resize::View {
                width: image.width(),
                height: image.height(),
                format,
                data: image.as_bytes(),
            };
            let out = match crop {
                Some(c) => resize::resize_crop_view(src, c, width, height, filter),
                None => resize::resize_view(src, width, height, filter),
            };
            return Ok(out.map(|t| Image::new(t.width, t.height, t.format, t.data)));
        }
        let input = Chunk::U8 {
            size: Size {
                w: image.width(),
                h: image.height(),
            },
            layout: layout_of(format),
            data: PoolBuf::detached(image.into_bytes()),
        }
        .checked()?;
        let job = DecodeJob::Compose {
            synth: Arc::new(ResizeJob {
                format,
                filter,
                crop,
            }),
            piece: Rect::new(0, 0, width, height),
            inputs: vec![Arc::new(input)],
            limits: self.slide.state().limits.clone(),
        };
        match self.slide.engine().core().pool().submit(job).await? {
            Chunk::U8 { size, data, .. } => {
                Ok(Some(Image::new(size.w, size.h, format, data.into_vec())))
            }
            _ => Err(not_resized()),
        }
    }

    /// Rectangle (`x`, `y`) `w` x `h` of Deep Zoom level `z`, out of its blocks.
    async fn read_blocks(
        &self,
        z: usize,
        x: u64,
        y: u64,
        w: u64,
        h: u64,
        mode: Mode,
    ) -> Result<Image> {
        self.check_size(w, h)?;
        let rect = (x, y, w, h);
        let level = self.block_level(z)?;
        let (Ok(x), Ok(y), Ok(w), Ok(h)) = (
            i64::try_from(x),
            i64::try_from(y),
            u32::try_from(w),
            u32::try_from(h),
        ) else {
            return Err(corrupt(
                CorruptKind::OutOfRange,
                "a Deep Zoom rectangle past the pixels a read takes",
            ));
        };
        let format = self.options.pixel_format;
        let job = ReadJob {
            slide: self.slide.state(),
            image: 0,
            level,
            rect: Rect::new(x, y, w, h),
            reduce: 0,
            cache: true,
        };
        let core = self.slide.engine().core();
        let data = match read_owned_cached(core, job, format)? {
            Some(data) => data,
            // some blocks are to be made: from what the slide takes as one read
            None => {
                self.check_under(z, rect)?;
                read_owned(core, job, format, mode).await?
            }
        };
        Ok(Image::new(w, h, format, data))
    }

    /// Asks the slide whether it takes, as one read, what the blocks of a rectangle of Deep Zoom
    /// level `z` are made from: each block is a read of its own, of a small part of it.
    fn check_under(&self, z: usize, rect: (u64, u64, u64, u64)) -> Result<()> {
        let outside = || {
            corrupt(
                CorruptKind::OutOfRange,
                "a Deep Zoom rectangle without a native region",
            )
        };
        let r = region_under(&self.pyramid, z, rect).ok_or_else(outside)?;
        let level = u16::try_from(r.level).map_err(|_| outside())?;
        let under = Rect::new(r.x, r.y, r.width, r.height);
        plan::check_read(&self.slide.state().desc, 0, level, under)
    }

    /// The extra level of Deep Zoom level `z`'s blocks. A level the composed levels do not use
    /// (a thumbnail's) is registered on first use and kept with the pyramid.
    fn block_level(&self, z: usize) -> Result<u16> {
        let blocks = self.blocks.as_ref().ok_or_else(|| {
            corrupt(
                CorruptKind::Inconsistent,
                "a Deep Zoom pyramid without composed levels has no blocks",
            )
        })?;
        if let Some(Some(level)) = blocks.levels.get(z) {
            return Ok(*level);
        }
        let mut more = lock(&blocks.more);
        if let Some((_, g)) = more.iter().find(|(lz, _)| *lz == z) {
            return first_level(g);
        }
        let group = register_levels(
            &self.slide,
            &self.pyramid,
            &self.options,
            blocks.options,
            &[z],
            group_key(blocks.options, z)?,
        )?;
        let level = first_level(&group)?;
        more.push((z, group));
        Ok(level)
    }
}

fn first_level(group: &ExtraGroup) -> Result<u16> {
    group.levels().first().copied().ok_or_else(|| {
        corrupt(
            CorruptKind::Inconsistent,
            "a Deep Zoom level group holds no level",
        )
    })
}

fn not_resized() -> Error {
    corrupt(
        CorruptKind::Inconsistent,
        "a Deep Zoom read cannot be resized to its tile",
    )
}

/// The key of the group of Deep Zoom level `z` (or [`ALL_LEVELS`]) of option set `options`; the
/// same layout is the variant of its blocks.
fn group_key(options: u32, z: usize) -> Result<u32> {
    let z = u32::try_from(z)
        .ok()
        .filter(|&z| z <= ALL_LEVELS)
        .ok_or_else(|| corrupt(CorruptKind::OutOfRange, "a Deep Zoom level past 127"))?;
    options
        .checked_shl(LEVEL_BITS)
        .filter(|v| v >> LEVEL_BITS == options)
        .map(|v| v | z)
        .ok_or_else(|| corrupt(CorruptKind::OutOfRange, "a Deep Zoom option set past 2^25"))
}

/// Registers the composed levels of `pyramid` and the levels they are made from.
fn register(slide: &Slide, pyramid: &Arc<Pyramid>, options: &DeepZoomOptions) -> Result<Blocks> {
    let n = pyramid.dimensions.len();
    let mut made = vec![false; n];
    for z in (0..n).filter(|&z| pyramid.composed(z)) {
        made[z] = true;
        if let Some(next) = made.get_mut(z + 1) {
            *next = true;
        }
    }
    let list: Vec<usize> = (0..n).filter(|&z| made[z]).collect();
    // blocks do not depend on the tile size or overlap
    let key = format!(
        "{:?}",
        DeepZoomOptions {
            tile_size: 0,
            overlap: 0,
            ..*options
        }
    );
    let id = slide
        .engine()
        .core()
        .variant_of(key.as_bytes(), 1 << (32 - LEVEL_BITS))?;
    let mut levels = vec![None; n];
    let group = if list.is_empty() {
        None
    } else {
        let group = register_levels(
            slide,
            pyramid,
            options,
            id,
            &list,
            group_key(id, ALL_LEVELS as usize)?,
        )?;
        for (&z, &level) in list.iter().zip(group.levels()) {
            levels[z] = Some(level);
        }
        Some(group)
    };
    Ok(Blocks {
        options: id,
        _group: group,
        levels,
        more: Mutex::new(Vec::new()),
    })
}

/// Registers the Deep Zoom levels `list` (ascending) of option set `id` as one group under
/// `key`: a composed level is made from the next finer one, which must be in `list` too; any
/// other is read from its native level.
fn register_levels(
    slide: &Slide,
    pyramid: &Arc<Pyramid>,
    options: &DeepZoomOptions,
    id: u32,
    list: &[usize],
    key: u32,
) -> Result<Arc<ExtraGroup>> {
    let natives: Vec<(u64, u64)> = slide.levels().iter().map(|l| (l.width, l.height)).collect();
    slide.state().extra_group(0, key, list.len(), |numbers| {
        let number = |z: usize| {
            list.iter()
                .position(|&l| l == z)
                .and_then(|i| numbers.get(i).copied())
        };
        let mut out = Vec::with_capacity(list.len());
        // the nesting a read of these levels may take: the pyramid's level count (the longest
        // composed chain); the executor keeps 16 when that is more, and a `derive_depth` the
        // caller set instead
        let depth = u32::try_from(pyramid.dimensions.len()).unwrap_or(u32::MAX);
        for &z in list.iter().rev() {
            let (w, h) = pyramid.dimensions[z];
            let finer = if pyramid.composed(z) && options.composed_levels {
                number(z + 1).map(|level| (level, pyramid.dimensions[z + 1]))
            } else {
                None
            };
            let source = match finer {
                Some((level, (width, height))) => Source::Finer {
                    level,
                    width,
                    height,
                },
                None => {
                    let native = pyramid
                        .rect_region_checked(z, 0, 0, 1, 1)
                        .and_then(|r| natives.get(r.level).copied())
                        .ok_or_else(|| {
                            corrupt(
                                CorruptKind::Inconsistent,
                                "a Deep Zoom level without a native level",
                            )
                        })?;
                    Source::Native {
                        pyramid: Arc::clone(pyramid),
                        z,
                        native,
                        reduced_decode: options.reduced_decode,
                    }
                }
            };
            out.push(ExtraLevel {
                image: 0,
                extent: Extent { w, h },
                synth: Arc::new(LevelSynth::new(
                    (w, h),
                    group_key(id, z)?,
                    options.pixel_format,
                    options.resize_filter,
                    source,
                )),
                depth,
            });
        }
        out.reverse();
        Ok(out)
    })
}

/// The slide's non-empty rectangle in level-0 pixels: the `openslide.bounds-*` properties, each
/// missing one defaulting to the full image (`deepzoom.py`'s defaults).
#[allow(
    clippy::cast_precision_loss,
    reason = "the bounds: integer properties as doubles, exact up to 2^53"
)]
fn bounds_of(slide: &Slide) -> Bounds {
    let get = |k: &str| {
        slide
            .properties()
            .get(&format!("openslide.bounds-{k}"))
            .and_then(|v| v.parse::<i64>().ok())
    };
    let (w0, h0) = slide
        .levels()
        .first()
        .map_or((0, 0), |l| (l.width, l.height));
    let positive = |v: Option<i64>| v.filter(|&v| v > 0).map(|v| v as f64);
    Bounds {
        x: get("x").unwrap_or(0) as f64,
        y: get("y").unwrap_or(0) as f64,
        width: positive(get("width")).unwrap_or(w0 as f64),
        height: positive(get("height")).unwrap_or(h0 as f64),
    }
}

/// A tile region read at 1/2^`shift`: the window in the reduced level, and the region's part of
/// it (left, top, width, height in reduced pixels, fractional).
#[derive(Clone, Copy, Debug)]
pub(super) struct Reduced {
    pub shift: u8,
    pub x: i64,
    pub y: i64,
    pub w: u32,
    pub h: u32,
    pub crop: [f64; 4],
}

/// The reduced read of tile region `r` of a native level of size `native`
/// ([`DeepZoomOptions::reduced_decode`], `on`): the most halvings (3 at most, 1/8) leaving the
/// region at least as large as its tile.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the reduced read: the ratio is at least 2, the shift at most 3, offsets below d"
)]
pub(super) fn reduced(on: bool, r: &TileRegion, native: (u64, u64)) -> Option<Reduced> {
    if !on || r.tile_width == 0 || r.tile_height == 0 {
        return None;
    }
    let ratio = (f64::from(r.width) / f64::from(r.tile_width))
        .min(f64::from(r.height) / f64::from(r.tile_height));
    // NaN cannot happen (sizes above 0), and is refused too
    if ratio.is_nan() || ratio < 2.0 {
        return None;
    }
    let shift = (ratio.log2().floor() as u32).min(3);
    let d = 1i64 << shift;
    // the reduced pixels covering the region, within the reduced level
    let end = |side: u64| i64::try_from(side.div_ceil(d as u64)).ok();
    let span = |start: i64, len: u32, side: u64| -> Option<(i64, u32, f64, f64)> {
        let stop = start.checked_add(i64::from(len))?;
        let (a, b) = (
            start.div_euclid(d),
            stop.checked_add(d - 1)?.div_euclid(d).min(end(side)?),
        );
        let n = u32::try_from(b.checked_sub(a)?).ok().filter(|&n| n > 0)?;
        // the region's exact part of them, for the resize
        let left = (start - a * d) as f64 / d as f64;
        let width = (f64::from(len) / d as f64).min(f64::from(n) - left);
        Some((a, n, left, width))
    };
    let (x, w, cl, cw) = span(r.x, r.width, native.0)?;
    let (y, h, ct, ch) = span(r.y, r.height, native.1)?;
    Some(Reduced {
        shift: u8::try_from(shift).ok()?,
        x,
        y,
        w,
        h,
        crop: [cl, ct, cw, ch],
    })
}

impl Slide {
    /// The slide's image fitting in `max_width` x `max_height`, aspect ratio kept, RGB, made off
    /// the caller's executor: the [`DeepZoom::thumbnail_async`] of a pyramid with the default
    /// options, so without composed levels: the coarsest native level large enough read whole
    /// and resized once, as OpenSlide's `get_thumbnail` (a slide without small levels reads its
    /// base level, refused past [`Limits::read_bytes`]).
    ///
    /// For a thumbnail in bounded memory whatever the slide, made of cached blocks: a pyramid
    /// with [`DeepZoomOptions::with_composed_levels`].
    ///
    /// # Errors
    ///
    /// As [`DeepZoom::thumbnail_async`].
    pub async fn thumbnail_async(&self, max_width: u32, max_height: u32) -> Result<Image> {
        self.thumbnail_in(max_width, max_height, Mode::Pool).await
    }

    /// [`Slide::thumbnail_async`], in `mode`.
    pub(crate) async fn thumbnail_in(
        &self,
        max_width: u32,
        max_height: u32,
        mode: Mode,
    ) -> Result<Image> {
        DeepZoom::new(self, DeepZoomOptions::default())?
            .thumbnail_in(max_width, max_height, mode)
            .await
    }
}

#[cfg(test)]
mod tests {
    use lamelle_testkit::slides::{TempDir, tiled_tiff};

    use super::*;
    use crate::core::{
        plan::{PlanError, Tables},
        source::{DecodeCx, DerivedKey, Input, Synthesize},
    };
    use crate::{
        Engine,
        core::{source::CacheClass, task::block_on},
        deepzoom::{LevelSelection, ResizeFilter},
    };

    /// A single-level `w` x `h` slide of 256 px uncompressed tiles of a fine pattern, so that
    /// filters and level choices give other pixels.
    #[allow(clippy::cast_possible_truncation, reason = "a pattern of bytes")]
    fn patterned(name: &str, w: u32, h: u32) -> (std::path::PathBuf, TempDir) {
        let t = 256;
        let bytes = tiled_tiff(w, h, t, &[], |c, r| {
            let mut d = Vec::with_capacity((t * t * 3) as usize);
            for y in 0..t {
                for x in 0..t {
                    let (gx, gy) = (c * t + x, r * t + y);
                    d.extend_from_slice(&[(gx * 7) as u8, (gy * 13) as u8, ((gx ^ gy) * 3) as u8]);
                }
            }
            d
        });
        let dir = TempDir::new(name);
        let p = dir.0.join("s.tif");
        std::fs::write(&p, bytes).unwrap();
        (p, dir)
    }

    /// The finest composed level of `dz`.
    fn finest_composed(dz: &DeepZoom) -> usize {
        (0..dz.level_count())
            .rev()
            .find(|&z| dz.composed(z))
            .unwrap()
    }

    /// Two opens of one file share a slide id; pyramids of other options on each never share a
    /// block, whichever reads first.
    #[test]
    fn two_opens_with_other_options_keep_their_blocks() {
        let (path, _dir) = patterned("dz-two-opens", 3000, 2000);
        let nearest = DeepZoomOptions::default()
            .with_composed_levels(true)
            .with_resize_filter(ResizeFilter::Nearest);
        let lanczos = DeepZoomOptions::default().with_composed_levels(true);
        let alone = |options| {
            let s = Engine::builder().build().unwrap().open(&path).unwrap();
            let dz = DeepZoom::new(&s, options).unwrap();
            let z = finest_composed(&dz);
            dz.tile(z, 0, 0).unwrap().into_bytes()
        };
        let (want_nearest, want_lanczos) = (alone(nearest), alone(lanczos));
        assert_ne!(want_nearest, want_lanczos, "the filters give other pixels");
        let engine = Engine::builder().build().unwrap();
        let (a, b) = (engine.open(&path).unwrap(), engine.open(&path).unwrap());
        assert_eq!(a.state().id, b.state().id, "one content, one id");
        let adz = DeepZoom::new(&a, nearest).unwrap();
        let bdz = DeepZoom::new(&b, lanczos).unwrap();
        let z = finest_composed(&adz);
        assert_eq!(adz.tile(z, 0, 0).unwrap().into_bytes(), want_nearest);
        assert_eq!(bdz.tile(z, 0, 0).unwrap().into_bytes(), want_lanczos);
        // the other way round on the same engine: B's level selection differs too
        let cdz = DeepZoom::new(&b, nearest.with_level_selection(LevelSelection::Finer)).unwrap();
        let ddz = DeepZoom::new(&a, lanczos).unwrap();
        assert_eq!(ddz.tile(z, 0, 0).unwrap().into_bytes(), want_lanczos);
        assert_eq!(cdz.tile(z, 0, 0).unwrap().into_bytes(), want_nearest);
    }

    /// Pyramids made and dropped add no extra level to the slide: a pyramid of the options of
    /// one alive shares its levels, and the levels of the last one dropped are released.
    #[test]
    fn pyramids_made_again_add_no_levels() {
        let (path, _dir) = patterned("dz-handles", 1000, 800);
        let slide = Engine::builder().build().unwrap().open(&path).unwrap();
        let options = DeepZoomOptions::default().with_composed_levels(true);
        let kept = DeepZoom::new(&slide, options).unwrap();
        let held = slide.state().extra_count();
        assert!(held > 0);
        for i in 0..10_000u32 {
            let dz = DeepZoom::new(&slide, options.with_tile_size(100 + i % 7)).unwrap();
            assert_eq!(slide.state().extra_count(), held, "handle {i}");
            drop(dz);
        }
        // other options while the first lives: their own levels, released with them
        for i in 0..2_000u32 {
            let other = options.with_resize_filter(if i % 2 == 0 {
                ResizeFilter::Box
            } else {
                ResizeFilter::Bilinear
            });
            let dz = DeepZoom::new(&slide, other).unwrap();
            assert_eq!(slide.state().extra_count(), 2 * held);
            drop(dz);
            assert_eq!(slide.state().extra_count(), held);
        }
        drop(kept);
        assert_eq!(slide.state().extra_count(), 0, "every level released");
        // registered again: the same blocks, from the cache
        let dz = DeepZoom::new(&slide, options).unwrap();
        let z = finest_composed(&dz);
        let core = slide.engine().core().clone();
        let _ = dz.tile(z, 0, 0).unwrap();
        let misses = core.cache(CacheClass::Derived).stats().misses;
        let again = DeepZoom::new(&slide, options.with_tile_size(512)).unwrap();
        let _ = again.tile(z, 0, 0).unwrap();
        assert_eq!(core.cache(CacheClass::Derived).stats().misses, misses);
    }

    /// Composed blocks are claimed in the derived cache, not beside decoded tiles.
    #[test]
    fn composed_tiles_use_the_derived_cache() {
        let (path, _dir) = patterned("dz-cache", 1200, 900);
        let slide = Engine::builder().build().unwrap().open(&path).unwrap();
        let core = slide.engine().core().clone();
        let dz = DeepZoom::new(
            &slide,
            DeepZoomOptions::default().with_composed_levels(true),
        )
        .unwrap();
        let z = finest_composed(&dz);
        let tiles_before = core.cache(CacheClass::Chunks).stats().entries;
        let _ = dz.tile(z, 0, 0).unwrap();
        let derived = core.cache(CacheClass::Derived).stats();
        assert!(derived.entries > 0 && derived.misses > 0, "{derived:?}");
        let _ = dz.tile(z, 0, 0).unwrap();
        assert!(core.cache(CacheClass::Derived).stats().hits > derived.hits);
        assert!(core.cache(CacheClass::Chunks).stats().entries >= tiles_before);
    }

    /// Six threads read composed tiles while some make and drop pyramids of the same and other
    /// options on the slide: every tile is the one read alone.
    #[test]
    fn composed_readers_beside_registrations() {
        let (path, _dir) = patterned("dz-concurrent", 1200, 900);
        let slide = Engine::builder()
            .threads(4)
            .build()
            .unwrap()
            .open(&path)
            .unwrap();
        let options = DeepZoomOptions::default().with_composed_levels(true);
        let dz = DeepZoom::new(&slide, options).unwrap();
        let levels: Vec<usize> = (0..dz.level_count()).filter(|&z| dz.composed(z)).collect();
        let want: Vec<Vec<u8>> = levels
            .iter()
            .map(|&z| dz.tile(z, 0, 0).unwrap().into_bytes())
            .collect();
        std::thread::scope(|s| {
            for t in 0..6usize {
                let (dz, levels, want, slide) = (&dz, &levels, &want, &slide);
                s.spawn(move || {
                    for i in 0..20usize {
                        if t % 3 == 0 {
                            let other = options.with_resize_filter(ResizeFilter::Box);
                            let _ = DeepZoom::new(slide, other).unwrap();
                            let _ = DeepZoom::new(slide, options).unwrap();
                        }
                        let k = (i + t) % levels.len();
                        let got = if t % 2 == 0 {
                            dz.tile(levels[k], 0, 0).unwrap()
                        } else {
                            block_on(dz.tile_async(levels[k], 0, 0)).unwrap()
                        };
                        assert_eq!(got.as_bytes(), &want[k][..]);
                    }
                });
            }
        });
    }

    /// A pool job that holds its thread until released.
    struct Gate {
        state: Mutex<(bool, bool)>,
        cv: std::sync::Condvar,
    }

    impl Synthesize for Gate {
        fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
            out.push(rect);
        }
        fn key(&self, _: Rect) -> DerivedKey {
            DerivedKey::Uncached
        }
        fn inputs(&self, _: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
            Ok(Vec::new())
        }
        fn compose(&self, _: Rect, _: &[Arc<Chunk>], _: &DecodeCx<'_>) -> Result<Chunk> {
            let mut s = self.state.lock().unwrap();
            s.0 = true;
            self.cv.notify_all();
            while !s.1 {
                s = self.cv.wait(s).unwrap();
            }
            Ok(Chunk::Absent)
        }
    }

    /// An async resize is a job of the decode pool: with the pool's one thread held, it does
    /// not complete until the thread is free (on the caller's thread it would at once).
    #[test]
    fn async_resizes_run_on_the_pool() {
        let (path, _dir) = patterned("dz-pool-resize", 300, 200);
        let slide = Engine::builder()
            .threads(1)
            .build()
            .unwrap()
            .open(&path)
            .unwrap();
        let dz = DeepZoom::new(&slide, DeepZoomOptions::default()).unwrap();
        let image = slide
            .read(crate::ReadRequest::at_level(0, 0, 0, 64, 64))
            .unwrap();
        let gate = Arc::new(Gate {
            state: Mutex::new((false, false)),
            cv: std::sync::Condvar::new(),
        });
        let held = slide.engine().core().pool().submit(DecodeJob::Compose {
            synth: Arc::clone(&gate) as Arc<dyn Synthesize>,
            piece: Rect::new(0, 0, 1, 1),
            inputs: Vec::new(),
            limits: None,
        });
        {
            let mut s = gate.state.lock().unwrap();
            while !s.0 {
                s = gate.cv.wait(s).unwrap();
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let dz = &dz;
            scope.spawn(move || {
                let got = block_on(dz.resize(image, None, 32, 32, Mode::Pool));
                tx.send(got.map(|t| t.map(|t| (t.width(), t.height()))))
                    .unwrap();
            });
            assert!(
                rx.recv_timeout(std::time::Duration::from_millis(300))
                    .is_err(),
                "the resize did not wait for the pool"
            );
            {
                let mut s = gate.state.lock().unwrap();
                s.1 = true;
                gate.cv.notify_all();
            }
            let got = rx.recv().unwrap().unwrap();
            assert_eq!(got, Some((32, 32)));
        });
        let _ = block_on(held);
    }

    /// The crop of a reduced read always lies inside the window it reads, for tiles of any size,
    /// place and ratio (seeded): the reduced block's resize cannot fail on its crop, so it needs
    /// no fallback to the whole read.
    #[test]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        reason = "seeded sizes of a few hundred thousand pixels"
    )]
    fn crops_of_reduced_reads_are_inside() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |m: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % m
        };
        let mut taken = 0;
        for _ in 0..200_000 {
            let native = (1 + next(100_000), 1 + next(100_000));
            let (tile_w, tile_h) = (1 + next(600) as u32, 1 + next(600) as u32);
            let ratio = 1.0 + next(1500) as f64 / 100.0;
            let x = i64::try_from(next(native.0)).unwrap();
            let y = i64::try_from(next(native.1)).unwrap();
            let left_w = native.0 - u64::try_from(x).unwrap();
            let left_h = native.1 - u64::try_from(y).unwrap();
            let width = ((f64::from(tile_w) * ratio).ceil() as u64).clamp(1, left_w) as u32;
            let height = ((f64::from(tile_h) * ratio).ceil() as u64).clamp(1, left_h) as u32;
            let mut r = TileRegion {
                level: 0,
                x,
                y,
                width,
                height,
                tile_width: tile_w,
                tile_height: tile_h,
            };
            if let Some(q) = reduced(true, &r, native) {
                taken += 1;
                assert!(
                    crop_inside(q.crop, q.w, q.h, tile_w, tile_h),
                    "{r:?} {native:?} {q:?}"
                );
            }
            r.tile_width = 0;
            assert!(reduced(true, &r, native).is_none());
        }
        assert!(taken > 10_000, "{taken}");
    }

    /// Async tiles and thumbnails (resized on the pool) are the blocking ones.
    #[test]
    fn async_tiles_match_blocking_tiles() {
        let (path, _dir) = patterned("dz-async", 1200, 900);
        let slide = Engine::builder()
            .threads(2)
            .build()
            .unwrap()
            .open(&path)
            .unwrap();
        for composed in [false, true] {
            for format in [PixelFormat::Rgb8, PixelFormat::Rgba8] {
                let options = DeepZoomOptions::default()
                    .with_composed_levels(composed)
                    .with_pixel_format(format);
                let dz = DeepZoom::new(&slide, options).unwrap();
                for z in 0..dz.level_count() {
                    let a = block_on(dz.tile_async(z, 0, 0)).unwrap();
                    assert_eq!(a.as_bytes(), dz.tile(z, 0, 0).unwrap().as_bytes(), "{z}");
                }
                let a = block_on(dz.thumbnail_async(300, 300)).unwrap();
                assert_eq!(a.as_bytes(), dz.thumbnail(300, 300).unwrap().as_bytes());
            }
        }
    }

    /// The nesting a composed chain may take comes from its own length, never past the
    /// ceiling: the coarsest composed level of a large single-level slide reads through
    /// more than 16 levels of blocks.
    #[test]
    fn long_composed_chains_read() {
        // a single level 2^19 px wide of absent tiles: 20 Deep Zoom levels, 16 or more composed
        let d = TempDir::new("dz-deep");
        let p = d.0.join("wide.tif");
        let tags = [(322, 4, 1, 1 << 16), (323, 4, 1, 16)];
        std::fs::write(
            &p,
            tiled_tiff(1 << 19, 16, 1 << 16, &tags, |_, _| Vec::new()),
        )
        .unwrap();
        let slide = Engine::builder().build().unwrap().open(&p).unwrap();
        let dz = DeepZoom::new(
            &slide,
            DeepZoomOptions::default().with_composed_levels(true),
        )
        .unwrap();
        let composed = (0..dz.level_count()).filter(|&z| dz.composed(z)).count();
        assert!(composed > 16, "{composed} composed levels");
        let t = dz.tile(1, 0, 0).unwrap();
        assert_eq!((t.width(), t.height()), (2, 1));
        // a derive_depth the caller lowered bounds the chain too
        let limits = Limits {
            derive_depth: 8,
            ..Limits::default()
        };
        let slide = Engine::builder()
            .limits(limits)
            .build()
            .unwrap()
            .open(&p)
            .unwrap();
        let dz = DeepZoom::new(
            &slide,
            DeepZoomOptions::default().with_composed_levels(true),
        )
        .unwrap();
        match dz.tile(1, 0, 0) {
            Err(Error::LimitExceeded { max, .. }) => assert_eq!(max, 8),
            other => panic!("{:?}", other.map(|t| t.width())),
        }
        assert!(
            dz.tile(dz.level_count() - 5, 0, 0).is_ok(),
            "a short chain reads"
        );
    }

    /// Group keys keep the option set and the level apart, and refuse what does not fit.
    #[test]
    fn group_keys_hold_the_set_and_the_level() {
        assert_eq!(group_key(1, 0).unwrap(), 1 << LEVEL_BITS);
        assert_eq!(group_key(3, 5).unwrap(), (3 << LEVEL_BITS) | 5);
        assert_eq!(
            group_key(2, ALL_LEVELS as usize).unwrap(),
            (2 << LEVEL_BITS) | ALL_LEVELS
        );
        assert!(group_key(1, 128).is_err());
        assert!(group_key(1 << 25, 0).is_err());
        assert_ne!(group_key(1, 2).unwrap(), group_key(2, 1).unwrap());
    }
}
