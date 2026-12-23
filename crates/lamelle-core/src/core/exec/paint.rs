//! The chunks a band holds, and how they are painted into the read's window.

use std::sync::Arc;

use super::{
    canvas::{Append, Canvas, SampleView, Sink},
    meter::Hold,
};
use crate::core::{
    buf::PoolBuf,
    chunk::Chunk,
    cursor::{saturating_usize, wide},
    error::{CorruptKind, InvalidRequest, Result, corrupt},
    geom::{Point, Rect, Size},
    pixel::{Color, PixelFormat, SampleLayout, SampleType},
    plan::{self, Plan},
};

/// Where a read's pixels go.
pub(super) enum Out<'s> {
    /// A caller's sink, painted in place.
    Sink(&'s mut dyn Sink),
    /// A window of the read's own, appended.
    Owned(PixelFormat),
}

/// The window a read paints, one band at a time.
pub(super) enum Target<'s> {
    Sink(Canvas<'s>),
    Owned(Append),
}

impl<'s> Target<'s> {
    pub(super) fn new(out: Out<'s>, origin: Point, size: Size) -> Result<Target<'s>> {
        Ok(match out {
            Out::Sink(sink) => {
                let track = !sink.background();
                Target::Sink(Canvas::on_sink(origin, sink, track))
            }
            Out::Owned(format) => Target::Owned(Append::new(origin, format, size)?),
        })
    }

    pub(super) fn band(&mut self, planned: &Plan, chunks: &Got, bg: &[u8]) -> Result<()> {
        match self {
            Target::Sink(canvas) => paint_band(canvas, planned, chunks),
            Target::Owned(append) => {
                let mut wide = Vec::new();
                append.band(&band_paints(planned, chunks, &mut wide)?, bg)
            }
        }
    }

    /// The background where nothing was painted; the pixels of an owned window.
    pub(super) fn finish(self, bg: &[u8]) -> Result<Option<Vec<u8>>> {
        match self {
            Target::Sink(mut canvas) => canvas.fill_background(bg).map(|()| None),
            Target::Owned(append) => append.finish(bg).map(Some),
        }
    }
}

/// The chunks of a read's steps, by step. A step whose chunk is a part of its chunk (a region
/// decode, [`part_boxes`]) has the corner of that part in `parts`, by step: its paints are moved
/// by it.
#[derive(Default)]
pub(super) struct Got {
    pub(super) chunks: Vec<Option<Arc<Chunk>>>,
    parts: Vec<Option<Point>>,
    /// The chunks this read made, given back once they are painted.
    pub(super) hold: Hold,
}

impl Got {
    pub(super) fn with_steps(n: usize) -> Got {
        Got {
            chunks: Vec::with_capacity(n),
            parts: Vec::new(),
            hold: Hold::default(),
        }
    }

    pub(super) fn insert(&mut self, step: u32, chunk: Arc<Chunk>) {
        let i = saturating_usize(u64::from(step));
        if i >= self.chunks.len() {
            self.chunks.resize(i.saturating_add(1), None);
        }
        self.chunks[i] = Some(chunk);
        // the whole chunk: its paints are not moved
        if let Some(corner) = self.parts.get_mut(i) {
            *corner = None;
        }
    }

    /// `chunk`, the part of step `step`'s chunk whose pixel (0, 0) is the chunk's `corner`.
    pub(super) fn insert_part(&mut self, step: u32, chunk: Arc<Chunk>, corner: Point) {
        self.insert(step, chunk);
        let i = saturating_usize(u64::from(step));
        if i >= self.parts.len() {
            self.parts.resize(i.saturating_add(1), None);
        }
        self.parts[i] = Some(corner);
    }

    pub(super) fn get(&self, step: u32) -> Option<&Arc<Chunk>> {
        self.chunks.get(saturating_usize(u64::from(step)))?.as_ref()
    }

    pub(super) fn remove(&mut self, step: u32) -> Option<Arc<Chunk>> {
        self.chunks
            .get_mut(saturating_usize(u64::from(step)))?
            .take()
    }

