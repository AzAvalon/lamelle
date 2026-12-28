//! Points, sizes, rectangles and level extents, and the grid walk most formats share.
//!
//! Coordinates are pixels of one level. A pixel exists at `0 <= x < width` of its level and
//! below `i64::MAX`: rectangles reaching past `i64::MAX` are clipped there, never wrapped.

use std::ops::Range;

use super::plan::Paint;

/// A position in the pixels of a level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Point {
    pub x: i64,
    pub y: i64,
}

/// A width and a height in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Size {
    /// Width in pixels.
    pub w: u32,
    /// Height in pixels.
    pub h: u32,
}

impl Size {
    /// `w * h`: two `u32` values, so the product always fits a `u64`.
    pub fn pixels(self) -> u64 {
        u64::from(self.w) * u64::from(self.h)
    }
}

/// A window in the pixels of one level. May lie partly or wholly outside the level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: i64,
    pub y: i64,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub fn new(x: i64, y: i64, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }

    pub fn size(&self) -> Size {
        Size {
            w: self.w,
            h: self.h,
        }
    }

    /// No pixel: a width or a height of 0.
    pub fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    /// One past the last column, saturated at `i64::MAX`.
    pub fn x_end(&self) -> i64 {
        self.x.saturating_add_unsigned(u64::from(self.w))
    }

    /// One past the last row, saturated at `i64::MAX`.
    pub fn y_end(&self) -> i64 {
        self.y.saturating_add_unsigned(u64::from(self.h))
    }

    /// The pixels in both rectangles; `None` when there is none.
    pub fn intersect(&self, other: &Rect) -> Option<Rect> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let x_end = self.x_end().min(other.x_end());
        let y_end = self.y_end().min(other.y_end());
        if x >= x_end || y >= y_end {
            return None;
        }
        // within one of the two rectangles: at most a `u32` across
        Some(Rect {
            x,
            y,
            w: u32::try_from(x.abs_diff(x_end)).ok()?,
            h: u32::try_from(y.abs_diff(y_end)).ok()?,
        })
    }
}

/// The size of a level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Extent {
    pub w: u64,
    pub h: u64,
}

/// A rectangle of a level holding data, in the pixels of that level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Region {
    /// Left edge.
    pub x: i64,
    /// Top edge.
    pub y: i64,
    /// Width in pixels.
    pub width: u64,
    /// Height in pixels.
    pub height: u64,
}

/// A regular grid of chunks over a level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grid {
    /// The level size in pixels.
    pub extent: Extent,
    /// The nominal chunk size.
    pub tile: Size,
    /// The level position of chunk (0, 0); (0, 0) for most formats.
    pub origin: Point,
    /// True when edge chunks are stored smaller (TIFF strips); false when they are stored at
    /// full size and padded (TIFF tiles, DICOM frames).
    pub clipped_edge: bool,
}

/// One axis of a grid: where chunk 0 starts, the chunk length, the level length.
#[derive(Clone, Copy)]
struct Axis {
    origin: i64,
    tile: u32,
    len: u64,
}

impl Axis {
    /// Chunks from the origin to the end of the level: those that hold pixels of the level.
    /// 0 for chunks of length 0. Saturates at `u64::MAX`.
    fn count(self) -> u64 {
        if self.tile == 0 {
            return 0;
        }
        let span = i128::from(self.len) - i128::from(self.origin);
        if span <= 0 {
            return 0;
        }
        let n = (span + i128::from(self.tile) - 1) / i128::from(self.tile);
        u64::try_from(n).unwrap_or(u64::MAX)
    }

    /// The pixels `lo..hi` clipped to the level and to `i64::MAX`.
    fn clip(self, lo: i64, hi: i64) -> Option<(i128, i128)> {
        let lo = i128::from(lo).max(0);
        let hi = i128::from(hi).min(i128::from(self.len));
        (lo < hi).then_some((lo, hi))
    }

    /// The chunks holding the pixels `lo..hi` (clipped by [`Axis::clip`]), within `0..count`.
    fn chunks(self, lo: i128, hi: i128, count: u64) -> Range<u64> {
        if self.tile == 0 {
            return 0..0;
        }
        let (origin, tile) = (i128::from(self.origin), i128::from(self.tile));
        let first = (lo - origin).div_euclid(tile).max(0);
        let end = ((hi - 1 - origin).div_euclid(tile) + 1).min(i128::from(count));
        if first >= end {
            return 0..0;
        }
        // both within 0..=count
        u64::try_from(first).unwrap_or(u64::MAX)..u64::try_from(end).unwrap_or(0)
    }

