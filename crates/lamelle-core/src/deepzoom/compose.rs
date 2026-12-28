//! The levels made from the next finer level ([`DeepZoom::composed`], with
//! [`DeepZoomOptions::composed_levels`](super::DeepZoomOptions::composed_levels)), and resizes
//! run on the decode pool.
//!
//! A level is cut into blocks of [`BLOCK`] px, kept in the engine's Deep Zoom cache
//! ([`CacheClass::Derived`], apart from decoded tiles). A block of a composed level is the four
//! blocks of the next finer level under it, side by side, resized to half; a block of another
//! level (one a composed level is made from, or a thumbnail's) is read and resized as a tile of
//! that rectangle would be. A tile of a composed level is the part of its level's blocks it
//! covers. So a read never covers more than a block of the first level that is not composed (at
//! most 8 native pixels per Deep Zoom pixel), whatever the slide's size, and a pyramid's
//! overview levels read each pixel of the level they start from once.
//!
//! Each such level is an extra level of the slide (`SlideState::extra_group`), its blocks the
//! pieces of a [`Synthesize`] whose variant names the option set and the Deep Zoom level, so
//! two pyramids of other options never share a block, and pyramids of the same options share
//! them whatever their tile size.

use std::sync::Arc;

use crate::core::{
    buf::PoolBuf,
    chunk::Chunk,
    error::{CorruptKind, Result, corrupt},
    geom::{Rect, Size},
    pixel::{PixelFormat, SampleLayout},
    plan::{PlanError, Tables},
    source::{CacheClass, DecodeCx, DerivedKey, Input, Synthesize},
};

use super::{
    handle::{Reduced, reduced},
    options::ResizeFilter,
    pyramid::{Pyramid, TileRegion},
    resize::{self, View},
};

/// Side of a block, in pixels of its Deep Zoom level: independent of the tile size, so that the
/// pyramids of every tile size share them, and a tile size of 1 does not make blocks of 1 px.
pub(super) const BLOCK: u64 = 256;

/// Most pixels of a thumbnail (4096 x 4096) ([`DeepZoom::thumbnail_async`](super::DeepZoom::thumbnail_async)):
/// it is resized from a level at most about twice as large on each side, so a thumbnail needs
/// about 5 times its own bytes.
pub const MAX_THUMBNAIL_PIXELS: u64 = 1 << 24;

/// Where the blocks of a level come from.
pub(super) enum Source {
    /// The next finer Deep Zoom level, extra level `level`, `width` x `height` px: a block is
    /// the rectangle twice its size there, resized to half.
    Finer { level: u16, width: u64, height: u64 },
    /// A native level: a block of Deep Zoom level `z` is read as a tile of its rectangle
    /// would be, from the region the pyramid maps it to. `native` is the size of the native
    /// level, for the reduced read.
    Native {
        pyramid: Arc<Pyramid>,
        z: usize,
        native: (u64, u64),
        reduced_decode: bool,
    },
}

/// One Deep Zoom level made of blocks: an extra level of the slide.
pub(super) struct LevelSynth {
    width: u64,
    height: u64,
    variant: u32,
    format: PixelFormat,
    filter: ResizeFilter,
    source: Source,
}

impl LevelSynth {
    pub(super) fn new(
        (width, height): (u64, u64),
        variant: u32,
        format: PixelFormat,
        filter: ResizeFilter,
        source: Source,
    ) -> LevelSynth {
        LevelSynth {
            width,
            height,
            variant,
            format,
            filter,
            source,
        }
    }

    /// Block (`bx`, `by`): its rectangle, clipped to the level.
    fn cell(&self, bx: u64, by: u64) -> Option<Rect> {
        let x = bx.checked_mul(BLOCK)?;
        let y = by.checked_mul(BLOCK)?;
        if x >= self.width || y >= self.height {
            return None;
        }
        let w = (self.width - x).min(BLOCK);
        let h = (self.height - y).min(BLOCK);
        Some(Rect::new(
            i64::try_from(x).ok()?,
            i64::try_from(y).ok()?,
            u32::try_from(w).ok()?,
            u32::try_from(h).ok()?,
        ))
    }

    /// RGBA pyramids read with alpha: 0 where the slide has no data.
    fn alpha(&self) -> bool {
        self.format == PixelFormat::Rgba8
    }

    /// The native region of a block of a level read from a native level.
    fn region(&self, piece: Rect) -> Option<TileRegion> {
        let Source::Native { pyramid, z, .. } = &self.source else {
            return None;
        };
        let x = u64::try_from(piece.x).ok()?;
        let y = u64::try_from(piece.y).ok()?;
        pyramid.rect_region_checked(*z, x, y, u64::from(piece.w), u64::from(piece.h))
    }
}