    /// `paint` from its step's chunk as held. From a part: moved by the part's corner, and cut
    /// where it starts before the part (outside the window, which the part covers).
    pub(super) fn placed(&self, paint: &plan::Paint) -> plan::Paint {
        let Some(Some(corner)) = self.parts.get(saturating_usize(u64::from(paint.step))) else {
            return *paint;
        };
        let cut = |src: i64, at: i64| u32::try_from(at.saturating_sub(src)).unwrap_or(0);
        let (dx, dy) = (cut(paint.src.x, corner.x), cut(paint.src.y, corner.y));
        plan::Paint {
            step: paint.step,
            dst: Rect {
                x: paint.dst.x.saturating_add(i64::from(dx)),
                y: paint.dst.y.saturating_add(i64::from(dy)),
                w: paint.dst.w.saturating_sub(dx),
                h: paint.dst.h.saturating_sub(dy),
            },
            src: Point {
                x: paint
                    .src
                    .x
                    .saturating_add(i64::from(dx))
                    .saturating_sub(corner.x),
                y: paint
                    .src
                    .y
                    .saturating_add(i64::from(dy))
                    .saturating_sub(corner.y),
            },
        }
    }

    /// The steps that have their chunk.
    pub(super) fn steps(&self) -> impl Iterator<Item = u32> + '_ {
        (0u32..)
            .zip(&self.chunks)
            .filter_map(|(step, c)| c.as_ref().map(|_| step))
    }
}

pub(super) fn paint_band(canvas: &mut Canvas<'_>, planned: &Plan, chunks: &Got) -> Result<()> {
    for paint in &planned.paints {
        let Some(chunk) = chunks.get(paint.step) else {
            continue;
        };
        blit(canvas, &chunks.placed(paint), chunk)?;
    }
    Ok(())
}

/// The paints of a band, in plan order, borrowing their chunks' samples (16-bit samples are
/// converted to bytes into `wide` first).
pub(super) fn band_paints<'c>(
    planned: &Plan,
    chunks: &'c Got,
    wide: &'c mut Vec<Vec<u8>>,
) -> Result<Vec<super::canvas::Paint<'c>>> {
    for paint in &planned.paints {
        if let Some(Chunk::U16 { data, .. }) = chunks.get(paint.step).map(|c| &**c) {
            wide.push(u16_bytes(data));
        }
    }
    let mut converted = wide.iter();
    let mut out = Vec::with_capacity(planned.paints.len());
    for paint in &planned.paints {
        let Some(chunk) = chunks.get(paint.step) else {
            continue;
        };
        let bytes = match &**chunk {
            Chunk::U16 { .. } => converted.next().map(Vec::as_slice),
            _ => None,
        };
        if let Some(p) = chunk_paint(&chunks.placed(paint), chunk, bytes)? {
            out.push(p);
        }
    }
    Ok(out)
}

/// The part of `dst` that `chunk` has pixels for, from its pixel `src`. A decoded chunk may be
/// smaller than its cell (a short edge tile); the paint is clipped to it and leaves
/// the rest to the background. `None` when nothing is left.
pub(super) fn clip_to_chunk(paint: &plan::Paint, size: Size) -> Option<Size> {
    let x = u32::try_from(paint.src.x).ok()?;
    let y = u32::try_from(paint.src.y).ok()?;
    let w = paint.dst.w.min(size.w.checked_sub(x)?);
    let h = paint.dst.h.min(size.h.checked_sub(y)?);
    (w > 0 && h > 0).then_some(Size { w, h })
}

pub(super) fn blit(canvas: &mut Canvas<'_>, paint: &plan::Paint, chunk: &Chunk) -> Result<()> {
    let bytes = match chunk {
        Chunk::U16 { data, .. } => Some(u16_bytes(data)),
        _ => None,
    };
    match chunk_paint(paint, chunk, bytes.as_deref())? {
        Some(p) => canvas.paint(p),
        None => Ok(()),
    }
}

