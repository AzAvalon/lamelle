//! Painting one window of a level.
//!
//! An owned window is appended in row order: one sweep chooses the paint on top and the
//! background in the gaps, and nothing is zeroed first. A caller's [`Sink`] is written in place;
//! the same sweep then fills only the gaps. When the sweep would be larger than the output, or
//! a band's paints are all smaller than 64 px across or down, the window is filled with the
//! background and the paints are applied in order; the gaps of a sink are then found row by row.
//!
//! Paints run in the order they were given. A later paint is on top.
//!
//! A band is a run of whole chunk rows. [`band_rows`] splits a read so each band's decoded bytes
//! fit a budget. The read paints one band, then drops those chunks.

use std::{borrow::Cow, collections::BinaryHeap, ops::Range};

use crate::core::{
    buf::{append_filled, fill_pattern},
    cursor::{saturating_usize, to_usize, wide},
    error::{Error, InvalidRequest, Limit, Result, exceeded},
    geom::{Point, Size},
    io::MaybeSend,
    pixel::{PixelFormat, SampleLayout, rgb8_to},
};

/// Where a window's pixels go, and how wide each row is.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutLayout {
    /// How each pixel is stored.
    pub format: PixelFormat,
    /// The window, in pixels of the output.
    pub size: Size,
    /// Bytes from one row to the next. At least `size.w` pixels.
    pub stride: usize,
}

impl OutLayout {
    /// A window of `width` x `height` pixels of `format`, rows `stride` bytes apart.
    #[must_use]
    pub fn new(format: PixelFormat, width: u32, height: u32, stride: usize) -> OutLayout {
        OutLayout {
            format,
            size: Size {
                w: width,
                h: height,
            },
            stride,
        }
    }
}

/// The caller's output. Rows are already initialised; painting writes into them.
///
/// `Send` on native targets (`MaybeSend`), so a read that holds a sink across its awaits is a
/// future other threads may poll: an async caller's runtime can move it.
pub trait Sink: MaybeSend {
    /// The format, size and row stride of the output. It must not change during a read.
    fn layout(&self) -> OutLayout;
    /// Rows `y..y + n`, `n * stride` initialised bytes.
    fn rows(&mut self, y: u32, n: u32) -> &mut [u8];
    /// The rows already hold the read's background: a read then paints its data and leaves the
    /// gaps alone. Most sinks hold anything, and the read fills its gaps.
    fn background(&self) -> bool {
        false
    }
}

/// Samples of one rectangle, row `stride` bytes apart, starting at `offset`.
#[derive(Clone, Copy)]
pub struct SampleView<'a> {
    pub layout: SampleLayout,
    pub stride: usize,
    pub offset: usize,
    pub data: &'a [u8],
}

/// One paint: the rectangle `size` whose top-left is `at` in level pixels, read from `view`.
#[derive(Clone, Copy)]
pub struct Paint<'a> {
    pub at: Point,
    pub size: Size,
    pub view: SampleView<'a>,
}

/// Whole chunk rows per band, so each band's decoded bytes fit `budget`. A row larger than the
/// budget is a band on its own. No rows is no band.
#[must_use]
pub fn band_rows(rows: u64, row_bytes: u64, budget: u64) -> Vec<Range<u64>> {
    if rows == 0 {
        return Vec::new();
    }
    let per = if row_bytes == 0 {
        rows
    } else {
        budget.checked_div(row_bytes).unwrap_or(0).max(1).min(rows)
    };
    let mut out = Vec::new();
    let mut at = 0;
    while at < rows {
        let end = at.saturating_add(per).min(rows);
        out.push(at..end);
        at = end;
    }
    out
}

/// A window being painted. `on_sink` writes a caller's buffer; `owned` collects an image.
#[must_use = "a window's gaps stay unfilled until fill_background or compose"]
pub struct Canvas<'s> {
    origin: Point,
    format: PixelFormat,
    size: Size,
    /// Paints in order. `None`: do not record (the sink was already filled). Taken by the fill,
    /// so a second fill changes nothing.
    recorded: Option<Vec<Layer<'static>>>,
    target: Target<'s>,
}

enum Target<'s> {
    Sink(&'s mut dyn Sink),
    Owned(Vec<u8>),
}

/// The clipped rectangle, in level pixels: columns `x0..x1`, rows `y0..y1`.
#[derive(Clone, Copy)]
struct LevelRect {
    x0: i64,
    y0: i64,
    x1: i64,
    y1: i64,
}

/// One paint kept until the window is finished: the rectangle's top-left sample at `at` in
/// `samples`, rows `stride` bytes apart. An owned canvas keeps a packed copy; [`Append`]
/// borrows the chunk's samples.
struct Layer<'a> {
    rect: LevelRect,
    samples: Cow<'a, [u8]>,
    at: usize,
    stride: usize,
    layout: SampleLayout,
}

/// A run of a composed row, the paint on top or none.
#[derive(Clone, Copy)]
struct Span {
    x0: i64,
    x1: i64,
    top: Option<usize>,
}

struct Covered {
    bands: Vec<Band>,
    spans: Vec<Span>,
}

struct Band {
    y0: i64,
    y1: i64,
    spans: Range<usize>,
}

/// Where a paint enters or leaves the sweep along x.
#[derive(Clone, Copy)]
struct Edge {
    x: i64,
    enter: bool,
    layer: usize,
}

impl<'s> Canvas<'s> {
    /// Paints into `sink`. `track` records paints so [`fill_background`](Self::fill_background)
    /// can colour only the gaps; leave it false when `sink` is already the background.
    pub fn on_sink(origin: Point, sink: &'s mut dyn Sink, track: bool) -> Canvas<'s> {
        let layout = sink.layout();
        Canvas {
            origin,
            format: layout.format,
            size: layout.size,
            recorded: track.then(Vec::new),
            target: Target::Sink(sink),
        }
    }

    /// An owned window. [`compose`](Self::compose) appends its pixels in row order.
    pub fn owned(origin: Point, format: PixelFormat, size: Size) -> Canvas<'static> {
        let bytes = byte_len(size, format.bytes_per_pixel()).unwrap_or(0);
        Canvas {
            origin,
            format,
            size,
            recorded: Some(Vec::new()),
            target: Target::Owned(Vec::with_capacity(bytes)),
        }
    }

    /// Paints `paint` over whatever is already there.
    ///
    /// # Errors
    ///
    /// The samples do not convert to the window's format, or a row runs off the end of `view`.
    pub fn paint(&mut self, paint: Paint<'_>) -> Result<()> {
        if !converts(paint.view.layout, self.format) {
            return Err(Error::InvalidRequest(InvalidRequest::Format {
                format: self.format,
            }));
        }
        let Some(rect) = self.clip(paint.at, paint.size) else {
            return Ok(());
        };
        let sb = paint.view.layout.bytes_per_pixel();
        let width = dist(rect.x0, rect.x1);
        let at = source_at(&paint, rect, sb)?;
        rows_fit(paint.view.data, at, rect, paint.view.stride, sb)?;
        if let Target::Sink(sink) = &mut self.target {
            blit(
                *sink,
                self.origin,
                self.format,
                rect,
                paint.view.data,
                at,
                paint.view.stride,
                paint.view.layout,
            )?;
        }
        if let Some(recorded) = &mut self.recorded {
            // A sink already holds the pixels: the gap fill needs the rectangle only, as the
            // old tracked buffer kept. An owned window keeps the samples for its sweep.
            let samples = match self.target {
                Target::Sink(_) => Vec::new(),
                Target::Owned(_) => copy_rect(paint.view.data, at, rect, paint.view.stride, sb)?,
            };
            recorded.push(Layer {
                rect,
                samples: Cow::Owned(samples),
                at: 0,
                stride: width.saturating_mul(sb),
                layout: paint.view.layout,
            });
        }
        Ok(())
    }

    /// Fills the gaps of a tracked sink with one pixel of `bg`. An owned window and a sink that
    /// was not tracked are left alone: the owned window is filled by [`compose`](Self::compose),
    /// and an untracked sink was already its background. A second call fills nothing.
    ///
    /// # Errors
    ///
    /// `bg` is not one pixel of the window's format, or the sink's rows are shorter than its stride.
    pub fn fill_background(&mut self, bg: &[u8]) -> Result<()> {
        if !matches!(self.target, Target::Sink(_)) {
            return Ok(());
        }
        let Some(layers) = self.recorded.take() else {
            return Ok(());
        };
        check_bg(self.format, bg)?;
        // one paint over the whole window, the usual aligned read: no gap, no sweep
        if let Some((x1, y1)) = self.ends()
            && layers.iter().any(|l| {
                l.rect.x0 <= self.origin.x
                    && l.rect.y0 <= self.origin.y
                    && l.rect.x1 >= x1
                    && l.rect.y1 >= y1
            })
        {
            return Ok(());
        }
        self.cover(&layers, bg)
    }

    /// The pixels of an owned window, row by row.
    ///
    /// # Errors
    ///
    /// Called on a sink (fill that instead), `bg` is not one pixel, or the image does not fit
    /// the address space.
    pub fn compose(self, bg: &[u8]) -> Result<Vec<u8>> {
        let Canvas {
            origin,
            format,
            size,
            recorded,
            target,
        } = self;
        let mut out = match target {
            Target::Owned(out) => out,
            Target::Sink(_) => {
                return Err(Error::InvalidRequest(InvalidRequest::Settings(
                    "a sink is filled in place, an owned window is composed".into(),
                )));
            }
        };
        check_bg(format, bg)?;
        let len = byte_len(size, format.bytes_per_pixel())?;
        let layers = recorded.unwrap_or_default();
        let Some((x1, y1)) = ends(origin, size) else {
            append_filled(&mut out, len, bg);
            return Ok(out);
        };
        let budget = (len / 8).max(4096);
        let Some(covered) = sweep(&layers, origin.x, origin.y, x1, y1, budget) else {
            append_filled(&mut out, len, bg);
            {
                let mut mem = Buf {
                    layout: OutLayout {
                        format,
                        size,
                        stride: packed_stride(size, format)?,
                    },
                    buf: &mut out,
                };
                let mut replay = Canvas::on_sink(origin, &mut mem, false);
                for layer in &layers {
                    replay.blit_layer(layer)?;
                }
            }
            return Ok(out);
        };
        write_rows(&mut out, &layers, &covered, format, bg)?;
        if out.len() != len {
            return Err(Error::InvalidRequest(InvalidRequest::BufferSize {
                expected: len,
                actual: out.len(),
            }));
        }
        Ok(out)
    }