impl Synthesize for LevelSynth {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        let width = i64::try_from(self.width).unwrap_or(i64::MAX);
        let height = i64::try_from(self.height).unwrap_or(i64::MAX);
        let (x0, y0) = (rect.x.max(0), rect.y.max(0));
        let (x1, y1) = (rect.x_end().min(width), rect.y_end().min(height));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        // inside the level: non-negative
        let first = |v: i64| u64::try_from(v).unwrap_or(0) / BLOCK;
        let last = |v: i64| u64::try_from(v - 1).unwrap_or(0) / BLOCK;
        for by in first(y0)..=last(y1) {
            for bx in first(x0)..=last(x1) {
                if let Some(cell) = self.cell(bx, by) {
                    out.push(cell);
                }
            }
        }
    }

    fn key(&self, piece: Rect) -> DerivedKey {
        // blocks are row-major in their level; `pieces` gives them, inside the level
        let cols = self.width.div_ceil(BLOCK);
        let col = u64::try_from(piece.x).unwrap_or(0) / BLOCK;
        let row = u64::try_from(piece.y).unwrap_or(0) / BLOCK;
        match row.checked_mul(cols).and_then(|i| i.checked_add(col)) {
            Some(index) => DerivedKey::Chunk(index),
            None => DerivedKey::Uncached,
        }
    }

    fn variant(&self) -> u32 {
        self.variant
    }

    fn cache(&self) -> CacheClass {
        CacheClass::Derived
    }

    fn inputs(&self, piece: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        let alpha = self.alpha();
        match &self.source {
            Source::Finer {
                level,
                width,
                height,
            } => {
                // the next finer level's pixels under it: twice its size, or one less where
                // the finer level's size is odd (its last pixel covers one of them)
                let (fx, fy) = (
                    u64::try_from(piece.x).unwrap_or(0).saturating_mul(2),
                    u64::try_from(piece.y).unwrap_or(0).saturating_mul(2),
                );
                let uw = (2 * u64::from(piece.w)).min(width.saturating_sub(fx));
                let uh = (2 * u64::from(piece.h)).min(height.saturating_sub(fy));
                let (Ok(x), Ok(y), Ok(w), Ok(h)) = (
                    i64::try_from(fx),
                    i64::try_from(fy),
                    u32::try_from(uw),
                    u32::try_from(uh),
                ) else {
                    return Err(PlanError::Fail(outside(piece)));
                };
                Ok(vec![Input::Read {
                    level: *level,
                    rect: Rect::new(x, y, w, h),
                    alpha,
                    reduce: 0,
                    fallback: false,
                }])
            }
            Source::Native {
                native,
                reduced_decode,
                ..
            } => {
                let r = self
                    .region(piece)
                    .ok_or_else(|| PlanError::Fail(outside(piece)))?;
                let level = u16::try_from(r.level).map_err(|_| PlanError::Fail(outside(piece)))?;
                let whole = Rect::new(r.x, r.y, r.width, r.height);
                match reduced(*reduced_decode, &r, *native) {
                    // the reduced read first; read whole only when the level refuses it
                    Some(q) => Ok(vec![
                        Input::Read {
                            level,
                            rect: Rect::new(q.x, q.y, q.w, q.h),
                            alpha,
                            reduce: q.shift,
                            fallback: false,
                        },
                        Input::Read {
                            level,
                            rect: whole,
                            alpha,
                            reduce: 0,
                            fallback: true,
                        },
                    ]),
                    None => Ok(vec![Input::Read {
                        level,
                        rect: whole,
                        alpha,
                        reduce: 0,
                        fallback: false,
                    }]),
                }
            }
        }
    }

    fn compose(&self, piece: Rect, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        let (w, h) = (piece.w, piece.h);
        let resized = match (&self.source, got) {
            (Source::Finer { .. }, [finer]) => {
                resize::resize_view(view(finer, self.format)?, w, h, self.filter)
            }
            (
                Source::Native {
                    native,
                    reduced_decode,
                    ..
                },
                [small, whole],
            ) if matches!(small.as_ref(), Chunk::U8 { .. }) => {
                // the reduced read was taken: its part of the region, resized to the block. The
                // crop is inside the window `reduced` chose with it
                // (`crops_of_reduced_reads_are_inside`), so a fallback to the whole read when it
                // was not is never needed
                let _ = whole;
                let r = self.region(piece).ok_or_else(|| outside(piece))?;
                let q: Reduced =
                    reduced(*reduced_decode, &r, *native).ok_or_else(|| outside(piece))?;
                resize::resize_crop_view(view(small, self.format)?, q.crop, w, h, self.filter)
            }
            (Source::Native { .. }, [_, whole]) | (Source::Native { .. }, [whole]) => {
                resize::resize_view(view(whole, self.format)?, w, h, self.filter)
            }
            _ => None,
        };
        let image = resized.ok_or_else(|| {
            corrupt(
                CorruptKind::Inconsistent,
                "a Deep Zoom block got pixels it cannot be resized from",
            )
        })?;
        Chunk::U8 {
            size: Size { w, h },
            layout: layout_of(self.format),
            data: cx.bufs.pixels_from(&image.data),
        }
        .checked()
    }
}