    /// Where chunk `i` starts, in level pixels.
    fn start(self, i: u64) -> i128 {
        i128::from(self.origin) + i128::from(i) * i128::from(self.tile)
    }
}

impl Grid {
    fn x(&self) -> Axis {
        Axis {
            origin: self.origin.x,
            tile: self.tile.w,
            len: self.extent.w,
        }
    }

    fn y(&self) -> Axis {
        Axis {
            origin: self.origin.y,
            tile: self.tile.h,
            len: self.extent.h,
        }
    }

    /// Chunks across: from the origin to the right edge of the level. 0 for a chunk width of 0.
    pub fn cols(&self) -> u64 {
        self.x().count()
    }

    /// Chunks down: from the origin to the bottom edge of the level. 0 for a chunk height of 0.
    pub fn rows(&self) -> u64 {
        self.y().count()
    }

    /// Chunks of the grid, `cols * rows`; `None` past `u64::MAX`, where chunk indices do not
    /// exist and [`Grid::cover`] finds nothing.
    pub fn chunks(&self) -> Option<u64> {
        self.cols().checked_mul(self.rows())
    }

    /// The window `r` clipped to the level, and the columns and rows of the chunks it touches.
    fn span(&self, r: Rect) -> Option<(Range<u64>, Range<u64>, [i128; 4])> {
        let (x, y) = (self.x(), self.y());
        let (x0, x1) = x.clip(r.x, r.x_end())?;
        let (y0, y1) = y.clip(r.y, r.y_end())?;
        let cols = x.chunks(x0, x1, x.count());
        let rows = y.chunks(y0, y1, y.count());
        (!cols.is_empty() && !rows.is_empty()).then_some((cols, rows, [x0, x1, y0, y1]))
    }

    /// The columns and the rows of the chunks `r` touches; `None` when it touches none.
    pub(crate) fn touched(&self, r: Rect) -> Option<(Range<u64>, Range<u64>)> {
        self.chunks()?;
        self.span(r).map(|(cols, rows, _)| (cols, rows))
    }

    /// How many chunks [`Grid::cover`] yields for `r`, saturated at `u64::MAX`: the count a
    /// plan checks against its limit before it walks them.
    pub fn count(&self, r: Rect) -> u64 {
        match (self.chunks(), self.span(r)) {
            (Some(_), Some((cols, rows, _))) => {
                (cols.end - cols.start).saturating_mul(rows.end - rows.start)
            }
            _ => 0,
        }
    }

    /// Chunks intersecting `r`, row-major, with the paint of each. No allocation per chunk.
    ///
    /// A chunk index is `row * cols + col`. Each paint is the part of the chunk's cell inside
    /// both `r` and the level, in level pixels; `src` is where that part starts in the chunk.
    /// `step` counts the chunks yielded, from 0: the step of a plan with one step per chunk in
    /// this order. Pixels of `r` outside the level, or before the origin, get no paint.
    pub fn cover(&self, r: Rect) -> impl Iterator<Item = (u64, Paint)> + '_ {
        let span = self.chunks().and(self.span(r));
        let (cols, rows, window) = span.unwrap_or((0..0, 0..0, [0; 4]));
        Cover {
            grid: self,
            stride: self.cols(),
            col: cols.start,
            cols,
            row: rows.start,
            rows_end: rows.end,
            window,
            step: 0,
        }
    }

    /// The size of chunk `index` as stored: the nominal size, or with [`Grid::clipped_edge`]
    /// the part of it inside the level. `None` for an index past the grid.
    pub fn stored_size(&self, index: u64) -> Option<Size> {
        let cols = self.cols();
        if index >= self.chunks()? {
            return None;
        }
        if !self.clipped_edge {
            return Some(self.tile);
        }
        let (col, row) = (index % cols, index / cols);
        let clip = |a: Axis, i: u64| {
            let left = i128::from(a.len) - a.start(i);
            // the last chunk holds at least one pixel of the level: 1..=tile
            u32::try_from(left.clamp(0, i128::from(a.tile))).unwrap_or(a.tile)
        };
        Some(Size {
            w: clip(self.x(), col),
            h: clip(self.y(), row),
        })
    }
}