    fn cover(&mut self, layers: &[Layer<'_>], bg: &[u8]) -> Result<()> {
        let Some((x1, y1)) = self.ends() else {
            return self.fill_all(bg);
        };
        let budget = (byte_len(self.size, self.bpp())? / 8).max(4096);
        let Some(covered) = sweep(layers, self.origin.x, self.origin.y, x1, y1, budget) else {
            return self.cover_rows(layers, bg);
        };
        let (ox, oy, bpp) = (self.origin.x, self.origin.y, self.bpp());
        for band in &covered.bands {
            for y in band.y0..band.y1 {
                let row_y = out_index(oy, y);
                let spans = band.spans.clone();
                self.with_row(row_y, |row| {
                    for span in &covered.spans[spans.clone()] {
                        if span.top.is_some() {
                            continue;
                        }
                        let a = dist(ox, span.x0).saturating_mul(bpp);
                        let b = dist(ox, span.x1).saturating_mul(bpp);
                        let len = row.len();
                        shade(row.get_mut(a..b).ok_or_else(|| short(b, len))?, bg);
                    }
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    /// [`cover`](Self::cover) for paints whose sweep passes its budget. They are in the sink
    /// already and their samples were not kept, so filling everything and painting again is not
    /// possible: each row marks the pixels its paints cover and fills the others. A paint is
    /// looked at once for each of its rows, as when it was painted, so this costs no more than
    /// the paints did.
    fn cover_rows(&mut self, layers: &[Layer<'_>], bg: &[u8]) -> Result<()> {
        let (origin, bpp) = (self.origin, self.bpp());
        let mut by_top: Vec<LevelRect> = layers.iter().map(|l| l.rect).collect();
        by_top.sort_unstable_by_key(|r| r.y0);
        let mut entering = by_top.into_iter().peekable();
        let mut active = Vec::<LevelRect>::new();
        let mut painted = vec![false; uz(self.size.w)];
        let bytes = painted.len().saturating_mul(bpp);
        for row_y in 0..self.size.h {
            let y = origin.y.saturating_add(i64::from(row_y));
            while let Some(r) = entering.next_if(|r| r.y0 <= y) {
                active.push(r);
            }
            active.retain(|r| r.y1 > y);
            painted.fill(false);
            for r in &active {
                painted[dist(origin.x, r.x0)..dist(origin.x, r.x1)].fill(true);
            }
            self.with_row(row_y, |row| {
                let len = row.len();
                let row = row.get_mut(..bytes).ok_or_else(|| short(bytes, len))?;
                for (px, &painted) in row.chunks_exact_mut(bpp).zip(&painted) {
                    if !painted {
                        px.copy_from_slice(bg);
                    }
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn blit_layer(&mut self, layer: &Layer<'_>) -> Result<()> {
        let Target::Sink(sink) = &mut self.target else {
            return Ok(());
        };
        blit_layer(*sink, self.origin, self.format, layer)
    }

    fn fill_all(&mut self, bg: &[u8]) -> Result<()> {
        let (w, h, bpp) = (self.size.w, self.size.h, self.bpp());
        if w == 0 || h == 0 {
            return Ok(());
        }
        let pixels = usize::try_from(w).unwrap_or(usize::MAX).saturating_mul(bpp);
        self.with_rows(h, |buf, stride| {
            for row in buf.chunks_mut(stride) {
                let len = row.len();
                shade(row.get_mut(..pixels).ok_or_else(|| short(pixels, len))?, bg);
            }
            Ok(())
        })
    }

    fn with_row(&mut self, y: u32, f: impl FnOnce(&mut [u8]) -> Result<()>) -> Result<()> {
        let Target::Sink(sink) = &mut self.target else {
            return Ok(());
        };
        let stride = sink.layout().stride;
        let buf = sink.rows(y, 1);
        if buf.len() < stride {
            return Err(short(stride, buf.len()));
        }
        f(&mut buf[..stride])
    }

    fn with_rows(&mut self, n: u32, f: impl FnOnce(&mut [u8], usize) -> Result<()>) -> Result<()> {
        let Target::Sink(sink) = &mut self.target else {
            return Ok(());
        };
        let stride = sink.layout().stride;
        let buf = sink.rows(0, n);
        let need = uz(n).saturating_mul(stride);
        if buf.len() < need {
            return Err(short(need, buf.len()));
        }
        f(&mut buf[..need], stride)
    }

    fn clip(&self, at: Point, size: Size) -> Option<LevelRect> {
        let (x1w, y1w) = self.ends()?;
        let x0 = at.x.max(self.origin.x);
        let y0 = at.y.max(self.origin.y);
        let x1 = end_of(at.x, size.w).min(x1w);
        let y1 = end_of(at.y, size.h).min(y1w);
        (x0 < x1 && y0 < y1).then_some(LevelRect { x0, y0, x1, y1 })
    }

    fn ends(&self) -> Option<(i64, i64)> {
        ends(self.origin, self.size)
    }

    fn bpp(&self) -> usize {
        self.format.bytes_per_pixel()
    }
}

fn ends(origin: Point, size: Size) -> Option<(i64, i64)> {
    Some((
        origin.x.checked_add(i64::from(size.w))?,
        origin.y.checked_add(i64::from(size.h))?,
    ))
}

/// Exclusive end of a source that starts at `at`. A source that would pass `i64::MAX` ends there.
fn end_of(at: i64, len: u32) -> i64 {
    at.checked_add(i64::from(len)).unwrap_or(i64::MAX)
}

/// `to - from` as a `usize`. The clipped rectangles this paints are at most a `u32` side.
/// A `u32` as a `usize`. A value that does not fit (a 16-bit target) becomes `usize::MAX`,
/// and the slice check after that fails the paint instead of truncating the index.
fn uz(v: u32) -> usize {
    usize::try_from(v).unwrap_or(usize::MAX)
}

fn dist(from: i64, to: i64) -> usize {
    let d = i128::from(to) - i128::from(from);
    if d <= 0 {
        return 0;
    }
    saturating_usize(u64::try_from(d).unwrap_or(u64::MAX))
}

fn out_index(origin: i64, level: i64) -> u32 {
    u32::try_from(dist(origin, level)).unwrap_or(u32::MAX)
}

fn converts(layout: SampleLayout, format: PixelFormat) -> bool {
    format.paints_from(layout)
}

fn check_bg(format: PixelFormat, bg: &[u8]) -> Result<()> {
    let expected = format.bytes_per_pixel();
    if bg.len() == expected {
        Ok(())
    } else {
        Err(Error::InvalidRequest(InvalidRequest::BufferSize {
            expected,
            actual: bg.len(),
        }))
    }
}

fn byte_len(size: Size, bpp: usize) -> Result<usize> {
    let px = u64::from(size.w) * u64::from(size.h);
    let b = u64::try_from(bpp).unwrap_or(u64::MAX);
    let n = px
        .checked_mul(b)
        .ok_or_else(|| exceeded(Limit::AddressSpace, u64::MAX, wide(usize::MAX)))?;
    to_usize(n)
}

fn packed_stride(size: Size, format: PixelFormat) -> Result<usize> {
    byte_len(Size { w: size.w, h: 1 }, format.bytes_per_pixel())
}

fn short(expected: usize, actual: usize) -> Error {
    Error::InvalidRequest(InvalidRequest::BufferSize { expected, actual })
}

fn range_end(off: usize, len: usize) -> Result<usize> {
    off.checked_add(len)
        .ok_or_else(|| exceeded(Limit::AddressSpace, u64::MAX, wide(usize::MAX)))
}

fn source_at(paint: &Paint<'_>, rect: LevelRect, sb: usize) -> Result<usize> {
    let row = dist(paint.at.y, rect.y0).saturating_mul(paint.view.stride);
    let col = dist(paint.at.x, rect.x0).saturating_mul(sb);
    paint
        .view
        .offset
        .checked_add(row)
        .and_then(|n| n.checked_add(col))
        .ok_or_else(|| exceeded(Limit::AddressSpace, u64::MAX, wide(usize::MAX)))
}

fn rows_fit(data: &[u8], at: usize, rect: LevelRect, stride: usize, sb: usize) -> Result<()> {
    let width = dist(rect.x0, rect.x1).saturating_mul(sb);
    let rows = dist(rect.y0, rect.y1);
    if rows == 0 {
        return Ok(());
    }
    // rows start `stride` apart and are as wide as each other: the last row ends furthest, so
    // when it fits, every row does
    let off = at.saturating_add((rows - 1).saturating_mul(stride));
    let end = range_end(off, width)?;
    if data.get(off..end).is_none() {
        return Err(short(end, data.len()));
    }
    Ok(())
}

fn copy_rect(data: &[u8], at: usize, rect: LevelRect, stride: usize, sb: usize) -> Result<Vec<u8>> {
    let width = dist(rect.x0, rect.x1).saturating_mul(sb);
    let height = dist(rect.y0, rect.y1);
    let mut out = Vec::with_capacity(width.saturating_mul(height));
    for row in 0..height {
        let off = at.saturating_add(row.saturating_mul(stride));
        let end = range_end(off, width)?;
        let samples = data.get(off..end).ok_or_else(|| short(end, data.len()))?;
        out.extend_from_slice(samples);
    }
    Ok(out)
}

fn blit(
    sink: &mut dyn Sink,
    origin: Point,
    format: PixelFormat,
    rect: LevelRect,
    data: &[u8],
    at: usize,
    stride: usize,
    layout: SampleLayout,
) -> Result<()> {
    let sb = layout.bytes_per_pixel();
    let bpp = format.bytes_per_pixel();
    let n = dist(rect.x0, rect.x1);
    let x = dist(origin.x, rect.x0).saturating_mul(bpp);
    let src_len = n
        .checked_mul(sb)
        .ok_or_else(|| exceeded(Limit::AddressSpace, u64::MAX, wide(usize::MAX)))?;
    let dst_len = n
        .checked_mul(bpp)
        .ok_or_else(|| exceeded(Limit::AddressSpace, u64::MAX, wide(usize::MAX)))?;
    let dst_end = range_end(x, dst_len)?;
    // The rows of the rectangle in one call to the sink, not two calls per row: a 512 px tile
    // made 1,024 dynamic calls.
    let sink_stride = sink.layout().stride;
    let rows = dist(rect.y0, rect.y1);
    let rows_u32 = u32::try_from(rows).map_err(|_| short(rows, usize::MAX))?;
    let want = rows.saturating_mul(sink_stride);
    let buf = sink.rows(out_index(origin.y, rect.y0), rows_u32);
    if buf.len() < want {
        return Err(short(want, buf.len()));
    }
    for row in 0..rows {
        let off = at.saturating_add(row.saturating_mul(stride));
        let src_end = range_end(off, src_len)?;
        let src = data
            .get(off..src_end)
            .ok_or_else(|| short(src_end, data.len()))?;
        let line = &mut buf[row * sink_stride..(row + 1) * sink_stride];
        let dst = line
            .get_mut(x..dst_end)
            .ok_or_else(|| short(dst_end, sink_stride))?;
        write_pixels(format, layout, src, dst)?;
    }
    Ok(())
}

fn blit_layer(
    sink: &mut dyn Sink,
    origin: Point,
    format: PixelFormat,
    layer: &Layer<'_>,
) -> Result<()> {
    blit(
        sink,
        origin,
        format,
        layer.rect,
        &layer.samples,
        layer.at,
        layer.stride,
        layer.layout,
    )
}

fn write_pixels(
    format: PixelFormat,
    layout: SampleLayout,
    src: &[u8],
    dst: &mut [u8],
) -> Result<()> {
    if layout == SampleLayout::RGB8 {
        if rgb8_to(format, src, dst) {
            return Ok(());
        }
        return Err(short(dst.len(), src.len()));
    }
    if src.len() != dst.len() {
        return Err(short(dst.len(), src.len()));
    }
    dst.copy_from_slice(src);
    Ok(())
}

/// Appends `src` converted to `format`: its whole pixels written in place, in one call of the
/// conversion; nothing appended on an error.
fn append_pixels(
    out: &mut Vec<u8>,
    format: PixelFormat,
    layout: SampleLayout,
    src: &[u8],
) -> Result<()> {
    if layout == SampleLayout::RGB8 && format == PixelFormat::Rgb8 {
        out.extend_from_slice(src);
        return Ok(());
    }
    let sb = layout.bytes_per_pixel();
    if sb == 0 {
        return Ok(());
    }
    let count = src.len() / sb;
    let at = out.len();
    out.resize(at + count * format.bytes_per_pixel(), 0);
    let done = write_pixels(format, layout, &src[..count * sb], &mut out[at..]);
    if done.is_err() {
        out.truncate(at);
    }
    done
}

fn shade(dst: &mut [u8], px: &[u8]) {
    if px.is_empty() {
        return;
    }
    if px.iter().all(|&b| b == px[0]) {
        dst.fill(px[0]);
        return;
    }
    fill_pattern(dst, px);
}

/// One span of a band's rows, worked out once for the band: a paint's bytes from `off` in its
/// first row, `stride` further each row, or `len` bytes of background.
enum Run<'a> {
    Copy {
        samples: &'a [u8],
        off: usize,
        len: usize,
        stride: usize,
        layout: SampleLayout,
    },
    Fill(usize),
}

fn write_rows(
    out: &mut Vec<u8>,
    layers: &[Layer<'_>],
    covered: &Covered,
    format: PixelFormat,
    bg: &[u8],
) -> Result<()> {
    let bpp = format.bytes_per_pixel();
    let mut runs = Vec::new();
    for band in &covered.bands {
        let spans = &covered.spans[band.spans.clone()];
        if let [Span { top: None, x0, x1 }] = *spans {
            let rows = dist(band.y0, band.y1);
            let width = dist(x0, x1);
            append_filled(out, rows.saturating_mul(width).saturating_mul(bpp), bg);
            continue;
        }
        // the offsets of each span's first row, once per band: a band of a strip is hundreds
        // of rows of one span, and working out each row's offset again took a fifth of a
        // cached 224-pixel read of a big strip
        runs.clear();
        for span in spans {
            let n = dist(span.x0, span.x1);
            runs.push(match span.top {
                Some(i) => layers[i].run(span.x0, band.y0, n),
                None => Run::Fill(n.saturating_mul(bpp)),
            });
        }
        for row in 0..dist(band.y0, band.y1) {
            for run in &runs {
                match *run {
                    Run::Copy {
                        samples,
                        off,
                        len,
                        stride,
                        layout,
                    } => {
                        let o = off.saturating_add(row.saturating_mul(stride));
                        let end = o.saturating_add(len);
                        let src = samples
                            .get(o..end)
                            .ok_or_else(|| short(end, samples.len()))?;
                        append_pixels(out, format, layout, src)?;
                    }
                    Run::Fill(len) => append_filled(out, len, bg),
                }
            }
        }
    }
    Ok(())
}

impl Layer<'_> {
    /// The run of `n` pixels from `(x, y)`: its bytes are checked as each row is copied.
    fn run(&self, x: i64, y: i64, n: usize) -> Run<'_> {
        let sb = self.layout.bytes_per_pixel();
        let off = dist(self.rect.y0, y)
            .saturating_mul(self.stride)
            .saturating_add(dist(self.rect.x0, x).saturating_mul(sb))
            .saturating_add(self.at);
        Run::Copy {
            samples: &self.samples,
            off,
            len: n.saturating_mul(sb),
            stride: self.stride,
            layout: self.layout,
        }
    }
}

#[cfg(test)]
thread_local! {
    /// The edges [`sweep`] visited on this thread.
    static SWEPT_EDGES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The horizontal bands of the window between the paints' edges. Within one, which paint is on
/// top changes only at those paints' left and right edges. `None` when that sweep takes more
/// steps than an eighth of the output: filling the background and painting in order is cheaper.
/// The bands of the window and, in each, the spans with the paint on top. `None` once the work
/// passes `budget` (edges visited): the caller then paints another way.
fn sweep(
    layers: &[Layer<'_>],
    x0: i64,
    y0: i64,
    x1: i64,
    y1: i64,
    budget: usize,
) -> Option<Covered> {
    let mut work = 0usize;
    let mut ys = Vec::with_capacity(2 * layers.len() + 2);
    ys.extend([y0, y1]);
    for layer in layers {
        ys.extend([layer.rect.y0, layer.rect.y1]);
    }
    ys.sort_unstable();
    ys.dedup();
    let mut by_top: Vec<usize> = (0..layers.len()).collect();
    by_top.sort_by_key(|&i| layers[i].rect.y0);
    let mut entering = by_top.into_iter().peekable();
    let mut active = Vec::<usize>::new();
    let mut xs = Vec::<Edge>::new();
    let mut heap = BinaryHeap::new();
    let mut gone = vec![false; layers.len()];
    let mut covered = Covered {
        bands: Vec::new(),
        spans: Vec::new(),
    };
    for pair in ys.windows(2) {
        let (ya, yb) = (pair[0], pair[1]);
        while let Some(i) = entering.next_if(|&i| layers[i].rect.y0 <= ya) {
            active.push(i);
        }
        active.retain(|&i| layers[i].rect.y1 > ya);
        xs.clear();
        for &i in &active {
            let r = layers[i].rect;
            xs.extend([
                Edge {
                    x: r.x0,
                    enter: true,
                    layer: i,
                },
                Edge {
                    x: r.x1,
                    enter: false,
                    layer: i,
                },
            ]);
        }
        xs.sort_unstable_by_key(|e| e.x);
        #[cfg(test)]
        SWEPT_EDGES.set(SWEPT_EDGES.get() + xs.len());
        work = work.saturating_add(xs.len()).saturating_add(1);
        if work > budget {
            return None;
        }
        heap.clear();
        let first = covered.spans.len();
        let (mut x, mut e) = (x0, 0);
        while x < x1 {
            while e < xs.len() && xs[e].x <= x {
                let Edge {
                    enter, layer: i, ..
                } = xs[e];
                gone[i] = !enter;
                if enter {
                    heap.push(i);
                }
                e += 1;
            }
            while heap.peek().is_some_and(|&i| gone[i]) {
                heap.pop();
            }
            let top = heap.peek().copied();
            let next = xs.get(e).map_or(x1, |ev| ev.x.min(x1));
            match covered.spans[first..].last_mut() {
                Some(s) if s.top == top => s.x1 = next,
                _ => covered.spans.push(Span {
                    x0: x,
                    x1: next,
                    top,
                }),
            }
            x = next;
        }
        covered.bands.push(Band {
            y0: ya,
            y1: yb,
            spans: first..covered.spans.len(),
        });
    }
    Some(covered)
}

/// A window of the read's own, written once in row order a band of paints at a time (the
/// owned output path): the paints borrow their chunks' samples, rows are appended with the
/// paint on top or the background, and nothing is filled first. A band's rows end where its
/// lowest paint ends; rows no band reaches are background.
///
/// When a band paints above the rows already written (the bands of a read overlap), or its
/// sweep would cost more than painting, the rest of the window is filled with the background
/// and paints are applied in order from then on: the same pixels, written twice. A band of
/// narrow paints only (MIRAX low levels, [`SMALL_PAINT`]) always goes that way: its sweep cuts
/// each row into runs of a few pixels and costs more than painting. Short paints as wide as
/// the window (the strips of a strip TIFF) keep the sweep: one run a row.
pub struct Append {
    origin: Point,
    format: PixelFormat,
    size: Size,
    out: Vec<u8>,
    /// The next level row to append. Past the window once every row is written.
    next: i64,
    /// Every row is written: later paints are applied in place.
    filled: bool,
    /// [`SMALL_PAINT`]. The tests lower it so their small paints take the sweep.
    small: u32,
}

impl Append {
    /// An empty window of `size` pixels of `format` whose top-left is `origin`.
    ///
    /// # Errors
    ///
    /// The window does not fit the address space.
    pub fn new(origin: Point, format: PixelFormat, size: Size) -> Result<Append> {
        // checked now, reserved at the first write ([`Append::reserve`])
        byte_len(size, format.bytes_per_pixel())?;
        Ok(Append {
            origin,
            format,
            size,
            out: Vec::new(),
            next: origin.y,
            filled: false,
            small: SMALL_PAINT,
        })
    }

    /// Appends the rows down to the end of `paints`, the later paint on top.
    ///
    /// # Errors
    ///
    /// A paint's samples do not convert to the window's format or run off the end of its view,
    /// or `bg` is not one pixel.
    pub fn band(&mut self, paints: &[Paint<'_>], bg: &[u8]) -> Result<()> {
        check_bg(self.format, bg)?;
        let Some((x1w, y1w)) = ends(self.origin, self.size) else {
            return Ok(());
        };
        let mut layers = Vec::with_capacity(paints.len());
        for paint in paints {
            if !converts(paint.view.layout, self.format) {
                return Err(Error::InvalidRequest(InvalidRequest::Format {
                    format: self.format,
                }));
            }
            let x0 = paint.at.x.max(self.origin.x);
            let y0 = paint.at.y.max(self.origin.y);
            let x1 = end_of(paint.at.x, paint.size.w).min(x1w);
            let y1 = end_of(paint.at.y, paint.size.h).min(y1w);
            if x0 >= x1 || y0 >= y1 {
                continue;
            }
            let rect = LevelRect { x0, y0, x1, y1 };
            let sb = paint.view.layout.bytes_per_pixel();
            let at = source_at(paint, rect, sb)?;
            rows_fit(paint.view.data, at, rect, paint.view.stride, sb)?;
            layers.push(Layer {
                rect,
                samples: Cow::Borrowed(paint.view.data),
                at,
                stride: paint.view.stride,
                layout: paint.view.layout,
            });
        }
        let Some(until) = layers.iter().map(|l| l.rect.y1).max() else {
            return Ok(());
        };
        if self.filled
            || layers.iter().any(|l| l.rect.y0 < self.next)
            || paints.iter().all(|p| p.size.w < self.small)
        {
            return self.in_place(&layers, bg);
        }
        let (x0, y0) = (self.origin.x, self.next);
        let rows = dist(y0, until).saturating_mul(packed_stride(self.size, self.format)?);
        let budget = (rows / 8).max(4096);
        let Some(covered) = sweep(&layers, x0, y0, x1w, until, budget) else {
            return self.in_place(&layers, bg);
        };
        self.reserve()?;
        write_rows(&mut self.out, &layers, &covered, self.format, bg)?;
        self.next = until;
        Ok(())
    }

    /// Reserves the whole window before the first row is written, not when the read starts:
    /// a read waiting for its bytes holds no output (48 cold viewer reads in flight
    /// held one each, and under jemalloc's background thread each landed on fresh pages).
    fn reserve(&mut self) -> Result<()> {
        let len = byte_len(self.size, self.format.bytes_per_pixel())?;
        self.out.reserve_exact(len.saturating_sub(self.out.len()));
        Ok(())
    }

    /// The window: the rows no band reached are the background.
    ///
    /// # Errors
    ///
    /// `bg` is not one pixel, or the rows written are not the window's size.
    pub fn finish(mut self, bg: &[u8]) -> Result<Vec<u8>> {
        check_bg(self.format, bg)?;
        self.fill_rest(bg)?;
        Ok(self.out)
    }

    /// Fills the rows not written yet with `bg`.
    fn fill_rest(&mut self, bg: &[u8]) -> Result<()> {
        let len = byte_len(self.size, self.format.bytes_per_pixel())?;
        let have = self.out.len();
        if have > len {
            return Err(short(len, have));
        }
        self.out.reserve_exact(len - have);
        append_filled(&mut self.out, len - have, bg);
        self.next = ends(self.origin, self.size).map_or(i64::MAX, |(_, y1)| y1);
        self.filled = true;
        Ok(())
    }

    /// Fills the window first, then paints `layers` in order over it.
    fn in_place(&mut self, layers: &[Layer<'_>], bg: &[u8]) -> Result<()> {
        if !self.filled {
            self.fill_rest(bg)?;
        }
        let mut mem = Buf {
            layout: OutLayout {
                format: self.format,
                size: self.size,
                stride: packed_stride(self.size, self.format)?,
            },
            buf: &mut self.out,
        };
        for layer in layers {
            blit_layer(&mut mem, self.origin, self.format, layer)?;
        }
        Ok(())
    }
}

/// A band whose paints are all narrower than this many pixels is painted in place: [`Append`]
/// fills the rest of the window and paints in order. A warm MIRAX read at a low level is tens of
/// overlapping paints: its sweep appended some 18,000 runs of about 10 px per read, and the read
/// was 15 % slower than filling first. Only the width counts: a row of the sweep is cut into runs
/// as wide as the paints, whatever their height. Taking levels of short tiles too would send strip
/// TIFFs of strips under 64 rows to fill first (the owned path forbids that).
const SMALL_PAINT: u32 = 64;

/// A packed buffer dressed up as a [`Sink`], for replaying paints into an owned image.
struct Buf<'a> {
    layout: OutLayout,
    buf: &'a mut [u8],
}

impl Sink for Buf<'_> {
    fn layout(&self) -> OutLayout {
        self.layout
    }

    fn rows(&mut self, y: u32, n: u32) -> &mut [u8] {
        let stride = self.layout.stride;
        let start = uz(y).saturating_mul(stride);
        let len = uz(n).saturating_mul(stride);
        let end = start.saturating_add(len).min(self.buf.len());
        &mut self.buf[start..end]
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::core::{
        error::Error,
        pixel::{Color, PixelFormat, SampleLayout, SampleType},
        tuning::Tuning,
    };

    struct Mem<'a> {
        layout: OutLayout,
        buf: &'a mut [u8],
    }

    impl<'a> Mem<'a> {
        fn packed(format: PixelFormat, w: u32, h: u32, buf: &'a mut [u8]) -> Mem<'a> {
            Mem {
                layout: OutLayout {
                    format,
                    size: Size { w, h },
                    stride: uz(w) * format.bytes_per_pixel(),
                },
                buf,
            }
        }
    }

    impl Sink for Mem<'_> {
        fn layout(&self) -> OutLayout {
            self.layout
        }

        fn rows(&mut self, y: u32, n: u32) -> &mut [u8] {
            let stride = self.layout.stride;
            let start = uz(y) * stride;
            let len = uz(n) * stride;
            &mut self.buf[start..start + len]
        }
    }

    fn solid(w: u32, h: u32, c: [u8; 3]) -> Vec<u8> {
        let n = uz(w) * uz(h);
        let mut v = Vec::with_capacity(n * 3);
        for _ in 0..n {
            v.extend_from_slice(&c);
        }
        v
    }

    fn rgb(data: &[u8], stride: usize, offset: usize) -> SampleView<'_> {
        SampleView {
            layout: SampleLayout::RGB8,
            stride,
            offset,
            data,
        }
    }

    fn at(x: i64, y: i64, w: u32, h: u32, view: SampleView<'_>) -> Paint<'_> {
        Paint {
            at: Point { x, y },
            size: Size { w, h },
            view,
        }
    }

    /// The band sweep fills exactly the pixels no rectangle painted, whatever the overlaps, and so
    /// does the fill row by row.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri (large inputs)")]
    fn background_fills_only_unpainted_pixels() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for case in 0..200 {
            let w = 1 + u32::try_from(rnd(40)).unwrap_or(1);
            let h = 1 + u32::try_from(rnd(40)).unwrap_or(1);
            let mut buf = vec![0u8; uz(w) * uz(h) * 3];
            let mut painted = vec![false; uz(w) * uz(h)];
            {
                let mut mem = Mem::packed(PixelFormat::Rgb8, w, h, &mut buf);
                let mut c = Canvas::on_sink(Point::default(), &mut mem, true);
                for _ in 0..rnd(6) {
                    let x = i64::try_from(rnd(u64::from(w) + 10)).unwrap_or(0) - 5;
                    let y = i64::try_from(rnd(u64::from(h) + 10)).unwrap_or(0) - 5;
                    let tw = 1 + u32::try_from(rnd(20)).unwrap_or(1);
                    let th = 1 + u32::try_from(rnd(20)).unwrap_or(1);
                    let src = solid(tw, th, [1, 1, 1]);
                    c.paint(at(x, y, tw, th, rgb(&src, uz(tw) * 3, 0))).unwrap();
                    let y1 = (y + i64::from(th)).min(i64::from(h));
                    let x1 = (x + i64::from(tw)).min(i64::from(w));
                    for py in y.max(0)..y1 {
                        for px in x.max(0)..x1 {
                            let i = usize::try_from(py).unwrap_or(0) * uz(w)
                                + usize::try_from(px).unwrap_or(0);
                            painted[i] = true;
                        }
                    }
                }
                if case % 2 == 0 {
                    c.fill_background(&[200, 100, 50]).unwrap();
                } else {
                    let layers = c.recorded.take().unwrap();
                    c.cover_rows(&layers, &[200, 100, 50]).unwrap();
                }
            }
            for (i, p) in painted.iter().enumerate() {
                let want: &[u8] = if *p { &[1, 1, 1] } else { &[200, 100, 50] };
                assert_eq!(&buf[i * 3..i * 3 + 3], want, "pixel {i} of {w}x{h}");
            }
        }
    }

    /// Tall paints that each start a row lower than the one before: the sweep would visit all of
    /// them again at each row. The gaps of a sink are filled within the work an owned window
    /// allows its sweep, with the same pixels.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri (large inputs)")]
    fn a_pile_of_paints_on_a_sink_is_filled_within_a_budget() {
        let (w, h, n) = (64u32, 512u32, 500u32);
        let bg = [200, 100, 50];
        let mut owned = Canvas::owned(Point::default(), PixelFormat::Rgb8, Size { w, h });
        let mut buf = vec![0u8; uz(w) * uz(h) * 3];
        let budget = buf.len() / 8;
        {
            let mut mem = Mem::packed(PixelFormat::Rgb8, w, h, &mut buf);
            let mut c = Canvas::on_sink(Point::default(), &mut mem, true);
            for k in 0..n {
                let src = solid(4, h, [u8::try_from(k % 251).unwrap_or(0), 7, 9]);
                // four columns of every eight are never painted
                let paint = at(i64::from(k % 8) * 8, i64::from(k), 4, h, rgb(&src, 12, 0));
                c.paint(paint).unwrap();
                owned.paint(paint).unwrap();
            }
            let before = SWEPT_EDGES.get();
            c.fill_background(&bg).unwrap();
            let swept = SWEPT_EDGES.get() - before;
            // the budget is looked at once a band, whose edges are two a paint
            assert!(swept <= budget + 2 * uz(n), "{swept} edges");
        }
        assert!(buf == owned.compose(&bg).unwrap());
    }

    /// An owned window matches painting in place over the background: later paints on top, any
    /// overlaps, RGB and RGBA, and a pile of paints that is cheaper to fill first.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri (large inputs)")]
    fn composed_pixels_match_painting_in_place() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for case in 0..400 {
            let w = 1 + u32::try_from(rnd(40)).unwrap_or(1);
            let h = 1 + u32::try_from(rnd(40)).unwrap_or(1);
            let cx = i64::try_from(rnd(20)).unwrap_or(0) - 10;
            let cy = i64::try_from(rnd(20)).unwrap_or(0) - 10;
            let format = if case % 2 == 0 {
                PixelFormat::Rgb8
            } else {
                PixelFormat::Rgba8
            };
            let bpp = format.bytes_per_pixel();
            let bg: &[u8] = if bpp == 3 { &[200, 100, 50] } else { &[0; 4] };
            let mut want = vec![0u8; uz(w) * uz(h) * bpp];
            shade(&mut want, bg);
            let mut owned = Canvas::owned(Point { x: cx, y: cy }, format, Size { w, h });
            {
                let mut mem = Mem::packed(format, w, h, &mut want);
                let mut direct = Canvas::on_sink(Point { x: cx, y: cy }, &mut mem, false);
                let paints = if case % 50 == 0 {
                    300
                } else {
                    usize::try_from(rnd(8)).unwrap_or(0)
                };
                for k in 0..paints {
                    let x = cx + i64::try_from(rnd(u64::from(w) + 20)).unwrap_or(0) - 10;
                    let y = cy + i64::try_from(rnd(u64::from(h) + 20)).unwrap_or(0) - 10;
                    let tw = 1 + u32::try_from(rnd(25)).unwrap_or(1);
                    let th = 1 + u32::try_from(rnd(25)).unwrap_or(1);
                    let pad = usize::try_from(rnd(3)).unwrap_or(0);
                    let stride = (uz(tw) + 2) * 3;
                    let rows = pad * stride + uz(th) * stride;
                    let data: Vec<u8> = (0..rows)
                        .map(|i| {
                            let v = (u64::try_from(i).unwrap_or(0) * 7
                                + u64::try_from(k).unwrap_or(0) * 31
                                + rnd(3))
                                % 256;
                            u8::try_from(v).unwrap_or(0)
                        })
                        .collect();
                    let offset = pad * stride + 3;
                    let view = rgb(&data, stride, offset);
                    direct.paint(at(x, y, tw, th, view)).unwrap();
                    owned.paint(at(x, y, tw, th, view)).unwrap();
                }
            }
            assert_eq!(
                owned.compose(bg).unwrap(),
                want,
                "case {case}: {w}x{h} at {cx},{cy}"
            );
        }
    }

    /// An appended window matches painting in place over the background, band by band: bands
    /// in row order (written once), bands that overlap rows already written and piles of paints
    /// past the sweep's budget (both filled first), RGB and RGBA.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri (large inputs)")]
    fn appended_bands_match_painting_in_place() {
        let mut seed = 0x0bad_5eed_1234_5678u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for case in 0..400 {
            let w = 1 + u32::try_from(rnd(40)).unwrap_or(1);
            let h = 1 + u32::try_from(rnd(40)).unwrap_or(1);
            let cx = i64::try_from(rnd(20)).unwrap_or(0) - 10;
            let cy = i64::try_from(rnd(20)).unwrap_or(0) - 10;
            let format = if case % 2 == 0 {
                PixelFormat::Rgb8
            } else {
                PixelFormat::Rgba8
            };
            let bpp = format.bytes_per_pixel();
            let bg: &[u8] = if bpp == 3 { &[200, 100, 50] } else { &[0; 4] };
            let ordered = case % 3 != 0;
            let bands = 1 + usize::try_from(rnd(4)).unwrap_or(0);
            let per = if case % 50 == 0 {
                300
            } else {
                usize::try_from(rnd(5)).unwrap_or(0)
            };
            // every paint's samples first, so the paints can borrow them
            let mut sources = Vec::new();
            for b in 0..bands {
                // in-order bands: rows [band top, band top + 9), one band below the other
                let top = cy - 5 + i64::try_from(b).unwrap_or(0) * 12;
                for k in 0..per {
                    let x = cx + i64::try_from(rnd(u64::from(w) + 20)).unwrap_or(0) - 10;
                    let (y, th) = if ordered {
                        let y = top + i64::try_from(rnd(5)).unwrap_or(0);
                        (y, 1 + u32::try_from(rnd(4)).unwrap_or(0))
                    } else {
                        let y = cy + i64::try_from(rnd(u64::from(h) + 20)).unwrap_or(0) - 10;
                        (y, 1 + u32::try_from(rnd(25)).unwrap_or(1))
                    };
                    let tw = 1 + u32::try_from(rnd(25)).unwrap_or(1);
                    let pad = usize::try_from(rnd(3)).unwrap_or(0);
                    let stride = (uz(tw) + 2) * 3;
                    let rows = pad * stride + uz(th) * stride;
                    let data: Vec<u8> = (0..rows)
                        .map(|i| {
                            let v = (u64::try_from(i).unwrap_or(0) * 7
                                + u64::try_from(k + 13 * b).unwrap_or(0) * 31
                                + rnd(3))
                                % 256;
                            u8::try_from(v).unwrap_or(0)
                        })
                        .collect();
                    sources.push((b, x, y, tw, th, stride, pad * stride + 3, data));
                }
            }
            let mut want = vec![0u8; uz(w) * uz(h) * bpp];
            shade(&mut want, bg);
            let mut append = Append::new(Point { x: cx, y: cy }, format, Size { w, h }).unwrap();
            // these paints are all small: most cases sweep, one in five fills first
            if case % 5 != 4 {
                append.small = 0;
            }
            {
                let mut mem = Mem::packed(format, w, h, &mut want);
                let mut direct = Canvas::on_sink(Point { x: cx, y: cy }, &mut mem, false);
                for b in 0..bands {
                    let paints: Vec<Paint<'_>> = sources
                        .iter()
                        .filter(|s| s.0 == b)
                        .map(|(_, x, y, tw, th, stride, offset, data)| {
                            at(*x, *y, *tw, *th, rgb(data, *stride, *offset))
                        })
                        .collect();
                    for p in &paints {
                        direct.paint(*p).unwrap();
                    }
                    append.band(&paints, bg).unwrap();
                }
            }
            assert_eq!(
                append.finish(bg).unwrap(),
                want,
                "case {case}: {w}x{h} at {cx},{cy}, {bands} bands, ordered {ordered}"
            );
        }
    }

    /// The owned output is appended, not filled first: a band at the top of a window
    /// writes its rows and no row below, and it keeps no copy of the samples it paints.
    #[test]
    fn an_appended_window_writes_each_row_once() {
        let (w, h) = (4u32, 6u32);
        let src = solid(w, 2, [9, 8, 7]);
        let mut append = Append::new(Point::default(), PixelFormat::Rgb8, Size { w, h }).unwrap();
        append.small = 0;
        append
            .band(&[at(0, 0, w, 2, rgb(&src, uz(w) * 3, 0))], &[1, 2, 3])
            .unwrap();
        assert_eq!(
            append.out.len(),
            2 * uz(w) * 3,
            "only the band's rows are written"
        );
        assert!(!append.filled, "nothing was filled first");
        let out = append.finish(&[1, 2, 3]).unwrap();
        assert_eq!(&out[..2 * uz(w) * 3], &src[..]);
        assert!(out[2 * uz(w) * 3..].chunks(3).all(|p| p == [1, 2, 3]));
    }

    /// A new owned window holds no memory until its first band or fill (reads waiting
    /// for their bytes held a whole output each); then it holds the window once, not regrown.
    #[test]
    fn an_owned_window_is_reserved_at_its_first_write() {
        let (w, h) = (4u32, 6u32);
        let len = uz(w) * uz(h) * 3;
        let mut append = Append::new(Point::default(), PixelFormat::Rgb8, Size { w, h }).unwrap();
        append.small = 0;
        assert_eq!(append.out.capacity(), 0, "nothing reserved at the start");
        let src = solid(w, 2, [9, 8, 7]);
        append
            .band(&[at(0, 0, w, 2, rgb(&src, uz(w) * 3, 0))], &[1, 2, 3])
            .unwrap();
        assert_eq!(
            append.out.capacity(),
            len,
            "the whole window at the first band"
        );
        let out = append.finish(&[1, 2, 3]).unwrap();
        assert_eq!(out.len(), len);
        assert_eq!(out.capacity(), len);
        // a window no band reaches: reserved by the fill
        let empty = Append::new(Point::default(), PixelFormat::Rgb8, Size { w, h }).unwrap();
        assert_eq!(empty.out.capacity(), 0);
        let out = empty.finish(&[1, 2, 3]).unwrap();
        assert_eq!(out.len(), len);
        // a window whose size overflows still fails at the start
        let huge = Size {
            w: u32::MAX,
            h: u32::MAX,
        };
        assert!(Append::new(Point::default(), PixelFormat::Rgba8, huge).is_err());
    }

    /// A 3x3 source over a 4x3 window: the pixels it covers, and none past the window.
    #[test]
    fn sources_clip_to_the_window() {
        #[allow(
            clippy::type_complexity,
            reason = "each case is a source position and the output pixels it covers"
        )]
        let cases: &[(i64, i64, &[(usize, usize)])] = &[
            (
                11,
                20,
                &[
                    (1, 0),
                    (2, 0),
                    (3, 0),
                    (1, 1),
                    (2, 1),
                    (3, 1),
                    (1, 2),
                    (2, 2),
                    (3, 2),
                ],
            ),
            (7, 20, &[]),
            (8, 20, &[(0, 0), (0, 1), (0, 2)]),
            (8, 18, &[(0, 0)]),
            (14, 20, &[]),
            (13, 22, &[(3, 2)]),
            (10, 17, &[]),
            (10, 18, &[(0, 0), (1, 0), (2, 0)]),
            (10, 23, &[]),
            (i64::MIN, 20, &[]),
            (i64::MAX - 3, 20, &[]),
            (10, i64::MIN, &[]),
        ];
        let src: Vec<u8> = (1..=27).collect();
        for &(sx, sy, want) in cases {
            for format in [PixelFormat::Rgb8, PixelFormat::Rgba8] {
                let bpp = format.bytes_per_pixel();
                let mut buf = vec![0u8; 4 * 3 * bpp];
                {
                    let mut mem = Mem::packed(format, 4, 3, &mut buf);
                    let mut c = Canvas::on_sink(Point { x: 10, y: 20 }, &mut mem, false);
                    c.paint(at(sx, sy, 3, 3, rgb(&src, 9, 0))).unwrap();
                }
                let mut owned = Canvas::owned(Point { x: 10, y: 20 }, format, Size { w: 4, h: 3 });
                owned.paint(at(sx, sy, 3, 3, rgb(&src, 9, 0))).unwrap();
                let bg: &[u8] = &[0; 4][..bpp];
                assert_eq!(owned.compose(bg).unwrap(), buf, "owned = in place");
                for y in 0..3 {
                    for x in 0..4 {
                        let px = &buf[(y * 4 + x) * bpp..][..bpp];
                        if want.contains(&(x, y)) {
                            let ix = usize::try_from(10 + i64::try_from(x).unwrap_or(0) - sx)
                                .unwrap_or(0);
                            let iy = usize::try_from(20 + i64::try_from(y).unwrap_or(0) - sy)
                                .unwrap_or(0);
                            let s = &src[(iy * 3 + ix) * 3..][..3];
                            assert_eq!(&px[..3], s, "({x}, {y})");
                            if bpp == 4 {
                                assert_eq!(px[3], 255);
                            }
                        } else {
                            assert!(px.iter().all(|&b| b == 0), "({x}, {y}) {px:?}");
                        }
                    }
                }
            }
        }
    }

    /// A window whose far edge is past `i64` is background, and nothing is painted into it.
    #[test]
    fn windows_past_i64_are_background() {
        for format in [PixelFormat::Rgb8, PixelFormat::Rgba8] {
            let bpp = format.bytes_per_pixel();
            let bg: &[u8] = &[10, 20, 30, 40][..bpp];
            let mut buf = vec![0u8; 2 * 2 * bpp];
            {
                let mut mem = Mem::packed(format, 2, 2, &mut buf);
                let mut c = Canvas::on_sink(Point { x: i64::MAX, y: 0 }, &mut mem, true);
                c.fill_background(bg).unwrap();
            }
            assert_eq!(buf, bg.repeat(4));
            let owned = Canvas::owned(Point { x: 0, y: i64::MAX }, format, Size { w: 2, h: 2 });
            assert_eq!(owned.compose(bg).unwrap(), bg.repeat(4));
        }
    }

    #[test]
    fn untracked_canvases_fill_nothing() {
        let mut buf = vec![7u8; 6];
        {
            let mut mem = Mem::packed(PixelFormat::Rgb8, 2, 1, &mut buf);
            let mut c = Canvas::on_sink(Point::default(), &mut mem, false);
            c.fill_background(&[1, 2, 3]).unwrap();
        }
        assert_eq!(buf, [7; 6]);
        let mut buf = vec![7u8; 6];
        {
            let mut mem = Mem::packed(PixelFormat::Rgb8, 2, 1, &mut buf);
            let mut c = Canvas::on_sink(Point::default(), &mut mem, true);
            c.paint(at(1, 0, 1, 1, rgb(&[9, 9, 9], 3, 0))).unwrap();
            c.fill_background(&[1, 2, 3]).unwrap();
            c.fill_background(&[5, 5, 5]).unwrap();
        }
        assert_eq!(buf, [1, 2, 3, 9, 9, 9]);
    }

    /// Painted pixels are opaque. The rest is the background, alpha 0 where the format has it.
    #[test]
    fn tracked_and_layered_backgrounds() {
        let cases: &[(PixelFormat, &[u8])] = &[
            (PixelFormat::Rgba8, &[0, 0, 0, 0]),
            (PixelFormat::Rgba8, &[1, 2, 3, 0]),
            (PixelFormat::Rgb8, &[200, 100, 50]),
            (PixelFormat::Rgb8, &[255, 255, 255]),
            (PixelFormat::Bgra8, &[0, 0, 0, 0]),
        ];
        let tile: Vec<u8> = (1..=12).collect();
        for &(format, bg) in cases {
            let bpp = format.bytes_per_pixel();
            let mut want = bg.repeat(9);
            for (i, p) in [
                (4usize, [1u8, 2, 3]),
                (5, [4, 5, 6]),
                (7, [7, 8, 9]),
                (8, [10, 11, 12]),
            ] {
                let mut px = [0u8; 6];
                assert!(rgb8_to(format, &p, &mut px[..bpp]));
                want[i * bpp..(i + 1) * bpp].copy_from_slice(&px[..bpp]);
            }
            let mut buf = vec![0xeeu8; 9 * bpp];
            {
                let mut mem = Mem::packed(format, 3, 3, &mut buf);
                let mut c = Canvas::on_sink(Point { x: -1, y: -1 }, &mut mem, true);
                c.paint(at(0, 0, 2, 2, rgb(&tile, 6, 0))).unwrap();
                c.fill_background(bg).unwrap();
            }
            assert_eq!(buf, want, "{format:?}");
            let mut owned = Canvas::owned(Point { x: -1, y: -1 }, format, Size { w: 3, h: 3 });
            owned.paint(at(0, 0, 2, 2, rgb(&tile, 6, 0))).unwrap();
            assert_eq!(owned.compose(bg).unwrap(), want, "{format:?} owned");
        }
    }

    /// A source wider than the rectangle paints only the rectangle, at the source stride.
    #[test]
    fn a_wider_source_paints_only_the_rectangle() {
        let data = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let mut buf = [0u8; 6];
        {
            let mut mem = Mem::packed(PixelFormat::Rgb8, 2, 1, &mut buf);
            let mut c = Canvas::on_sink(Point::default(), &mut mem, false);
            c.paint(at(0, 0, 1, 1, rgb(&data, 6, 0))).unwrap();
        }
        assert_eq!(buf, [1, 2, 3, 0, 0, 0]);
    }

    #[test]
    fn later_paint_is_on_top() {
        let mut owned = Canvas::owned(Point::default(), PixelFormat::Rgb8, Size { w: 1, h: 1 });
        owned.paint(at(0, 0, 1, 1, rgb(&[1, 0, 0], 3, 0))).unwrap();
        owned.paint(at(0, 0, 1, 1, rgb(&[0, 0, 9], 3, 0))).unwrap();
        assert_eq!(owned.compose(&[7, 7, 7]).unwrap(), [0, 0, 9]);
    }

    #[test]
    fn a_format_a_layout_cannot_paint_is_refused() {
        let mut buf = [0u8; 3];
        let mut mem = Mem::packed(PixelFormat::Rgb8, 1, 1, &mut buf);
        let mut c = Canvas::on_sink(Point::default(), &mut mem, false);
        let err = c
            .paint(at(
                0,
                0,
                1,
                1,
                SampleView {
                    layout: SampleLayout::GRAY8,
                    stride: 1,
                    offset: 0,
                    data: &[4],
                },
            ))
            .unwrap_err();
        assert!(matches!(
            err,
            Error::InvalidRequest(InvalidRequest::Format {
                format: PixelFormat::Rgb8
            })
        ));
        assert_eq!(buf, [0; 3]);
    }

    #[test]
    fn gray_copies_into_gray() {
        let mut buf = [0u8; 2];
        {
            let mut mem = Mem::packed(PixelFormat::Gray8, 2, 1, &mut buf);
            let mut c = Canvas::on_sink(Point::default(), &mut mem, true);
            c.paint(at(
                0,
                0,
                2,
                1,
                SampleView {
                    layout: SampleLayout::GRAY8,
                    stride: 2,
                    offset: 0,
                    data: &[7, 8],
                },
            ))
            .unwrap();
            c.fill_background(&[3]).unwrap();
        }
        assert_eq!(buf, [7, 8]);
        let wide = SampleLayout {
            channels: 3,
            sample: SampleType::U16,
            color: Color::Rgb,
        };
        let mut buf = [0u8; 6];
        {
            let mut mem = Mem::packed(PixelFormat::Rgb16, 1, 1, &mut buf);
            let mut c = Canvas::on_sink(Point::default(), &mut mem, false);
            c.paint(at(
                0,
                0,
                1,
                1,
                SampleView {
                    layout: wide,
                    stride: 6,
                    offset: 0,
                    data: &[1, 2, 3, 4, 5, 6],
                },
            ))
            .unwrap();
        }
        assert_eq!(buf, [1, 2, 3, 4, 5, 6]);
    }

    /// Painting succeeds for exactly the pairs [`PixelFormat::paints_from`] names.
    #[test]
    fn canvas_converts_the_pairs_paints_from_names() {
        let rgb16 = SampleLayout {
            channels: 3,
            sample: SampleType::U16,
            color: Color::Rgb,
        };
        let layouts = [
            SampleLayout::RGB8,
            SampleLayout::GRAY8,
            SampleLayout::GRAY16,
            rgb16,
        ];
        let formats = [
            PixelFormat::Rgb8,
            PixelFormat::Rgba8,
            PixelFormat::Bgra8,
            PixelFormat::Gray8,
            PixelFormat::Gray16,
            PixelFormat::Rgb16,
        ];
        for layout in layouts {
            for format in formats {
                let bpp = layout.bytes_per_pixel();
                let src = vec![1u8; bpp];
                let mut buf = vec![0u8; format.bytes_per_pixel()];
                let mut mem = Mem::packed(format, 1, 1, &mut buf);
                let mut c = Canvas::on_sink(Point::default(), &mut mem, false);
                let painted = c
                    .paint(at(
                        0,
                        0,
                        1,
                        1,
                        SampleView {
                            layout,
                            stride: bpp,
                            offset: 0,
                            data: &src,
                        },
                    ))
                    .is_ok();
                assert_eq!(
                    painted,
                    format.paints_from(layout),
                    "{layout:?} -> {format:?}"
                );
            }
        }
    }

    /// Padding past the pixels of a row is left as the caller initialised it.
    #[test]
    fn a_padded_row_keeps_its_stride() {
        let mut buf = [9u8; 8];
        {
            let mut mem = Mem {
                layout: OutLayout {
                    format: PixelFormat::Rgb8,
                    size: Size { w: 1, h: 2 },
                    stride: 4,
                },
                buf: &mut buf,
            };
            let mut c = Canvas::on_sink(Point::default(), &mut mem, true);
            c.paint(at(0, 0, 1, 1, rgb(&[1, 2, 3], 3, 0))).unwrap();
            c.fill_background(&[4, 5, 6]).unwrap();
        }
        assert_eq!(buf, [1, 2, 3, 9, 4, 5, 6, 9]);
    }

    #[test]
    fn a_small_read_is_one_band() {
        let budget = Tuning::default().band_bytes;
        assert_eq!(band_rows(4, 1024, budget), vec![0..4]);
    }

    #[test]
    fn a_read_splits_on_whole_chunk_rows() {
        assert_eq!(band_rows(5, 1000, 2500), vec![0..2, 2..4, 4..5]);
    }

    #[test]
    fn a_row_larger_than_the_budget_is_its_own_band() {
        assert_eq!(band_rows(3, 5000, 1000), vec![0..1, 1..2, 2..3]);
        assert!(band_rows(0, 10, 100).is_empty());
        assert_eq!(band_rows(3, 0, 0), vec![0..3]);
    }

    /// An RGB sink that counts its `rows` calls and hands out at most `cap` rows, whatever was
    /// asked: a sink whose memory is shorter than its layout says.
    struct Counted<'a> {
        layout: OutLayout,
        buf: Vec<u8>,
        cap: u32,
        calls: &'a AtomicUsize,
    }

    impl<'a> Counted<'a> {
        fn rgb(w: u32, h: u32, cap: u32, calls: &'a AtomicUsize) -> Counted<'a> {
            Counted {
                layout: OutLayout {
                    format: PixelFormat::Rgb8,
                    size: Size { w, h },
                    stride: uz(w) * 3,
                },
                buf: vec![0xee; uz(w) * uz(h) * 3],
                cap,
                calls,
            }
        }
    }

    impl Sink for Counted<'_> {
        fn layout(&self) -> OutLayout {
            self.layout
        }

        fn rows(&mut self, y: u32, n: u32) -> &mut [u8] {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let s = self.layout.stride;
            let end = y.saturating_add(n).min(self.cap).max(y);
            &mut self.buf[uz(y) * s..uz(end) * s]
        }
    }

    /// One paint over the whole window, the usual aligned read: the fill finds no gap and does
    /// not touch the sink.
    #[test]
    fn one_paint_over_the_window_fills_nothing() {
        let calls = AtomicUsize::new(0);
        let mut sink = Counted::rgb(4, 3, 3, &calls);
        let tile = solid(6, 5, [1, 2, 3]);
        {
            let mut c = Canvas::on_sink(Point { x: 3, y: -2 }, &mut sink, true);
            // from above-left of the window to past its far corner
            c.paint(at(2, -3, 6, 5, rgb(&tile, 18, 0))).unwrap();
            let painted = calls.load(Ordering::Relaxed);
            c.fill_background(&[200, 100, 50]).unwrap();
            assert_eq!(
                calls.load(Ordering::Relaxed),
                painted,
                "the fill asked the sink for rows"
            );
        }
        assert_eq!(sink.buf, solid(4, 3, [1, 2, 3]));
    }

    /// One paint that misses an edge of the window by one pixel does not cover it: the column
    /// or row it misses is filled with the background, the rest keeps the paint.
    #[rstest::rstest]
    #[case::short_on_the_right(2, -3, 4, 5)]
    #[case::short_at_the_bottom(2, -3, 6, 3)]
    #[case::short_on_the_left(4, -3, 4, 5)]
    #[case::short_at_the_top(2, -1, 6, 3)]
    fn one_paint_one_pixel_short_leaves_a_gap_to_fill(
        #[case] x: i64,
        #[case] y: i64,
        #[case] w: u32,
        #[case] h: u32,
    ) {
        let (origin, size) = (Point { x: 3, y: -2 }, Size { w: 4, h: 3 });
        let calls = AtomicUsize::new(0);
        let mut sink = Counted::rgb(size.w, size.h, size.h, &calls);
        let tile = solid(w, h, [1, 2, 3]);
        {
            let mut c = Canvas::on_sink(origin, &mut sink, true);
            c.paint(at(x, y, w, h, rgb(&tile, uz(w) * 3, 0))).unwrap();
            c.fill_background(&[200, 100, 50]).unwrap();
        }
        let mut want = Vec::new();
        for py in origin.y..origin.y + i64::from(size.h) {
            for px in origin.x..origin.x + i64::from(size.w) {
                let inside =
                    (x..x + i64::from(w)).contains(&px) && (y..y + i64::from(h)).contains(&py);
                want.extend_from_slice(if inside { &[1, 2, 3] } else { &[200, 100, 50] });
            }
        }
        assert_eq!(sink.buf, want);
    }

    /// A sink that hands out fewer rows than its layout has is an error before anything is
    /// written: the paint neither panics nor writes the rows it got.
    #[rstest::rstest]
    #[case::from_the_top(0, 4)]
    #[case::from_the_middle(1, 3)]
    fn a_sink_short_of_its_layout_is_refused_before_a_write(#[case] y: i64, #[case] h: u32) {
        let calls = AtomicUsize::new(0);
        let mut sink = Counted::rgb(4, 4, 2, &calls);
        let tile = solid(4, h, [1, 2, 3]);
        let err = {
            let mut c = Canvas::on_sink(Point::default(), &mut sink, false);
            c.paint(at(0, y, 4, h, rgb(&tile, 12, 0))).unwrap_err()
        };
        assert!(
            matches!(
                err,
                Error::InvalidRequest(InvalidRequest::BufferSize { .. })
            ),
            "{err:?}"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            sink.buf,
            vec![0xee; 4 * 4 * 3],
            "a refused paint wrote rows"
        );
    }

    /// A source one byte short of its last row is refused before a row is written, on a sink
    /// and on an owned window.
    #[test]
    fn a_source_short_of_its_last_row_is_refused_before_a_write() {
        let tile = solid(2, 3, [1, 2, 3]);
        let short = &tile[..tile.len() - 1];
        let calls = AtomicUsize::new(0);
        let mut sink = Counted::rgb(2, 3, 3, &calls);
        {
            let mut c = Canvas::on_sink(Point::default(), &mut sink, true);
            assert!(c.paint(at(0, 0, 2, 3, rgb(short, 6, 0))).is_err());
        }
        assert_eq!(
            sink.buf,
            vec![0xee; 2 * 3 * 3],
            "a refused paint wrote rows"
        );
        let mut owned = Canvas::owned(Point::default(), PixelFormat::Rgb8, Size { w: 2, h: 3 });
        assert!(owned.paint(at(0, 0, 2, 3, rgb(short, 6, 0))).is_err());
    }
    /// `Append` against painting in place on a pre-filled sink, for every
    /// layout and format pair the executor paints, bands that abut exactly (written once, no
    /// fallback), bands out of order or overlapping (fallback), paints partly or wholly outside
    /// the window, empty bands and empty windows.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn append_matches_in_place_for_every_pair() {
        let rgb16 = SampleLayout {
            channels: 3,
            sample: SampleType::U16,
            color: Color::Rgb,
        };
        let pairs = [
            (SampleLayout::RGB8, PixelFormat::Rgb8),
            (SampleLayout::RGB8, PixelFormat::Rgba8),
            (SampleLayout::RGB8, PixelFormat::Bgra8),
            (SampleLayout::GRAY8, PixelFormat::Gray8),
            (SampleLayout::GRAY16, PixelFormat::Gray16),
            (rgb16, PixelFormat::Rgb16),
        ];
        let mut seed = 0x51ed_270b_a11e_c0deu64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n.max(1)
        };
        let mut no_fallback = 0;
        for case in 0..1200 {
            let (layout, format) = pairs[case % pairs.len()];
            let sb = layout.bytes_per_pixel();
            let bpp = format.bytes_per_pixel();
            let w = u32::try_from(rnd(30)).unwrap() + u32::from(case % 17 != 0);
            let h = u32::try_from(rnd(30)).unwrap() + u32::from(case % 19 != 0);
            let cx = i64::try_from(rnd(40)).unwrap() - 20;
            let cy = i64::try_from(rnd(40)).unwrap() - 20;
            let bg: Vec<u8> = (0..bpp).map(|i| 100 + u8::try_from(i).unwrap()).collect();
            // 0: bands that abut exactly, top to bottom; 1: random rows; 2: abutting, last band
            // reaches back one row
            let kind = case % 3;
            let bands = 1 + usize::try_from(rnd(5)).unwrap();
            let band_h = 1 + i64::try_from(rnd(8)).unwrap();
            let mut sources = Vec::new();
            for b in 0..bands {
                let top = cy - 3 + i64::try_from(b).unwrap() * band_h;
                let per = usize::try_from(rnd(4)).unwrap();
                for k in 0..per {
                    let tw = 1 + u32::try_from(rnd(20)).unwrap();
                    let x = cx + i64::try_from(rnd(u64::from(w) + 10)).unwrap() - 5;
                    let (y, th) = match kind {
                        1 => (
                            cy + i64::try_from(rnd(u64::from(h) + 10)).unwrap() - 5,
                            1 + u32::try_from(rnd(12)).unwrap(),
                        ),
                        _ => {
                            let back = i64::from(kind == 2 && b + 1 == bands && b > 0);
                            // a paint of the band starts at its top or below, ends at its end
                            let y0 = top - back
                                + i64::try_from(rnd(u64::try_from(band_h).unwrap())).unwrap();
                            let th = u32::try_from((top + band_h - y0).max(1)).unwrap();
                            (y0, th)
                        }
                    };
                    let pad = usize::try_from(rnd(3)).unwrap();
                    let stride = (uz(tw) + usize::try_from(rnd(3)).unwrap()) * sb;
                    let len = pad + uz(th) * stride;
                    let data: Vec<u8> = (0..len)
                        .map(|i| u8::try_from((i * 13 + k * 7 + b * 31 + case) % 251).unwrap())
                        .collect();
                    sources.push((b, x, y, tw, th, stride, pad, data));
                }
            }
            let mut want = vec![0u8; uz(w) * uz(h) * bpp];
            shade(&mut want, &bg);
            let origin = Point { x: cx, y: cy };
            let mut append = Append::new(origin, format, Size { w, h }).unwrap();
            append.small = 0;
            {
                let mut mem = Mem::packed(format, w, h, &mut want);
                let mut direct = Canvas::on_sink(origin, &mut mem, false);
                for b in 0..bands {
                    let paints: Vec<Paint<'_>> = sources
                        .iter()
                        .filter(|s| s.0 == b)
                        .map(|(_, x, y, tw, th, stride, pad, data)| {
                            at(
                                *x,
                                *y,
                                *tw,
                                *th,
                                SampleView {
                                    layout,
                                    stride: *stride,
                                    offset: *pad,
                                    data,
                                },
                            )
                        })
                        .collect();
                    for p in &paints {
                        direct.paint(*p).unwrap();
                    }
                    append.band(&paints, &bg).unwrap();
                    if !append.filled {
                        // rows appended so far are exactly the rows down to `next`
                        let rows = dist(cy, append.next);
                        assert_eq!(append.out.len(), rows * uz(w) * bpp, "case {case}");
                    }
                }
            }
            if kind == 0 && !append.filled {
                no_fallback += 1;
            }
            if kind == 0 && w > 0 && h > 0 {
                assert!(!append.filled, "case {case}: abutting bands fell back");
            }
            assert_eq!(
                append.finish(&bg).unwrap(),
                want,
                "case {case}: {layout:?} -> {format:?} {w}x{h} at {cx},{cy}, kind {kind}"
            );
        }
        assert!(no_fallback > 100, "{no_fallback}");
    }

    /// A band of small paints only is filled first and painted in order, the pixels of the
    /// sweep: overlapping tiles (MIRAX camera images at a low level) and a grid of small tiles
    /// (BIF low levels). One large paint among them keeps the band on the sweep.
    #[test]
    fn a_band_of_small_paints_is_filled_first() {
        let (w, h) = (100u32, 90u32);
        let bg = [7u8, 8, 9];
        let big = solid(SMALL_PAINT, SMALL_PAINT, [1, 2, 3]);
        // (tile size, distance between tiles): MIRAX-like overlap, BIF-like grid
        for (size, step) in [(40u32, 30i64), (32, 32)] {
            let tiles: Vec<(i64, i64, Vec<u8>)> = (0..16)
                .map(|k: u32| {
                    let (col, row) = (i64::from(k % 4), i64::from(k / 4));
                    let data = (0..uz(size) * uz(size) * 3)
                        .map(|i| u8::try_from((i * 7 + uz(k) * 31) % 251).unwrap())
                        .collect();
                    (col * step - 5, row * step - 5, data)
                })
                .collect();
            for with_big in [false, true] {
                let mut paints: Vec<Paint<'_>> = tiles
                    .iter()
                    .map(|(x, y, data)| at(*x, *y, size, size, rgb(data, uz(size) * 3, 0)))
                    .collect();
                if with_big {
                    let view = rgb(&big, uz(SMALL_PAINT) * 3, 0);
                    paints.push(at(20, 10, SMALL_PAINT, SMALL_PAINT, view));
                }
                let mut want = solid(w, h, bg);
                {
                    let mut mem = Mem::packed(PixelFormat::Rgb8, w, h, &mut want);
                    let mut direct = Canvas::on_sink(Point::default(), &mut mem, false);
                    for p in &paints {
                        direct.paint(*p).unwrap();
                    }
                }
                let mut append =
                    Append::new(Point::default(), PixelFormat::Rgb8, Size { w, h }).unwrap();
                append.band(&paints, &bg).unwrap();
                let case = format!("tiles {size} px every {step}, a large paint: {with_big}");
                assert_eq!(append.filled, !with_big, "{case}");
                assert_eq!(append.finish(&bg).unwrap(), want, "{case}");
            }
        }
    }

    /// Only the width of the paints sends a band to fill first. Strips as
    /// wide as the window and 16 rows high (a strip TIFF's, libtiff's default size) are
    /// appended, as are tiles of 256 px; columns 16 px wide, however tall, are filled first.
    #[test]
    fn short_full_width_strips_are_appended() {
        let (w, h) = (300u32, 90u32);
        let bg = [7u8, 8, 9];
        // (paint width, paint height, filled first): strips, columns, normal tiles
        for (pw, ph, filled) in [(w, 16u32, false), (16, h, true), (256, 256, false)] {
            let (cols, rows) = (w.div_ceil(pw), h.div_ceil(ph));
            let sources: Vec<(i64, i64, Vec<u8>)> = (0..cols * rows)
                .map(|k| {
                    let (col, row) = (i64::from(k % cols), i64::from(k / cols));
                    let data = (0..uz(pw) * uz(ph) * 3)
                        .map(|i| u8::try_from((i * 7 + uz(k) * 31) % 251).unwrap())
                        .collect();
                    (col * i64::from(pw), row * i64::from(ph), data)
                })
                .collect();
            let paints: Vec<Paint<'_>> = sources
                .iter()
                .map(|(x, y, data)| at(*x, *y, pw, ph, rgb(data, uz(pw) * 3, 0)))
                .collect();
            let mut want = solid(w, h, bg);
            {
                let mut mem = Mem::packed(PixelFormat::Rgb8, w, h, &mut want);
                let mut direct = Canvas::on_sink(Point::default(), &mut mem, false);
                for p in &paints {
                    direct.paint(*p).unwrap();
                }
            }
            let mut append =
                Append::new(Point::default(), PixelFormat::Rgb8, Size { w, h }).unwrap();
            append.band(&paints, &bg).unwrap();
            let case = format!("paints of {pw}x{ph}");
            assert_eq!(append.filled, filled, "{case}");
            assert_eq!(append.finish(&bg).unwrap(), want, "{case}");
        }
    }

    /// A band whose later paint runs off its view fails as painting in place
    /// fails, and nothing of the band is appended.
    #[test]
    fn a_bad_paint_fails_the_band() {
        let good = solid(4, 2, [1, 2, 3]);
        let short = vec![9u8; 5];
        let paints = [
            at(0, 0, 4, 2, rgb(&good, 12, 0)),
            at(0, 0, 2, 2, rgb(&short, 6, 0)),
        ];
        let mut append =
            Append::new(Point::default(), PixelFormat::Rgb8, Size { w: 4, h: 4 }).unwrap();
        let e = append.band(&paints, &[0, 0, 0]).unwrap_err();
        assert!(append.out.is_empty());
        let mut buf = vec![0u8; 48];
        let mut mem = Mem::packed(PixelFormat::Rgb8, 4, 4, &mut buf);
        let mut c = Canvas::on_sink(Point::default(), &mut mem, false);
        c.paint(paints[0]).unwrap();
        let e2 = c.paint(paints[1]).unwrap_err();
        assert_eq!(format!("{e:?}"), format!("{e2:?}"));
    }
}

/// A canvas on a tracked sink records only the rectangles it painted, no copy of the pixels.
#[cfg(test)]
mod tracked_sink {
    use super::*;

    struct Mem2 {
        layout: OutLayout,
        buf: Vec<u8>,
    }

    impl Sink for Mem2 {
        fn layout(&self) -> OutLayout {
            self.layout
        }
        fn rows(&mut self, y: u32, n: u32) -> &mut [u8] {
            let s = self.layout.stride;
            &mut self.buf[uz(y) * s..uz(y + n) * s]
        }
    }

    #[test]
    fn a_tracked_sink_keeps_no_copy_of_its_pixels() {
        let (w, h) = (512u32, 512u32);
        let mut sink = Mem2 {
            layout: OutLayout {
                format: PixelFormat::Rgb8,
                size: Size { w, h },
                stride: uz(w) * 3,
            },
            buf: vec![0; uz(w) * uz(h) * 3],
        };
        let tile = vec![3u8; uz(w) * uz(h) * 3];
        let mut c = Canvas::on_sink(Point::default(), &mut sink, true);
        c.paint(Paint {
            at: Point::default(),
            size: Size { w, h },
            view: SampleView {
                layout: SampleLayout::RGB8,
                stride: uz(w) * 3,
                offset: 0,
                data: &tile,
            },
        })
        .unwrap();
        let copied: usize = c
            .recorded
            .as_ref()
            .map_or(0, |l| l.iter().map(|x| x.samples.len()).sum());
        assert_eq!(
            copied, 0,
            "a 512 px paint on a sink kept {copied} bytes of copies"
        );
    }
}