/// The error of a block the geometry cannot place: never for blocks `pieces` gives.
fn outside(piece: Rect) -> crate::core::error::Error {
    corrupt(
        CorruptKind::OutOfRange,
        format!(
            "Deep Zoom block at {},{} of {}x{} px is outside its level",
            piece.x, piece.y, piece.w, piece.h
        ),
    )
}

/// The native region under the blocks of the rectangle (`x`, `y`) `w` x `h` of Deep Zoom level
/// `z`: its blocks whole, followed down the composed levels to the one read from a native level.
pub(super) fn region_under(
    pyramid: &Pyramid,
    mut z: usize,
    (x, y, w, h): (u64, u64, u64, u64),
) -> Option<TileRegion> {
    let (mut x0, mut x1) = (x, x.saturating_add(w));
    let (mut y0, mut y1) = (y, y.saturating_add(h));
    loop {
        let &(width, height) = pyramid.dimensions.get(z)?;
        (x0, y0) = (x0 / BLOCK * BLOCK, y0 / BLOCK * BLOCK);
        x1 = x1.div_ceil(BLOCK).saturating_mul(BLOCK).min(width);
        y1 = y1.div_ceil(BLOCK).saturating_mul(BLOCK).min(height);
        if !pyramid.composed(z) {
            return pyramid.rect_region_checked(z, x0, y0, x1 - x0, y1 - y0);
        }
        z += 1;
        (x0, x1) = (x0.saturating_mul(2), x1.saturating_mul(2));
        (y0, y1) = (y0.saturating_mul(2), y1.saturating_mul(2));
    }
}

/// The samples of a pyramid of `format`.
pub(super) fn layout_of(format: PixelFormat) -> SampleLayout {
    if format == PixelFormat::Rgba8 {
        SampleLayout::RGBA8
    } else {
        SampleLayout::RGB8
    }
}

/// The pixels of a window a nested read painted, as a resize reads them.
fn view(chunk: &Chunk, format: PixelFormat) -> Result<View<'_>> {
    match chunk {
        Chunk::U8 { size, layout, data } if *layout == layout_of(format) => Ok(View {
            width: size.w,
            height: size.h,
            format,
            data,
        }),
        _ => Err(corrupt(
            CorruptKind::Inconsistent,
            "a Deep Zoom block read pixels of another layout",
        )),
    }
}

/// A resize run as a pool job: one input, the pixels to resize (`crop` of them, when given),
/// to the piece's size. Async reads resize so, off the caller's executor.
pub(super) struct ResizeJob {
    pub format: PixelFormat,
    pub filter: ResizeFilter,
    pub crop: Option<[f64; 4]>,
}

impl Synthesize for ResizeJob {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        out.push(rect);
    }

    fn key(&self, _: Rect) -> DerivedKey {
        DerivedKey::Uncached
    }

    fn inputs(&self, _: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        Ok(Vec::new())
    }

    fn compose(&self, piece: Rect, got: &[Arc<Chunk>], _: &DecodeCx<'_>) -> Result<Chunk> {
        let [src] = got else {
            return Err(corrupt(
                CorruptKind::Inconsistent,
                "a resize got another number of images than one",
            ));
        };
        let src = view(src, self.format)?;
        let image = match self.crop {
            Some(crop) => resize::resize_crop_view(src, crop, piece.w, piece.h, self.filter),
            None => resize::resize_view(src, piece.w, piece.h, self.filter),
        }
        .ok_or_else(|| {
            corrupt(
                CorruptKind::Inconsistent,
                "a Deep Zoom read cannot be resized to its tile",
            )
        })?;
        Chunk::U8 {
            size: Size {
                w: image.width,
                h: image.height,
            },
            layout: layout_of(self.format),
            data: PoolBuf::detached(image.data),
        }
        .checked()
    }
}