/// The walk of [`Grid::cover`].
struct Cover<'a> {
    grid: &'a Grid,
    /// Chunks per row of the grid.
    stride: u64,
    cols: Range<u64>,
    col: u64,
    row: u64,
    rows_end: u64,
    /// The window clipped to the level: x0, x1, y0, y1.
    window: [i128; 4],
    step: u32,
}

/// `v`, which the clipping keeps within `i64`, as an `i64`.
fn fit_i64(v: i128) -> i64 {
    debug_assert!(i64::try_from(v).is_ok(), "{v} outside i64");
    i64::try_from(v).unwrap_or(if v < 0 { i64::MIN } else { i64::MAX })
}

/// `v`, which the clipping keeps within one chunk, as a `u32`.
fn fit_u32(v: i128) -> u32 {
    debug_assert!(u32::try_from(v).is_ok(), "{v} outside u32");
    u32::try_from(v).unwrap_or(if v < 0 { 0 } else { u32::MAX })
}

impl Iterator for Cover<'_> {
    type Item = (u64, Paint);

    fn next(&mut self) -> Option<(u64, Paint)> {
        if self.row >= self.rows_end || self.cols.is_empty() {
            return None;
        }
        let (col, row) = (self.col, self.row);
        let (ax, ay) = (self.grid.x(), self.grid.y());
        let [x0, x1, y0, y1] = self.window;
        let (cx, cy) = (ax.start(col), ay.start(row));
        let (dx0, dx1) = (cx.max(x0), (cx + i128::from(ax.tile)).min(x1));
        let (dy0, dy1) = (cy.max(y0), (cy + i128::from(ay.tile)).min(y1));
        let paint = Paint {
            step: self.step,
            dst: Rect {
                x: fit_i64(dx0),
                y: fit_i64(dy0),
                w: fit_u32(dx1 - dx0),
                h: fit_u32(dy1 - dy0),
            },
            src: Point {
                x: fit_i64(dx0 - cx),
                y: fit_i64(dy0 - cy),
            },
        };
        // `cover` checked that `cols * rows` fits
        let index = row * self.stride + col;
        self.step = self.step.saturating_add(1);
        self.col += 1;
        if self.col == self.cols.end {
            self.col = self.cols.start;
            self.row += 1;
        }
        Some((index, paint))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        if self.row >= self.rows_end || self.cols.is_empty() {
            return (0, Some(0));
        }
        let width = self.cols.end - self.cols.start;
        let left = (self.rows_end - self.row - 1)
            .checked_mul(width)
            .and_then(|n| n.checked_add(self.cols.end - self.col))
            .and_then(|n| usize::try_from(n).ok());
        (left.unwrap_or(usize::MAX), left)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::test_rng::Rng;

    fn grid(w: u64, h: u64, tw: u32, th: u32) -> Grid {
        Grid {
            extent: Extent { w, h },
            tile: Size { w: tw, h: th },
            origin: Point::default(),
            clipped_edge: false,
        }
    }

    const G: Grid = Grid {
        extent: Extent { w: 100, h: 50 },
        tile: Size { w: 32, h: 32 },
        origin: Point { x: 0, y: 0 },
        clipped_edge: false,
    };

    /// The (col, row) of the chunks `cover` yields.
    fn cells(g: &Grid, r: Rect) -> Vec<(u64, u64)> {
        g.cover(r)
            .map(|(i, _)| (i % g.cols(), i / g.cols()))
            .collect()
    }

    /// The chunks of windows at, one before and one past each edge of the level and of the
    /// chunks.
    #[rstest::rstest]
    #[case::first_pixel(0, 0, 1, 1, &[(0, 0)])]
    #[case::last_pixel_of_a_tile(31, 31, 1, 1, &[(0, 0)])]
    #[case::across_four_tiles(31, 31, 2, 2, &[(0, 0), (1, 0), (0, 1), (1, 1)])]
    #[case::first_pixel_of_a_tile(32, 32, 1, 1, &[(1, 1)])]
    #[case::last_pixel(99, 49, 1, 1, &[(3, 1)])]
    #[case::past_the_last_pixel(99, 49, 100, 100, &[(3, 1)])]
    #[case::right_of_the_level(100, 0, 5, 5, &[])]
    #[case::below_the_level(0, 50, 5, 5, &[])]
    #[case::above_left(-1, -1, 1, 1, &[])]
    #[case::above_left_touching(-1, -1, 2, 2, &[(0, 0)])]
    #[case::empty_width(10, 10, 0, 10, &[])]
    #[case::empty_height(10, 10, 10, 0, &[])]
    #[case::whole_level(0, 0, 100, 50, &[(0, 0), (1, 0), (2, 0), (3, 0), (0, 1), (1, 1), (2, 1), (3, 1)])]
    #[case::from_i64_min(i64::MIN, 0, u32::MAX, 10, &[])]
    #[case::near_i64_max(i64::MAX - 10, 0, 10, 10, &[])]
    #[case::at_i64_max(i64::MAX, i64::MAX, u32::MAX, u32::MAX, &[])]
    #[case::huge_window(-(1 << 40), -(1 << 40), u32::MAX, u32::MAX, &[])]
    #[case::wide_window_from_the_left(-i64::from(u32::MAX) + 33, 40, u32::MAX, 1, &[(0, 1), (1, 1)])]
    fn chunks_of_windows(
        #[case] x: i64,
        #[case] y: i64,
        #[case] w: u32,
        #[case] h: u32,
        #[case] want: &[(u64, u64)],
    ) {
        let r = Rect::new(x, y, w, h);
        assert_eq!(cells(&G, r), want);
        assert_eq!(G.count(r), u64::try_from(want.len()).unwrap());
        assert_eq!(G.cover(r).size_hint(), (want.len(), Some(want.len())));
    }

    #[rstest::rstest]
    #[case::exact(grid(64, 64, 32, 32), (2, 2))]
    #[case::one_over(grid(65, 33, 32, 32), (3, 2))]
    #[case::one_pixel(grid(1, 1, 256, 256), (1, 1))]
    #[case::empty(grid(0, 0, 256, 256), (0, 0))]
    #[case::one_pixel_tiles(grid(1 << 31, 3, 1, 1), (1 << 31, 3))]
    #[case::u32_tiles(grid(u64::MAX, u64::from(u32::MAX) + 1, u32::MAX, u32::MAX), (4_294_967_297, 2))]
    #[case::zero_width_tiles(grid(64, 64, 0, 32), (0, 2))]
    #[case::zero_height_tiles(grid(64, 64, 32, 0), (2, 0))]
    fn grid_columns_and_rows(#[case] g: Grid, #[case] want: (u64, u64)) {
        assert_eq!((g.cols(), g.rows()), want);
    }

    /// Chunks of size 0 make an empty grid: nothing covered, nothing divided by zero.
    #[rstest::rstest]
    fn zero_sized_chunks_cover_nothing(#[values((0, 32), (32, 0), (0, 0))] tile: (u32, u32)) {
        let g = grid(64, 64, tile.0, tile.1);
        assert_eq!(g.cover(Rect::new(0, 0, 64, 64)).count(), 0);
        assert_eq!(g.count(Rect::new(0, 0, 64, 64)), 0);
        assert_eq!(g.chunks(), Some(0));
        assert_eq!(g.stored_size(0), None);
    }

    /// Cells clipped to the level: the last column and row are partial.
    #[rstest::rstest]
    #[case::first(0, 0, (0, 0, 32, 32))]
    #[case::last_column(3, 0, (96, 0, 4, 32))]
    #[case::last_row(1, 1, (32, 32, 32, 18))]
    #[case::corner(3, 1, (96, 32, 4, 18))]
    fn cells_paint_within_the_level(
        #[case] col: u64,
        #[case] row: u64,
        #[case] want: (i64, i64, u32, u32),
    ) {
        let whole = Rect::new(-5, -5, 200, 200);
        let (_, p) = G.cover(whole).find(|&(i, _)| i == row * 4 + col).unwrap();
        assert_eq!((p.dst.x, p.dst.y, p.dst.w, p.dst.h), want);
        assert_eq!(p.src, Point::default());
        assert_eq!(
            u64::from(p.step),
            row * 4 + col,
            "the whole grid: steps are indices"
        );
    }

    /// A window inside one chunk paints from the matching chunk pixel.
    #[test]
    fn paints_start_where_the_window_enters_the_chunk() {
        let ps: Vec<_> = G.cover(Rect::new(40, 10, 30, 30)).collect();
        assert_eq!(
            ps,
            [
                (
                    1,
                    Paint {
                        step: 0,
                        dst: Rect::new(40, 10, 24, 22),
                        src: Point { x: 8, y: 10 }
                    }
                ),
                (
                    2,
                    Paint {
                        step: 1,
                        dst: Rect::new(64, 10, 6, 22),
                        src: Point { x: 0, y: 10 }
                    }
                ),
                (
                    5,
                    Paint {
                        step: 2,
                        dst: Rect::new(40, 32, 24, 8),
                        src: Point { x: 8, y: 0 }
                    }
                ),
                (
                    6,
                    Paint {
                        step: 3,
                        dst: Rect::new(64, 32, 6, 8),
                        src: Point { x: 0, y: 0 }
                    }
                ),
            ]
        );
    }

    /// 1 x 1 chunks: a 1024 x 1024 window is counted exactly, a wider one past `u32` too.
    #[test]
    fn counts_of_large_windows() {
        let g = grid(1 << 20, 1 << 20, 1, 1);
        assert_eq!(g.count(Rect::new(5, 5, 1024, 1024)), 1 << 20);
        assert_eq!(g.count(Rect::new(5, 5, 1024, 1025)), (1 << 20) + 1024);
        assert_eq!(
            g.count(Rect::new(0, 0, u32::MAX, u32::MAX)),
            (1u64 << 20) * (1 << 20)
        );
        // a window mostly outside the level counts the chunks it covers
        assert_eq!(g.count(Rect::new(-(1 << 30), 0, 1 << 31, 1)), 1 << 20);
    }

    /// A grid whose chunk count passes `u64::MAX` has no chunk indices: nothing is covered.
    #[test]
    fn grids_past_u64_chunks_cover_nothing() {
        let g = grid(u64::MAX, u64::MAX, 1, 1);
        assert_eq!(g.chunks(), None);
        assert_eq!(g.cover(Rect::new(0, 0, 4, 4)).count(), 0);
        assert_eq!(g.count(Rect::new(0, 0, 4, 4)), 0);
        assert_eq!(g.stored_size(0), None);
    }

    /// A grid starting before or after the level's origin: chunk (0, 0) starts there, pixels
    /// before it have no chunk.
    #[rstest::rstest]
    #[case::before(-10, -3, &[(0, 0, Rect::new(0, 0, 22, 29), Point { x: 10, y: 3 }), (1, 0, Rect::new(22, 0, 18, 29), Point { x: 0, y: 3 })])]
    #[case::after(10, 4, &[(0, 0, Rect::new(10, 4, 30, 25), Point { x: 0, y: 0 })])]
    fn origins_move_the_grid(
        #[case] ox: i64,
        #[case] oy: i64,
        #[case] want: &[(u64, u64, Rect, Point)],
    ) {
        let g = Grid {
            origin: Point { x: ox, y: oy },
            ..grid(40, 29, 32, 32)
        };
        let got: Vec<_> = g
            .cover(Rect::new(0, 0, 40, 29))
            .map(|(i, p)| (i % g.cols(), i / g.cols(), p.dst, p.src))
            .collect();
        assert_eq!(got, want);
    }

    /// Stored sizes: the nominal size, or with clipped edges the part inside the level.
    #[rstest::rstest]
    #[case::padded(false, 3, Some(Size { w: 32, h: 32 }))]
    #[case::clipped_inside(true, 1, Some(Size { w: 32, h: 32 }))]
    #[case::clipped_last_column(true, 3, Some(Size { w: 4, h: 32 }))]
    #[case::clipped_last_row(true, 4, Some(Size { w: 32, h: 18 }))]
    #[case::clipped_corner(true, 7, Some(Size { w: 4, h: 18 }))]
    #[case::past_the_grid(true, 8, None)]
    #[case::past_the_grid_padded(false, 8, None)]
    fn stored_sizes(#[case] clipped: bool, #[case] index: u64, #[case] want: Option<Size>) {
        let g = Grid {
            clipped_edge: clipped,
            ..G
        };
        assert_eq!(g.stored_size(index), want);
    }

    #[rstest::rstest]
    #[case::inside(
        Rect::new(0, 0, 10, 10),
        Rect::new(2, 3, 4, 5),
        Some(Rect::new(2, 3, 4, 5))
    )]
    #[case::overlap(Rect::new(0, 0, 10, 10), Rect::new(8, -2, 4, 5), Some(Rect::new(8, 0, 2, 3)))]
    #[case::touching(Rect::new(0, 0, 10, 10), Rect::new(10, 0, 4, 5), None)]
    #[case::empty(Rect::new(0, 0, 10, 10), Rect::new(2, 2, 0, 5), None)]
    #[case::at_i64_max(Rect::new(i64::MAX - 2, 0, 10, 1), Rect::new(i64::MAX - 5, 0, 10, 1), Some(Rect::new(i64::MAX - 2, 0, 2, 1)))]
    #[case::from_i64_min(Rect::new(i64::MIN, 0, u32::MAX, 1), Rect::new(i64::MIN + 1, 0, 1, 1), Some(Rect::new(i64::MIN + 1, 0, 1, 1)))]
    fn intersections(#[case] a: Rect, #[case] b: Rect, #[case] want: Option<Rect>) {
        assert_eq!(a.intersect(&b), want);
        assert_eq!(b.intersect(&a), want);
    }

    #[test]
    fn ends_saturate_at_i64_max() {
        let r = Rect::new(i64::MAX - 1, i64::MIN, u32::MAX, u32::MAX);
        assert_eq!(r.x_end(), i64::MAX);
        assert_eq!(r.y_end(), i64::MIN + i64::from(u32::MAX));
        assert!(Rect::new(0, 0, 0, 1).is_empty() && !Rect::new(0, 0, 1, 1).is_empty());
        assert_eq!(
            Size {
                w: u32::MAX,
                h: u32::MAX
            }
            .pixels(),
            0xffff_fffe_0000_0001
        );
    }

    /// Property: over random grids (origins, edges) and windows (partly or wholly outside),
    /// every pixel of the window inside the level and the grid is painted once, by the chunk
    /// whose cell holds it, from the chunk pixel at its offset in that cell; no paint leaves
    /// the window or the level; indices are row-major and steps count up from 0.
    #[test]
    #[cfg_attr(miri, ignore = "per-pixel reference: too slow under Miri")]
    fn cover_matches_a_per_pixel_reference() {
        let mut rng = Rng::new(0x2545_f491_4f6c_dd1d);
        for case in 0..2000 {
            let g = Grid {
                extent: Extent {
                    w: rng.below(60),
                    h: rng.below(60),
                },
                tile: Size {
                    w: u32::try_from(1 + rng.below(17)).unwrap(),
                    h: u32::try_from(1 + rng.below(17)).unwrap(),
                },
                origin: if case % 3 == 0 {
                    Point {
                        x: rng.range_i64(-20, 20),
                        y: rng.range_i64(-20, 20),
                    }
                } else {
                    Point::default()
                },
                clipped_edge: case % 2 == 0,
            };
            let r = Rect::new(
                rng.range_i64(-30, 70),
                rng.range_i64(-30, 70),
                u32::try_from(rng.below(50)).unwrap(),
                u32::try_from(rng.below(50)).unwrap(),
            );
            let paints: Vec<_> = g.cover(r).collect();
            assert_eq!(u64::try_from(paints.len()).unwrap(), g.count(r));
            let mut owner = std::collections::HashMap::new();
            for (k, &(index, p)) in paints.iter().enumerate() {
                assert_eq!(usize::try_from(p.step).unwrap(), k, "case {case}");
                assert!(!p.dst.is_empty(), "case {case}: {p:?}");
                if k > 0 {
                    assert!(paints[k - 1].0 < index, "case {case}: row-major");
                }
                for y in p.dst.y..p.dst.y_end() {
                    for x in p.dst.x..p.dst.x_end() {
                        let src = (x - p.dst.x + p.src.x, y - p.dst.y + p.src.y);
                        assert!(owner.insert((x, y), (index, src)).is_none(), "case {case}");
                    }
                }
            }
            let level = Rect::new(
                0,
                0,
                u32::try_from(g.extent.w).unwrap(),
                u32::try_from(g.extent.h).unwrap(),
            );
            for y in r.y..r.y_end() {
                for x in r.x..r.x_end() {
                    let inside = level.intersect(&Rect::new(x, y, 1, 1)).is_some();
                    let (dx, dy) = (x - g.origin.x, y - g.origin.y);
                    let want = (inside && dx >= 0 && dy >= 0).then(|| {
                        let tw = i64::from(g.tile.w);
                        let th = i64::from(g.tile.h);
                        let (col, row) = (dx / tw, dy / th);
                        let index =
                            u64::try_from(row).unwrap() * g.cols() + u64::try_from(col).unwrap();
                        (index, (dx % tw, dy % th))
                    });
                    assert_eq!(owner.remove(&(x, y)), want, "case {case}: ({x}, {y})");
                }
            }
            assert!(owner.is_empty(), "case {case}: paints outside the window");
        }
    }
}