/// What `paint` paints from `chunk`: `None` when the chunk has nothing there. `bytes` are a
/// 16-bit chunk's samples as bytes.
pub(super) fn chunk_paint<'c>(
    paint: &plan::Paint,
    chunk: &'c Chunk,
    bytes: Option<&'c [u8]>,
) -> Result<Option<super::canvas::Paint<'c>>> {
    let (size, layout, data): (Size, SampleLayout, &[u8]) = match chunk {
        Chunk::Absent => return Ok(None),
        Chunk::Coeffs(_) => {
            return Err(corrupt(
                CorruptKind::Inconsistent,
                "coefficients are not painted",
            ));
        }
        Chunk::U8 { size, layout, data } => (*size, *layout, data),
        Chunk::U16 { size, layout, .. } => {
            let Some(bytes) = bytes else {
                return Err(corrupt(
                    CorruptKind::Inconsistent,
                    "16-bit samples painted without their bytes",
                ));
            };
            (*size, *layout, bytes)
        }
    };
    let Some(painted) = clip_to_chunk(paint, size) else {
        return Ok(None);
    };
    let bpp = layout.bytes_per_pixel();
    let stride = usize::try_from(size.w).unwrap_or(0).saturating_mul(bpp);
    let offset = src_offset(paint.src, stride, bpp);
    Ok(Some(super::canvas::Paint {
        at: Point {
            x: paint.dst.x,
            y: paint.dst.y,
        },
        size: painted,
        view: SampleView {
            layout,
            stride,
            offset,
            data,
        },
    }))
}

pub(super) fn src_offset(src: Point, stride: usize, bpp: usize) -> usize {
    let x = usize::try_from(src.x).unwrap_or(0);
    let y = usize::try_from(src.y).unwrap_or(0);
    y.saturating_mul(stride)
        .saturating_add(x.saturating_mul(bpp))
}

pub(super) fn u16_bytes(data: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len().saturating_mul(2));
    for &s in data {
        out.extend_from_slice(&s.to_ne_bytes());
    }
    out
}

/// The window a nested read painted, as a chunk of the level's samples: 16-bit windows hold
/// native-endian samples (`band_paints`).
pub(super) fn chunk_from_buf(size: Size, buf: Vec<u8>, layout: SampleLayout) -> Result<Chunk> {
    match layout.sample {
        SampleType::U8 => Chunk::U8 {
            size,
            layout,
            data: PoolBuf::detached(buf),
        },
        SampleType::U16 => Chunk::U16 {
            size,
            layout,
            data: PoolBuf::detached(
                buf.as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&b| u16::from_ne_bytes(b))
                    .collect(),
            ),
        },
    }
    .checked()
}

pub(super) fn format_of(layout: SampleLayout) -> Result<PixelFormat> {
    Ok(match (layout.color, layout.sample, layout.channels) {
        (Color::Rgb, SampleType::U8, 3) => PixelFormat::Rgb8,
        (Color::Gray, SampleType::U8, 1) => PixelFormat::Gray8,
        (Color::Gray, SampleType::U16, 1) => PixelFormat::Gray16,
        (Color::Rgb, SampleType::U16, 3) => PixelFormat::Rgb16,
        _ => {
            return Err(InvalidRequest::Format {
                format: PixelFormat::Rgb8,
            }
            .into());
        }
    })
}

/// The bytes of a `size` image: more than a 32-bit address space holds, for a large window.
pub(super) fn bytes_of(size: Size, format: PixelFormat) -> u64 {
    size.pixels().saturating_mul(wide(format.bytes_per_pixel()))
}

pub(super) fn background_pixel(format: PixelFormat, rgb: [u8; 3]) -> Vec<u8> {
    let [r, g, b] = rgb;
    match format {
        PixelFormat::Rgb8 => vec![r, g, b],
        // transparent black where the slide has no data
        PixelFormat::Rgba8 | PixelFormat::Bgra8 => vec![0; 4],
        PixelFormat::Gray8 => vec![r],
        PixelFormat::Gray16 => u16::from(r).to_ne_bytes().to_vec(),
        PixelFormat::Rgb16 => [r, g, b]
            .into_iter()
            .flat_map(|c| u16::from(c).to_ne_bytes())
            .collect(),
    }
}
